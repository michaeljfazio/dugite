//! A stored `TransactionOutput` must keep its ORIGINAL wire bytes (#1275).
//!
//! A reference NATIVE script is hashed over its original bytes:
//! `hashScript = hashWith (\x -> scriptPrefixTag x <> originalBytes x)`
//! (cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5,
//! `libs/cardano-ledger-core/src/Cardano/Ledger/Core.hs:603-608`), and a
//! `Timelock` is a `MemoBytes` (`eras/allegra/impl/src/Cardano/Ledger/Allegra/Scripts.hs:253`)
//! whose `originalBytes` is the memoized `mbBytes`
//! (`libs/cardano-ledger-core/src/Cardano/Ledger/MemoBytes/Internal.hs:194-196`).
//! dugite recovers those bytes from the output's `raw_cbor`
//! (`reference_native_script_original_bytes`, the #862 rules). When the LSM
//! UTxO store or a ledger snapshot dropped `raw_cbor`, a script written with
//! indefinite-length arrays was hashed over a canonical re-encode instead, and
//! a transaction cardano-node accepted was rejected with `MissingScriptWitness`.
//!
//! Every transaction here is REAL preprod data (see
//! `tests/fixtures/utxo_raw_cbor_1275/README.md`). Each spending tx has one
//! input and one reference input, both outputs of the same producing tx:
//! output #0 carries the `atLeast` timelock as its reference script, output #1
//! is locked by that script. The outputs are produced by `decode_transaction`
//! on the producing tx, exactly as block application stores them.

use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::utxo_store::UtxoStore;
use dugite_ledger::validation::{
    validate_transaction_with_context, ValidationContext, ValidationError,
};
use dugite_ledger::LedgerState;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{ScriptRef, Transaction, TransactionInput, TransactionOutput};
use dugite_serialization::decode_transaction;

const CONWAY_ERA_ID: u16 = 6;
const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/utxo_raw_cbor_1275"
);

/// One preprod case: a producing tx whose outputs #0 (reference script) and
/// #1 (script-locked) are consumed by a spending tx in a later block.
struct Case {
    producing_file: &'static str,
    producing_hash: &'static str,
    spending_file: &'static str,
    spending_hash: &'static str,
    /// Slot of the block that contains the spending tx.
    spending_slot: u64,
    /// The script hash: the payment credential of output #1, and the hash
    /// Koios reports for output #0's reference script.
    script_hash: &'static str,
}

/// Preprod block 5182921 (spends outputs of block 5182916).
const CASE_5182921: Case = Case {
    producing_file: "tx_8ec13824.hex",
    producing_hash: "8ec1382498ff6e73cbbc9da5386b40aa9158a5f3cf30550723b73041235ea451",
    spending_file: "tx_ebccf64c.hex",
    spending_hash: "ebccf64ce29571dde8bfaf2e7f741582254a937cf862082188ffa697d00cffd3",
    spending_slot: 133_860_142,
    script_hash: "a5dd24497be41c19539be81f8440ac19dced198f6a6fdb6e17907bea",
};

/// Preprod block 5184810 (spends outputs of block 5184809).
const CASE_5184810: Case = Case {
    producing_file: "tx_1af1e563.hex",
    producing_hash: "1af1e563f9e574ecd52a59daf929ea8c777fa70fdd53ed470b270e42550e67d9",
    spending_file: "tx_28afe751.hex",
    spending_hash: "28afe751287e7f5ee7df73545027960ea0cb1687d07a64937550f0fdac1c0b83",
    spending_slot: 133_901_388,
    script_hash: "a69b61fe37022390d0ad3be62c9b3a1455719a319669a0d8b6a7b454",
};

const CASES: [&Case; 2] = [&CASE_5182921, &CASE_5184810];

fn decode(name: &str, expected_hash: &str) -> Transaction {
    let text = std::fs::read_to_string(format!("{FIXTURES}/{name}")).expect("fixture");
    let bytes = hex::decode(text.trim()).expect("hex");
    let mut tx = decode_transaction(CONWAY_ERA_ID, &bytes).expect("decode real tx");
    assert_eq!(tx.hash.to_hex(), expected_hash, "{name} is the real tx");
    tx.raw_cbor = Some(bytes);
    tx
}

/// The two stored UTxOs the spending tx needs, keyed as the ledger keys them.
fn produced_utxos(case: &Case) -> Vec<(TransactionInput, TransactionOutput)> {
    let producing = decode(case.producing_file, case.producing_hash);
    (0..2u32)
        .map(|index| {
            let output = producing.body.outputs[index as usize].clone();
            assert!(
                output.raw_cbor.is_some(),
                "the decoder keeps every output's wire bytes"
            );
            (
                TransactionInput {
                    transaction_id: producing.hash,
                    index,
                },
                output,
            )
        })
        .collect()
}

/// Mainnet-default parameters at PV10 (Conway), as in `redeemer_order_real_txs.rs`.
/// `decoded_outputs_are_accepted_and_stripped_outputs_are_not` shows both txs
/// pass Phase 1 under them with the decoder's outputs, so a rejection in the
/// persistence tests is caused by the stored outputs, not the parameters.
fn params() -> ProtocolParameters {
    let mut p = ProtocolParameters::mainnet_defaults();
    p.protocol_version_major = 10;
    p.protocol_version_minor = 0;
    p
}

fn validate(case: &Case, utxo: &UtxoSet) -> Result<(), Vec<ValidationError>> {
    let tx = decode(case.spending_file, case.spending_hash);
    let size = tx.raw_cbor.as_ref().map_or(0, |c| c.len() as u64);
    validate_transaction_with_context(
        &tx,
        utxo,
        &params(),
        case.spending_slot,
        size,
        None,
        ValidationContext::default(),
    )
}

fn in_memory(utxos: &[(TransactionInput, TransactionOutput)]) -> UtxoSet {
    let mut set = UtxoSet::new();
    for (input, output) in utxos {
        set.insert(input.clone(), output.clone());
    }
    set
}

fn assert_accepted(case: &Case, utxo: &UtxoSet, path: &str) {
    if let Err(errors) = validate(case, utxo) {
        panic!(
            "cardano-node accepted {} (UTxOs via {path}); dugite Phase 1 rejected it: {errors:?}",
            case.spending_hash
        );
    }
}

fn assert_same_outputs(
    original: &[(TransactionInput, TransactionOutput)],
    read_back: &dyn Fn(&TransactionInput) -> Option<TransactionOutput>,
    path: &str,
) {
    for (input, output) in original {
        let got = read_back(input).unwrap_or_else(|| panic!("{path}: {input:?} missing"));
        assert_eq!(
            got.raw_cbor, output.raw_cbor,
            "{path}: the stored output must keep its original wire bytes"
        );
        assert_eq!(
            &got, output,
            "{path}: the stored output must round-trip whole"
        );
    }
}

/// The fixtures exercise the defect: output #0's reference script hashes to
/// the script credential only over its ORIGINAL bytes, never over a
/// re-encode. Without this, the persistence tests below could pass on a
/// script whose re-encode happens to be byte-identical.
#[test]
fn fixtures_carry_a_script_whose_reencode_hashes_differently() {
    for case in CASES {
        let utxos = produced_utxos(case);
        let (_, ref_out) = &utxos[0];
        let Some(ScriptRef::NativeScript(ns)) = &ref_out.script_ref else {
            panic!(
                "output #0 of {} carries a native reference script",
                case.producing_hash
            );
        };
        let original = dugite_serialization::reference_native_script_original_bytes(
            ref_out.raw_cbor.as_deref().unwrap(),
            dugite_primitives::era::Era::Conway,
        )
        .expect("original script bytes are recoverable from the output's raw CBOR");
        let hash_of = |bytes: &[u8]| {
            let mut tagged = vec![0x00];
            tagged.extend_from_slice(bytes);
            dugite_primitives::hash::blake2b_224(&tagged).to_hex()
        };
        assert_eq!(hash_of(&original), case.script_hash);
        let reencoded = dugite_serialization::encode_native_script(ns);
        assert_ne!(
            hash_of(&reencoded),
            case.script_hash,
            "the re-encode must differ, or this fixture cannot detect the defect"
        );
        assert!(
            original.contains(&0x9f),
            "the original script uses an indefinite-length array"
        );
    }
}

/// Baseline: straight from the decoder, the txs are accepted. Negative
/// control: with the bytes stripped (what LSM and snapshot round-trips did),
/// they are rejected for a missing script witness. Together these prove the
/// persistence tests below measure exactly the lost-bytes defect.
#[test]
fn decoded_outputs_are_accepted_and_stripped_outputs_are_not() {
    for case in CASES {
        let utxos = produced_utxos(case);
        assert_accepted(case, &in_memory(&utxos), "decoder");

        let stripped: Vec<_> = utxos
            .iter()
            .map(|(i, o)| {
                let mut o = o.clone();
                o.raw_cbor = None;
                (i.clone(), o)
            })
            .collect();
        let errors = validate(case, &in_memory(&stripped)).expect_err("stripped bytes");
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingScriptWitness(_))),
            "stripped bytes must reproduce MissingScriptWitness, got {errors:?}"
        );
    }
}

/// LSM store: write, close, reopen, read, spend.
#[test]
fn lsm_store_keeps_original_output_bytes_across_reopen() {
    for case in CASES {
        let utxos = produced_utxos(case);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("utxo-store");
        {
            let mut store = UtxoStore::open(&path).unwrap();
            for (input, output) in &utxos {
                store.insert(input.clone(), output.clone());
            }
            store.save_snapshot("ledger").unwrap();
        }

        // Reopen the live store (what a restarted node does).
        let mut store = UtxoStore::open(&path).unwrap();
        store.count_entries();
        let reread: Vec<_> = utxos.iter().map(|(i, _)| store.lookup(i)).collect();
        let mut set = UtxoSet::new();
        set.attach_store(store);
        assert_accepted(case, &set, "LSM reopen");
        assert_same_outputs(&utxos, &|i| reread[i.index as usize].clone(), "LSM reopen");
        drop(set);

        // And the store's named snapshot (what `snapshot-convert` reads).
        let mut snap = UtxoStore::open_from_snapshot(&path, "ledger").unwrap();
        snap.count_entries();
        let reread: Vec<_> = utxos.iter().map(|(i, _)| snap.lookup(i)).collect();
        let mut set = UtxoSet::new();
        set.attach_store(snap);
        assert_accepted(case, &set, "LSM snapshot");
        assert_same_outputs(
            &utxos,
            &|i| reread[i.index as usize].clone(),
            "LSM snapshot",
        );
    }
}

/// Ledger snapshot (in-memory UTxO backend): save, load, spend.
#[test]
fn ledger_snapshot_keeps_original_output_bytes() {
    for case in CASES {
        let utxos = produced_utxos(case);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger-snapshot.bin");

        let mut state = LedgerState::new(params());
        for (input, output) in &utxos {
            state.utxo.utxo_set.insert(input.clone(), output.clone());
        }
        state.save_snapshot(&path).unwrap();

        let loaded = LedgerState::load_snapshot(&path).unwrap();
        assert_accepted(case, &loaded.utxo.utxo_set, "ledger snapshot");
        assert_same_outputs(
            &utxos,
            &|i| loaded.utxo.utxo_set.lookup(i),
            "ledger snapshot",
        );
    }
}
