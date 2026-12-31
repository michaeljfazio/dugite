//! What the per-thread script decode cache keeps alive after phase 1.
//!
//! Plutus bounds a constant's type at size 32, which lets pairs nest 7 deep, so
//! a script of a transaction's size can decode to tens of MiB of constants
//! (`list (pair^d bool)` is `n * (d + 1)` nodes from `20 d + 2 n` bits; see `constant_decode_work_bound.rs`). plutus builds that value while it
//! deserialises the script and keeps it no longer than the transaction
//! (`isValidPlutus v = isValidPlutusRunnable . decodePlutusRunnable v`,
//! cardano-ledger `95b369053fd3`, `Plutus/Language.hs` L237-238; the
//! per-transaction `plutusScriptsCache` of `validateScriptsWellFormedTxOuts`,
//! `Babbage/Rules/Utxow.hs` L269-290; with `deserialiseScript` in
//! plutus `1.71.0.0` `SerialisedScript.hs` L244-274). dugite memoises every
//! decode per thread, so without a bound each distinct script of this shape
//! seen on a thread stays resident for the life of the thread.
//!
//! This drives the real phase-1 entry point on a node-sized stack and reads
//! the heap that is still live afterwards, per thread (a counting allocator,
//! as in `constant_decode_work_bound.rs`).

#![allow(unsafe_code)] // a counting allocator: measuring heap use needs one

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use dugite_uplc::eval_redeemer::validate_script_well_formed;
use dugite_uplc::flat::bits::BitWriter;
use dugite_uplc::redeemer_resolve::ScriptLanguage;

struct Counting;

thread_local! {
    static CURRENT: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

fn grow(by: usize) {
    let now = CURRENT.get() + by as isize;
    CURRENT.set(now);
    if now > PEAK.get() {
        PEAK.set(now);
    }
}

fn shrink(by: usize) {
    CURRENT.set(CURRENT.get() - by as isize);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() {
            grow(l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l);
        shrink(l.size());
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = System.realloc(p, l, new);
        if !q.is_null() {
            if new >= l.size() {
                grow(new - l.size());
            } else {
                shrink(l.size() - new);
            }
        }
        q
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

const NODE_STACK: usize = 2 * 1024 * 1024;
const MIB: usize = 1024 * 1024;

/// `(program 1.0.0 (con (list (pair^d bool)) [n elements]))` as CBOR-wrapped
/// flat; the unit on the other side of every pair is shared, the bool leaf
/// is not, so each element is `d + 1` nodes of its own.
fn list_of_bool_pairs(d: usize, n: usize) -> Vec<u8> {
    let mut atoms = vec![7u8, 5];
    atoms.extend(std::iter::repeat_n([7u8, 7, 6], d).flatten());
    atoms.push(4);
    atoms.extend(std::iter::repeat_n(3u8, d));
    let mut w = BitWriter::new();
    for v in [1u32, 0, 0] {
        w.write_natural_biguint(&v.into()).expect("version");
    }
    w.write_bits8(4, 4).expect("term tag: constant");
    for &a in &atoms {
        w.write_bit(true);
        w.write_bits8(a, 4).expect("atom");
    }
    w.write_bit(false);
    for i in 0..n {
        w.write_bit(true);
        w.write_bit(i % 2 == 0);
    }
    w.write_bit(false);
    let flat = w.finish();
    let mut out = Vec::new();
    minicbor::Encoder::new(&mut out).bytes(&flat).expect("cbor");
    out
}

/// Run `f` on a fresh node-sized thread; return its result and the heap still
/// live on that thread when it returns, and the peak.
fn on_node_thread<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> (R, usize, usize) {
    std::thread::Builder::new()
        .stack_size(NODE_STACK)
        .spawn(move || {
            CURRENT.set(0);
            PEAK.set(0);
            let r = f();
            (r, CURRENT.get().max(0) as usize, PEAK.get().max(0) as usize)
        })
        .expect("spawn")
        .join()
        .expect("must not overflow the stack")
}

/// Four distinct scripts, each about 14 KB, each 7 bool-leaf pair levels (the
/// most the type bound lets through) by 55,000 elements (440,000 nodes, over
/// 20 MB of constants). Phase 1 accepts all four at PV10, as plutus does. Afterwards
/// the thread must not still hold them.
#[test]
fn phase_1_does_not_leave_decoded_constants_resident() {
    let scripts: Vec<Vec<u8>> = (0..4).map(|i| list_of_bool_pairs(7, 55_000 + i)).collect();
    for s in &scripts {
        assert!(s.len() < 16_384, "{} bytes", s.len());
    }
    let (_, live, peak) = on_node_thread(move || {
        for s in &scripts {
            validate_script_well_formed(s, ScriptLanguage::PlutusV2, 10)
                .expect("plutus accepts this at PV10");
        }
    });
    eprintln!("live after: {} KiB, peak {} MiB", live / 1024, peak / MIB);
    assert!(
        peak > 20 * MIB,
        "the decode really was large: peak {} MiB",
        peak / MIB
    );
    // Only small bookkeeping may remain, nowhere near the 4 x 20 MB of
    // constants.
    assert!(
        live < 2 * MIB,
        "{} MiB still live after phase 1",
        live / MIB
    );
}

/// The path an oversize script takes in a transaction: phase 1 decodes it and
/// does not keep it, phase 2 decodes it again and evaluates it. Both must
/// give the answer a cached decode would, and nothing may stay resident.
#[test]
fn an_oversize_script_is_decoded_again_for_phase_2_and_still_evaluates() {
    use dugite_uplc::cost_models::CostModels;
    use dugite_uplc::eval_redeemer::eval_script_bytes_gated;
    use dugite_uplc::machine::ExBudget;

    let bytes = list_of_bool_pairs(7, 55_000);
    let (outcome, live, peak) = on_node_thread(move || {
        validate_script_well_formed(&bytes, ScriptLanguage::PlutusV2, 10).expect("phase 1");
        let models = CostModels {
            plutus_v2: Some(vec![1; 332]),
            ..CostModels::default()
        };
        let budget = ExBudget {
            cpu: 10_000_000_000_000,
            mem: 14_000_000_000,
        };
        let r = eval_script_bytes_gated(&bytes, ScriptLanguage::PlutusV2, 10, &models, budget);
        r.map(|o| o.consumed.cpu > 0).map_err(|e| format!("{e:?}"))
    });
    assert_eq!(outcome, Ok(true), "phase 2 evaluates the script");
    assert!(peak > 20 * MIB, "peak {} MiB", peak / MIB);
    assert!(live < 2 * MIB, "{} MiB still live", live / MIB);
}
