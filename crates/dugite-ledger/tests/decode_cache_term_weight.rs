//! What phase-1 script well-formedness leaves resident in the per-thread
//! script decode cache, driven through the production transaction validator.
//!
//! cardano-ledger `95b369053fd3`:
//! * `eras/babbage/impl/src/Cardano/Ledger/Babbage/Rules/Utxow.hs` L269-290,
//!   `validateScriptsWellFormedTxOuts`: every witness script and every
//!   reference script on an output PRODUCED by the transaction must pass
//!   `isValidScript`. The decoded scripts are memoised in a `plutusScriptsCache`
//!   that lives for that one transaction.
//! * `libs/cardano-ledger-core/src/Cardano/Ledger/Plutus/Language.hs` L237-238:
//!   `isValidPlutus v = isValidPlutusRunnable . decodePlutusRunnable v`.
//!
//! Haskell keeps no decoded script beyond the transaction. dugite memoises the
//! decode per thread for the life of the thread, so that cache must stay a pure
//! memoisation: bounded in memory, and never changing a verdict. The check
//! runs regardless of any verdict on the rest of the transaction, so a
//! transaction that is rejected still leaves its decoded reference scripts
//! behind.
//!
//! A few bits of script can decode to far more heap: a term node, a level of a
//! constant's type, a `data` list or map entry, a list element. These tests
//! read the heap still live on the validating thread with a counting
//! allocator, for one script of each such shape and for many distinct ones, so
//! a part of a decoded program that the cache does not weigh fails a test.

#![allow(unsafe_code)] // a counting allocator: measuring heap use needs one

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;

use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::{validate_transaction, ValidationError};
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{
    OutputDatum, ScriptRef, Transaction, TransactionBody, TransactionInput, TransactionOutput,
    TransactionWitnessSet,
};
use dugite_primitives::value::{Lovelace, Value};
use dugite_uplc::flat::bits::BitWriter;
use dugite_uplc::retained::retained_bytes;
use dugite_uplc::term::{Constant, Term};
use dugite_uplc::Program;

struct Counting;

thread_local! {
    static CURRENT: Cell<isize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() {
            CURRENT.set(CURRENT.get() + l.size() as isize);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l);
        CURRENT.set(CURRENT.get() - l.size() as isize);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = System.realloc(p, l, new);
        if !q.is_null() {
            CURRENT.set(CURRENT.get() + new as isize - l.size() as isize);
        }
        q
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

const MIB: usize = 1024 * 1024;

/// What the cache may hold on one thread, whichever class the scripts are in
/// (`SCRIPT_DECODE_CACHE_MAX_DECODED_BYTES` in `dugite-uplc`).
const CLASS_BUDGET: usize = 64 * MIB;

/// Run `f` on a fresh thread (its decode cache starts empty); return its
/// result and the heap still live on that thread when `f` returns.
fn on_fresh_thread<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> (R, usize) {
    std::thread::Builder::new()
        .stack_size(8 * MIB)
        .spawn(move || {
            CURRENT.set(0);
            let r = f();
            (r, CURRENT.get().max(0) as usize)
        })
        .expect("spawn")
        .join()
        .expect("thread")
}

/// A balanced `App` tree with `leaves` `error` leaves, as a CBOR-wrapped
/// program 1.0.0. Every node is four bits of script; `leaves` makes scripts
/// of one size distinct.
fn term_only_script(leaves: usize) -> Vec<u8> {
    fn tree(n: usize) -> Term {
        if n == 1 {
            Term::Error
        } else {
            Term::App(Rc::new(tree(n / 2)), Rc::new(tree(n - n / 2)))
        }
    }
    Program {
        version: Program::version_triple(1, 0, 0),
        term: tree(leaves),
    }
    .to_cbor()
    .expect("encode")
}

fn wrap_flat(w: BitWriter) -> Vec<u8> {
    let flat = w.finish();
    let mut out = Vec::new();
    minicbor::Encoder::new(&mut out).bytes(&flat).expect("cbor");
    out
}

fn program_header() -> BitWriter {
    let mut w = BitWriter::new();
    for v in [1u32, 0, 0] {
        w.write_natural_biguint(&v.into()).expect("version");
    }
    w.write_bits8(4, 4).expect("term tag: constant");
    w
}

/// `(program 1.0.0 (con (list unit) [n elements]))`: one bit per element.
fn unit_list_script(n: usize) -> Vec<u8> {
    let mut w = program_header();
    for a in [7u8, 5, 3] {
        w.write_bit(true);
        w.write_bits8(a, 4).expect("type atom");
    }
    w.write_bit(false);
    for _ in 0..n {
        w.write_bit(true);
    }
    w.write_bit(false);
    wrap_flat(w)
}

/// `(program 1.0.0 (con (list^16 integer) []))`: a constant whose type has 33
/// atoms. Well-formed below PV11, malformed from PV11 (plutus
/// `checkConstant`, `mbHeader = 32`).
fn type_of_33_atoms_script() -> Vec<u8> {
    let mut w = program_header();
    for _ in 0..16 {
        for a in [7u8, 5] {
            w.write_bit(true);
            w.write_bits8(a, 4).expect("atom");
        }
    }
    w.write_bit(true);
    w.write_bits8(0, 4).expect("integer");
    w.write_bit(false);
    w.write_bit(false); // empty list
    wrap_flat(w)
}

fn params(pv: u64) -> ProtocolParameters {
    let mut p = ProtocolParameters::mainnet_defaults();
    p.protocol_version_major = pv;
    p
}

/// A Conway transaction whose single output carries `script` as a PlutusV2
/// reference script. Its input is not in the UTxO, so the transaction is
/// rejected; the reference script is still checked for well-formedness.
fn tx_with_ref_script(script: Vec<u8>, salt: u32) -> Transaction {
    let output = TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: Credential::VerificationKey(Hash28::from_bytes([0x11; 28])),
        }),
        value: Value::lovelace(100_000_000),
        datum: OutputDatum::None,
        script_ref: Some(ScriptRef::PlutusV2(script)),
        is_legacy: false,
        raw_cbor: None,
    };
    let mut id = [0xA1; 32];
    id[..4].copy_from_slice(&salt.to_be_bytes());
    Transaction {
        era: Era::Conway,
        hash: Hash32::from_bytes([0xB2; 32]),
        body: TransactionBody {
            inputs: vec![TransactionInput {
                transaction_id: Hash32::from_bytes(id),
                index: 0,
            }],
            outputs: vec![output],
            fee: Lovelace(2_000_000),
            ttl: Some(SlotNo(1_000_000)),
            certificates: vec![],
            withdrawals: BTreeMap::new(),
            auxiliary_data_hash: None,
            validity_interval_start: None,
            mint: BTreeMap::new(),
            script_data_hash: None,
            collateral: vec![],
            required_signers: vec![],
            network_id: None,
            collateral_return: None,
            total_collateral: None,
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
            vkey_witnesses: vec![],
            native_scripts: vec![],
            bootstrap_witnesses: vec![],
            plutus_v1_scripts: vec![],
            plutus_v2_scripts: vec![],
            plutus_v3_scripts: vec![],
            plutus_v4_scripts: Vec::new(),
            plutus_data: vec![],
            redeemers: vec![],
            raw_redeemers_cbor: None,
            raw_plutus_data_cbor: None,
            original_script_data_hash: None,
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    }
}

fn validate(tx: &Transaction, pv: u64) -> Result<(), Vec<ValidationError>> {
    validate_transaction(tx, &UtxoSet::new(), &params(pv), 100, 16_384, None)
}

/// The verdict of the mempool entry point, as text so it can be compared.
fn verdict(tx: &Transaction, pv: u64) -> Result<(), Vec<String>> {
    validate(tx, pv).map_err(|es| es.iter().map(|e| format!("{e:?}")).collect())
}

/// About 31,000 term nodes in 15.7 KB of script: about the largest script a
/// 16 KiB transaction can carry.
const TERM_ONLY_LEAVES: usize = 15_700;

/// `(program 1.0.0 (con (list^k integer) []))`: one empty list of a type `k`
/// levels deep, ten bits of script per level. Below PV11 the type is
/// unbounded; from PV11 it is malformed (more than 32 atoms).
fn deep_type_script(k: usize) -> Vec<u8> {
    let mut w = program_header();
    for _ in 0..k {
        for a in [7u8, 5] {
            w.write_bit(true);
            w.write_bits8(a, 4).expect("atom");
        }
    }
    w.write_bit(true);
    w.write_bits8(0, 4).expect("integer");
    w.write_bit(false);
    w.write_bit(false); // empty list
    wrap_flat(w)
}

/// `(program 1.0.0 (con data <cbor>))` with the CBOR given raw.
fn data_script(cbor: &[u8]) -> Vec<u8> {
    let mut w = program_header();
    w.write_bit(true);
    w.write_bits8(8, 4).expect("data");
    w.write_bit(false);
    w.write_bytestring(cbor).expect("bytes");
    wrap_flat(w)
}

/// A `data` list nested `n` deep, as indefinite-length CBOR (two bytes a level).
fn nested_data_list_script(n: usize) -> Vec<u8> {
    let mut cbor = vec![0x9f; n];
    cbor.extend(std::iter::repeat_n(0xff, n));
    data_script(&cbor)
}

/// A `data` map of `n` small-integer pairs, indefinite-length (two bytes an entry).
fn wide_data_map_script(n: usize) -> Vec<u8> {
    let mut cbor = vec![0xbf];
    for j in 0..n {
        cbor.push((j % 24) as u8);
        cbor.push(((j / 24) % 24) as u8);
    }
    cbor.push(0xff);
    data_script(&cbor)
}

/// `(program 1.0.0 (con integer <n bytes of magnitude>))`.
fn big_int_script(n: usize) -> Vec<u8> {
    Program {
        version: Program::version_triple(1, 0, 0),
        term: Term::Const(Constant::Integer(
            num_bigint::BigInt::from_bytes_be(num_bigint::Sign::Plus, &vec![0xa5; n]).into(),
        )),
    }
    .to_cbor()
    .expect("encode")
}

/// `(program 1.0.0 (con value [(policy_j, [("", 1)]) for j < n]))`: one
/// token under each of `n` distinct three-byte policies.
fn value_script(n: usize) -> Vec<u8> {
    let outer = (0..n as u32)
        .map(|j| {
            let policy = j.to_be_bytes()[1..].to_vec();
            (
                policy,
                std::collections::BTreeMap::from([(Vec::new(), 1i128)]),
            )
        })
        .collect::<BTreeMap<_, _>>();
    Program {
        version: Program::version_triple(1, 0, 0),
        term: Term::Const(Constant::Value(outer.into())),
    }
    .to_cbor()
    .expect("encode")
}

/// `(program 1.0.0 (con value [("p", [(token_j, 1) for j < n])]))`: `n`
/// distinct two-byte tokens under one policy.
fn value_tokens_script(n: usize) -> Vec<u8> {
    let tokens = (0..n as u16)
        .map(|j| (j.to_be_bytes().to_vec(), 1i128))
        .collect();
    Program {
        version: Program::version_triple(1, 0, 0),
        term: Term::Const(Constant::Value(
            std::collections::BTreeMap::from([(b"p".to_vec(), tokens)]).into(),
        )),
    }
    .to_cbor()
    .expect("encode")
}

/// The adversarial shapes: each `(name, script i)`, distinct for every `i`,
/// each script at most about 15.8 KB (the big integer is kept smaller: its
/// digits are linear in its bytes, and decoding it is slow in a debug build).
type Shape = (&'static str, fn(usize) -> Vec<u8>);
const SHAPES: [Shape; 9] = [
    ("term-only", |i| term_only_script(TERM_ONLY_LEAVES + i)),
    ("deep type", |i| deep_type_script(12_400 + i)),
    ("nested data list", |i| nested_data_list_script(7_700 + i)),
    ("wide data map", |i| wide_data_map_script(7_700 + i)),
    ("big integer", |i| big_int_script(4_000 + i)),
    ("list unit, kept size", |i| unit_list_script(7_000 + i)),
    ("list unit, 15.6 KB", |i| unit_list_script(125_000 + i)),
    ("value, one token per policy", |i| value_script(1_650 + i)),
    ("value, many tokens in one policy", |i| {
        value_tokens_script(2_000 + i)
    }),
];

/// Is the script well-formed at `pv`? (The deep type is not from PV11.)
fn well_formed(script: &[u8], pv: u64) -> bool {
    dugite_uplc::eval_redeemer::validate_script_well_formed(
        script,
        dugite_uplc::redeemer_resolve::ScriptLanguage::PlutusV2,
        pv as u32,
    )
    .is_ok()
}

/// For one script of each shape, at PV10 and PV11: the heap its decoded
/// program holds (counting allocator) against the weight the cache charges it
/// (`retained_bytes`). The weight must not fall short of the heap, and must
/// not overstate it more than twice (big integer digits are rounded up to a
/// power of two).
#[test]
fn the_weight_of_each_shape_is_the_heap_it_holds() {
    for (name, make) in SHAPES {
        for pv in [10u64, 11] {
            let script = make(0);
            let len = script.len();
            assert!(len <= 16_000, "{name}: {len} bytes");
            let ((live, weight), _) = on_fresh_thread(move || {
                let before = CURRENT.get();
                let Ok(program) = Program::from_cbor_for_pv(&script, Some(pv as u32)) else {
                    return (0, None);
                };
                let live = (CURRENT.get() - before) as usize;
                let weight = retained_bytes(&program.term);
                (live, Some(weight))
            });
            let Some(weight) = weight else {
                eprintln!("{name} PV{pv}: {len} B of script, refused by the decoder");
                continue;
            };
            let ratio = weight.total() as f64 / live as f64;
            eprintln!(
                "{name} PV{pv}: {len} B of script holds {live} B ({}x its size); weighed {} B \
                 (terms {}, constants {}); weight/live {ratio:.3}",
                live / len,
                weight.total(),
                weight.term_bytes,
                weight.constant_bytes
            );
            // A few bytes of slack: the first decode on a thread also sets up
            // that thread's decoder state (tens of bytes).
            assert!(
                weight.total() + 1024 >= live,
                "{name} PV{pv}: weighed {} B but holds {live} B",
                weight.total()
            );
            assert!(ratio <= 2.0, "{name} PV{pv}: weight/live {ratio:.3}");
        }
    }
}

/// Many distinct scripts of one shape, each on a transaction that is
/// rejected, through the production validator at PV10 and PV11 (the two cache
/// classes): the heap left on the thread stays within one class budget.
/// Enough are sent to hold over twice the class budget were they all kept:
/// decoded, also where this protocol version refuses the shape, so a cache
/// that kept what it refuses would show.
fn rejected_txs_leave_at_most_one_class_budget(shape: usize) {
    let (name, make) = SHAPES[shape];
    for pv in [10u64, 11] {
        let ((n, decoded, len), live) = on_fresh_thread(move || {
            let first = make(0);
            let len = first.len();
            let weigh = |pv: u64| {
                Program::from_cbor_for_pv(&first, Some(pv as u32))
                    .ok()
                    .map(|p| retained_bytes(&p.term).total())
            };
            // PV11 refuses the deep type; PV10 says what decoding it holds.
            let held = weigh(pv)
                .or_else(|| weigh(10))
                .expect("every shape decodes at PV10");
            drop(first);
            // Enough to hold over two class budgets were they all kept.
            let n = (2 * CLASS_BUDGET + CLASS_BUDGET / 4)
                .div_ceil(held)
                .clamp(20, 2_000);
            assert!(
                n * held >= 2 * CLASS_BUDGET,
                "{n} scripts of {held} B do not reach two budgets"
            );
            let mut decoded = 0;
            for i in 0..n {
                let script = make(i);
                decoded += usize::from(well_formed(&script, pv));
                let errors = validate(&tx_with_ref_script(script, i as u32), pv)
                    .expect_err("the input is not in the UTxO");
                assert!(!errors.is_empty());
            }
            (n, decoded, len)
        });
        eprintln!(
            "{name} PV{pv}: {n} rejected txs with a distinct {len}-byte reference script \
             ({decoded} well-formed) leave {} MiB live on the thread",
            live / MIB
        );
        assert!(
            live <= CLASS_BUDGET + 4 * MIB,
            "{name} PV{pv}: {} MiB still live after {n} rejected transactions; one cache \
             class may hold at most {} MiB",
            live / MIB,
            CLASS_BUDGET / MIB
        );
    }
}

#[test]
fn rejected_txs_with_term_only_ref_scripts_leave_at_most_one_class_budget() {
    rejected_txs_leave_at_most_one_class_budget(0);
}

#[test]
fn rejected_txs_with_deep_type_ref_scripts_leave_at_most_one_class_budget() {
    rejected_txs_leave_at_most_one_class_budget(1);
}

#[test]
fn rejected_txs_with_nested_data_list_ref_scripts_leave_at_most_one_class_budget() {
    rejected_txs_leave_at_most_one_class_budget(2);
}

#[test]
fn rejected_txs_with_wide_data_map_ref_scripts_leave_at_most_one_class_budget() {
    rejected_txs_leave_at_most_one_class_budget(3);
}

// The big integer shape (4) is linear in its bytes, so many of them cannot
// reach a class budget; its weight is checked in
// `the_weight_of_each_shape_is_the_heap_it_holds` only.

#[test]
fn rejected_txs_with_unit_list_ref_scripts_leave_at_most_one_class_budget() {
    rejected_txs_leave_at_most_one_class_budget(5);
    rejected_txs_leave_at_most_one_class_budget(6);
}

#[test]
fn rejected_txs_with_value_ref_scripts_leave_at_most_one_class_budget() {
    rejected_txs_leave_at_most_one_class_budget(7);
    rejected_txs_leave_at_most_one_class_budget(8);
}

/// The cache is a pure memoisation: for every script below, at PV 9 to 12,
/// the verdict of the production validator is the same on a thread whose
/// cache is empty (a miss), on the same thread again (a hit, or a second
/// decode for a script too large to keep), and after the class has been
/// filled past its budget and has dropped entries.
#[test]
fn the_decode_cache_changes_no_verdict_at_pv_9_to_12() {
    let not_flat = {
        let mut out = Vec::new();
        minicbor::Encoder::new(&mut out)
            .bytes(&[0xfe, 0xfe, 0xfe])
            .expect("cbor");
        out
    };
    let scripts: Vec<(&str, Vec<u8>)> = vec![
        ("term-only 15.7 KB", term_only_script(TERM_ONLY_LEAVES)),
        ("term-only small", term_only_script(8)),
        ("list unit, too large to keep", unit_list_script(125_000)),
        ("list unit, small", unit_list_script(100)),
        ("not flat", not_flat),
        ("type of 33 atoms", type_of_33_atoms_script()),
        ("deep type", deep_type_script(12_400)),
        ("nested data list", nested_data_list_script(7_700)),
        ("wide data map", wide_data_map_script(7_700)),
        ("big integer", big_int_script(4_000)),
    ];
    for (name, script) in scripts {
        let mut by_pv = Vec::new();
        for pv in 9u64..=12 {
            let script_for_thread = script.clone();
            let ((cold, warm, after_overflow), _) = on_fresh_thread(move || {
                let tx = tx_with_ref_script(script_for_thread, 0);
                let cold = verdict(&tx, pv);
                let warm = verdict(&tx, pv);
                // Push the class past its budget so it drops entries.
                for i in 0..30 {
                    let filler = tx_with_ref_script(term_only_script(TERM_ONLY_LEAVES + i), 1);
                    let _ = verdict(&filler, pv);
                }
                let after_overflow = verdict(&tx, pv);
                (cold, warm, after_overflow)
            });
            assert_eq!(cold, warm, "{name} at PV{pv}: miss vs repeat");
            assert_eq!(
                cold, after_overflow,
                "{name} at PV{pv}: miss vs after an overflow"
            );
            let malformed = cold.as_ref().err().is_some_and(|es| {
                es.iter()
                    .any(|e| e.starts_with("MalformedReferenceScripts"))
            });
            by_pv.push((pv, malformed));
        }
        eprintln!("{name}: malformed by PV {by_pv:?}");
        // The verdicts are the ones plutus gives, not merely self-consistent.
        let expect_malformed = |pv: u64| match name {
            "not flat" => true,
            "type of 33 atoms" | "deep type" => pv >= 11,
            _ => false,
        };
        for (pv, malformed) in by_pv {
            assert_eq!(malformed, expect_malformed(pv), "{name} at PV{pv}");
        }
    }
}

/// Every real on-chain Plutus script in the repository's fixtures: the witness
/// and UTxO reference scripts of the phase-2 mainnet/preprod fixtures, and the
/// preprod and preview reference-script fixtures. `(name, language, bytes)`.
fn real_scripts() -> Vec<(String, u8, Vec<u8>)> {
    use dugite_serialization::{decode_transaction, decode_transaction_output};
    const LEDGER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
    const UPLC: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../dugite-uplc/tests/fixtures/phase2_onchain"
    );
    let mut out: Vec<(String, u8, Vec<u8>)> = Vec::new();
    let mut entries: Vec<_> = std::fs::read_dir(UPLC)
        .expect("fixtures")
        .map(|e| e.expect("entry").path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    entries.sort();
    for path in entries {
        let name = path.file_stem().unwrap().to_string_lossy().to_string();
        let d: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        let tx_cbor = hex::decode(d["tx_cbor"].as_str().unwrap()).unwrap();
        let Ok(tx) = decode_transaction(6, &tx_cbor) else {
            continue;
        };
        for s in &tx.witness_set.plutus_v1_scripts {
            out.push((format!("{name} witness"), 1, s.clone()));
        }
        for s in &tx.witness_set.plutus_v2_scripts {
            out.push((format!("{name} witness"), 2, s.clone()));
        }
        for s in &tx.witness_set.plutus_v3_scripts {
            out.push((format!("{name} witness"), 3, s.clone()));
        }
        for pair in d["utxo_pairs"].as_array().unwrap() {
            let out_cbor = hex::decode(pair["output"].as_str().unwrap()).unwrap();
            let Ok(o) = decode_transaction_output(6, &out_cbor) else {
                continue;
            };
            match o.script_ref {
                Some(ScriptRef::PlutusV1(b)) => out.push((format!("{name} ref"), 1, b)),
                Some(ScriptRef::PlutusV2(b)) => out.push((format!("{name} ref"), 2, b)),
                Some(ScriptRef::PlutusV3(b)) => out.push((format!("{name} ref"), 3, b)),
                _ => {}
            }
        }
    }
    let rows: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(format!("{LEDGER}/redeemer_order/tx_44c3ef4e.utxos.json"))
            .expect("fixture"),
    )
    .expect("json");
    for row in rows.as_array().unwrap() {
        if let Some(b) = row["reference_script"]["bytes"].as_str() {
            out.push(("preprod 44c3ef4e ref".into(), 2, hex::decode(b).unwrap()));
        }
    }
    let preview = std::fs::read_to_string(format!(
        "{LEDGER}/pre_pv9_duplicate_inputs/ref_script_a094991e_plutus_v2.hex"
    ))
    .expect("fixture");
    out.push((
        "preview a094991e ref".into(),
        2,
        hex::decode(preview.trim()).unwrap(),
    ));
    // The same script can appear in several fixtures.
    let mut seen = std::collections::HashSet::new();
    out.retain(|(_, _, b)| seen.insert(b.clone()));
    out
}

/// Real validators are still kept by the cache: after phase 1 the decoded
/// program stays on the thread, and the second phase-1 check of the same
/// bytes is a lookup that allocates nothing of the program again. Their
/// decoded size, as a multiple of their bytes, is printed for the bound's
/// rationale.
#[test]
fn real_on_chain_validators_are_still_cached() {
    use dugite_uplc::eval_redeemer::validate_script_well_formed;
    use dugite_uplc::redeemer_resolve::ScriptLanguage;
    let scripts = real_scripts();
    assert!(scripts.len() >= 10, "only {} real scripts", scripts.len());
    let mut largest = 0;
    for (name, lang, bytes) in scripts {
        let language = match lang {
            1 => ScriptLanguage::PlutusV1,
            2 => ScriptLanguage::PlutusV2,
            _ => ScriptLanguage::PlutusV3,
        };
        let len = bytes.len();
        largest = largest.max(len);
        let weight = retained_bytes(&Program::from_cbor(&bytes).expect("decodes").term).total();
        let ((kept, second), _) = on_fresh_thread(move || {
            let before = CURRENT.get();
            validate_script_well_formed(&bytes, language, 10).expect("well-formed");
            let kept = CURRENT.get() - before;
            let before = CURRENT.get();
            validate_script_well_formed(&bytes, language, 10).expect("well-formed");
            (kept as usize, (CURRENT.get() - before) as usize)
        });
        eprintln!(
            "{name} V{lang}: {len} bytes, {} KiB kept after phase 1 ({}x), weighed {} KiB, \
             repeat adds {second} B",
            kept / 1024,
            kept / len,
            weight / 1024
        );
        assert!(
            kept > 20 * len,
            "{name}: a real validator must be kept ({kept} bytes held)"
        );
        assert!(second < 1024, "{name}: the repeat is a cache hit");
    }
    eprintln!("largest real script: {largest} bytes");
}
