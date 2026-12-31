//! The work and memory a script's constants cost to decode, against what they
//! cost to carry.
//!
//! plutus decodes a list element by element, and a list of `n` elements of a
//! `d`-deep pair type is `n * d` constructed nodes for `n` bits of value when
//! the type is built from `unit` and pairs ("all-unit"): `n` bits of value and
//! `20 d` bits of type. plutus builds such a value ONCE and shares it
//! (`decodeDefaultUniValue`'s `compile`, `Pure`), and from protocol version 11
//! refuses the type before reading the value (`checkConstant` runs before
//! `decodeValue`, `UntypedPlutusCore/Core/Instance/Flat.hs` L148-155). dugite
//! must not cost more than the script's own size for either.
//!
//! One test binary and a counting allocator that counts per thread, so each
//! peak is that of the measured thread's own work whether the tests run one
//! per process (nextest) or as threads of one process (`cargo test`).

#![allow(unsafe_code)] // a counting allocator: measuring heap use needs one

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::{Duration, Instant};

use dugite_uplc::eval_redeemer::validate_script_well_formed;
use dugite_uplc::flat::bits::BitWriter;
use dugite_uplc::redeemer_resolve::ScriptLanguage;

struct Counting;

// Heap accounting is PER THREAD. Under plain `cargo test` (the coverage job)
// every test in this binary runs on a thread of one process, so a
// process-wide peak would include the neighbouring tests' allocations (the PV10
// test peaks near 16 MiB) and read them as this test's own. Each measured
// region runs on the thread `phase_1` spawns, and only that thread's
// allocations are counted. Signed: a block allocated on another thread and
// freed on this one subtracts, it must not wrap. Const-initialised cells with
// no destructor, so the allocator never allocates on first use.
thread_local! {
    static CURRENT: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
    // Allocation calls (alloc and realloc) on this thread: the measure of WORK.
    // Every constructed node, element or box allocates, so a per-node or
    // per-element cost shows as a count, which CPU load cannot change.
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

fn count_alloc() {
    ALLOCS.set(ALLOCS.get() + 1);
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
            count_alloc();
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
            count_alloc();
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

/// The smallest stack a thread that runs script work gets (tokio worker and
/// rayon thread: the 2 MiB `std::thread` default).
const NODE_STACK: usize = 2 * 1024 * 1024;

/// A script `(program 1.0.0 (con T V))` as CBOR-wrapped flat: `atoms` is the
/// pre-order type-tag list, `value` writes the constant's value bits.
fn script(atoms: &[u8], value: impl FnOnce(&mut BitWriter)) -> Vec<u8> {
    let mut w = BitWriter::new();
    for v in [1u32, 0, 0] {
        w.write_natural_biguint(&v.into()).expect("version");
    }
    w.write_bits8(4, 4).expect("term tag: constant");
    for &a in atoms {
        w.write_bit(true);
        w.write_bits8(a, 4).expect("atom");
    }
    w.write_bit(false);
    value(&mut w);
    let flat = w.finish();
    let mut out = Vec::new();
    minicbor::Encoder::new(&mut out).bytes(&flat).expect("cbor");
    out
}

/// `list (pair^d unit)`: `pair^0 = unit`, `pair^k = pair (pair^(k-1)) unit`.
/// The type costs `20 d + 15` bits, each element 1 bit.
fn list_of_unit_pairs(d: usize, n: usize) -> Vec<u8> {
    let mut atoms = vec![7u8, 5];
    atoms.extend(std::iter::repeat_n([7u8, 7, 6], d).flatten());
    atoms.push(3); // the innermost unit
    atoms.extend(std::iter::repeat_n(3u8, d)); // the unit on the other side of each pair
    script(&atoms, |w| {
        for _ in 0..n {
            w.write_bit(true);
        }
        w.write_bit(false);
    })
}

/// `list (pair^d bool)`: the same nesting with a `bool` at the bottom, so the
/// value is NOT all-unit. Each element costs 2 bits (cons bit, bool).
fn list_of_bool_pairs(d: usize, n: usize) -> Vec<u8> {
    let mut atoms = vec![7u8, 5];
    atoms.extend(std::iter::repeat_n([7u8, 7, 6], d).flatten());
    atoms.push(4); // the bool leaf
    atoms.extend(std::iter::repeat_n(3u8, d));
    script(&atoms, |w| {
        for i in 0..n {
            w.write_bit(true);
            w.write_bit(i % 2 == 0);
        }
        w.write_bit(false);
    })
}

struct Measured {
    ok: bool,
    time: Duration,
    peak: usize,
    allocs: usize,
}

/// Phase-1 well-formedness of `bytes` at `major_pv` on a node-sized stack:
/// the work the node does on a script in a transaction. Returns the verdict,
/// the time (printed only), the peak heap above what was live before and the
/// number of allocation calls.
fn phase_1(bytes: Vec<u8>, major_pv: u32) -> Measured {
    std::thread::Builder::new()
        .stack_size(NODE_STACK)
        .spawn(move || {
            // A fresh thread starts at zero; the peak is this thread's alone.
            CURRENT.set(0);
            PEAK.set(0);
            ALLOCS.set(0);
            let start = Instant::now();
            let ok =
                validate_script_well_formed(&bytes, ScriptLanguage::PlutusV2, major_pv).is_ok();
            Measured {
                ok,
                time: start.elapsed(),
                peak: PEAK.get().max(0) as usize,
                allocs: ALLOCS.get(),
            }
        })
        .expect("spawn")
        .join()
        .expect("must not overflow the stack")
}

const MIB: usize = 1024 * 1024;

/// Pairs nested 7 deep, the most the type bound of 32 lets through, and as
/// many elements as fit in a transaction: 960,000 nodes without sharing (over
/// 100 MiB); with it, one `n`-element vector of shared pairs.
#[test]
fn list_of_all_unit_pairs_is_built_once_and_shared() {
    let bytes = list_of_unit_pairs(7, 120_000);
    assert!(bytes.len() < 16_384, "{} bytes", bytes.len());
    let m = phase_1(bytes, 10);
    eprintln!(
        "all-unit d=7 n=120000 PV10: {:?}, peak {} KiB, {} allocations",
        m.time,
        m.peak / 1024,
        m.allocs
    );
    assert!(m.ok, "Haskell accepts this at PV10");
    assert!(m.peak < 16 * MIB, "peak {} MiB", m.peak / MIB);
    // Built once and shared: the work does not scale with n * d (960,000
    // nodes), not even with n.
    assert!(m.allocs < ALL_UNIT_MAX_ALLOCS, "{} allocations", m.allocs);
}

/// The all-unit list's allocation calls: the script, the interned type and the
/// one shared value. Measured at 665; building the list per element instead
/// makes about 8 million.
const ALL_UNIT_MAX_ALLOCS: usize = 5_000;

/// A type over the bound (size 803 > 32) is refused at every protocol version
/// before a single element is read: no value work at all.
#[test]
fn oversized_type_is_refused_before_its_value_is_decoded() {
    for pv in [7, 10, 11, 12] {
        let m = phase_1(list_of_unit_pairs(200, 20_000), pv);
        eprintln!(
            "all-unit d=200 n=20000 PV{pv}: {:?}, peak {} KiB",
            m.time,
            m.peak / 1024
        );
        assert!(!m.ok, "PV{pv}: a type of size 803 is over the bound");
        // The script bytes move into the thread; the decode itself is tiny.
        assert!(m.peak < MIB, "PV{pv}: peak {} KiB", m.peak / 1024);
        // And for a type that is NOT all-unit, whose value would be expensive.
        let m = phase_1(list_of_bool_pairs(200, 20_000), pv);
        assert!(!m.ok);
        assert!(m.peak < MIB, "PV{pv}: peak {} KiB", m.peak / 1024);
        // The largest pair nesting within the bound (size 31) is accepted, one
        // level more (35) is not.
        assert!(phase_1(list_of_unit_pairs(7, 5), pv).ok, "PV{pv}");
        assert!(!phase_1(list_of_unit_pairs(8, 5), pv).ok, "PV{pv}");
    }
}

/// A type that is not all-unit: plutus does per-element work here too
/// (`Other ((\\x -> (x, y)) <$> dx)`), so this is the remaining `n * d` shape.
/// The test pins how much dugite spends on it, so a regression shows.
#[test]
fn list_of_pairs_with_a_non_unit_leaf_costs_per_node_and_per_element() {
    let (d, n) = (7usize, 14_000usize);
    let m = phase_1(list_of_bool_pairs(d, n), 10);
    let nodes = d * n;
    eprintln!(
        "bool-leaf d={d} n={n} PV10: {:?}, peak {} KiB, {} B per node, {} allocations",
        m.time,
        m.peak / 1024,
        m.peak / nodes,
        m.allocs
    );
    assert!(m.ok);
    assert!(m.peak / nodes < 256, "{} bytes per node", m.peak / nodes);
    // The work per constructed node, as allocation calls: an extra allocation
    // per node or per element shows.
    assert!(
        m.allocs <= nodes * BOOL_LEAF_MAX_ALLOCS_PER_NODE_PERCENT / 100,
        "{} allocations for {nodes} nodes",
        m.allocs
    );
}

/// Allocation calls per constructed node of the bool-leaf list, in percent.
/// Measured at 100% (100,143 for 100,000 nodes); one more allocation per
/// node makes 200%.
const BOOL_LEAF_MAX_ALLOCS_PER_NODE_PERCENT: usize = 150;

/// Measurement probe, not a regression test: `PROBE_D` and `PROBE_N` set the
/// shape (`list (pair^d bool)` with `n` elements), `PROBE_PV` the protocol
/// version. Run in release with `--ignored --no-capture`. Prints time, peak
/// heap and the script size. The largest shape that fits a 16,384-byte script
/// has `20 d + 2 n` close to 131,000 bits, `d * n` near 107 million.
#[test]
#[ignore = "measurement probe: sizes come from the environment"]
fn probe_worst_case_shape() {
    let get = |k: &str, default: usize| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let (d, n) = (get("PROBE_D", 100), get("PROBE_N", 1000));
    let pv = get("PROBE_PV", 10) as u32;
    let bytes = list_of_bool_pairs(d, n);
    let size = bytes.len();
    let m = phase_1(bytes, pv);
    eprintln!(
        "PROBE d={d} n={n} script={size} B  nodes={}  PV{pv}: ok={} time={:?} peak={} MiB ({} B/node)",
        d * n,
        m.ok,
        m.time,
        m.peak / MIB,
        m.peak / (d * n).max(1)
    );
}
