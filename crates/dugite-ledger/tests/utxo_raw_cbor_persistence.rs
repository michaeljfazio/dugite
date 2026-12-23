//! A stored reference NATIVE script must keep its ORIGINAL bytes (#1275).
//!
//! cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5:
//!
//! * `hashScript = hashWith (\x -> scriptPrefixTag x <> originalBytes x)`
//!   (`libs/cardano-ledger-core/src/Cardano/Ledger/Core.hs:603-608`);
//! * a native script is `newtype Timelock era = MkTimelock (MemoBytes ...)`
//!   (`eras/allegra/impl/src/Cardano/Ledger/Allegra/Scripts.hs:253`), whose
//!   `originalBytes`/`originalBytesSize` are the memoized bytes
//!   (`libs/cardano-ledger-core/src/Cardano/Ledger/MemoBytes/Internal.hs:194-196`);
//! * `BabbageTxOut` keeps the reference script as `Script era`
//!   (`eras/babbage/impl/src/Cardano/Ledger/Babbage/TxOut.hs:145-149`), so the
//!   memo bytes live as long as the UTxO does.
//!
//! dugite now keeps those bytes on `ScriptRef::NativeScript` itself. Before,
//! it recovered them from the whole output's `raw_cbor`, which the LSM store
//! and ledger snapshots never persisted. A script written with
//! indefinite-length arrays then got the wrong hash after a restart, and a
//! transaction cardano-node accepted was rejected with `MissingScriptWitness`;
//! TxInfo `referenceScript` was wrong on every path; and the Conway
//! reference-script fee was sized by the re-encode instead of
//! `originalBytesSize`.
//!
//! Every transaction here is REAL preprod data (see
//! `tests/fixtures/utxo_raw_cbor_1275/README.md`). Each spending tx has one
//! input and one reference input, both outputs of the same producing tx:
//! output #0 carries the `atLeast` timelock as its reference script, output #1
//! is locked by that script. The outputs are produced by `decode_transaction`
//! on the producing tx, exactly as block application stores them.
//!
//! The real scripts write their long list with an end mark, as dugite's
//! encoder does too, so a re-encode of them has the same bytes and cannot show
//! the defect. The tests therefore store one change to them: the same script
//! with the list's length written out (`98 n`), which the ledger's decoder
//! accepts and dugite's encoder never writes for more than 23 scripts. Output
//! #1 is locked by that script's hash. The spending tx and its signatures are
//! the real ones, and the script is as long as the real one.

use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::utxo_store::UtxoStore;
use dugite_ledger::validation::{
    validate_transaction_with_context, ValidationContext, ValidationError,
};
use dugite_ledger::LedgerState;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{
    NativeScript, ScriptRef, Transaction, TransactionInput, TransactionOutput,
};
use dugite_serialization::decode_transaction;

const CONWAY_ERA_ID: u16 = 6;
const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/utxo_raw_cbor_1275"
);

// ── API boundary ─────────────────────────────────────────────────────────────
//
// The only code here that names the shape of `ScriptRef::NativeScript`.

/// The decoded native reference script of `out`.
fn native_ref(out: &TransactionOutput) -> &NativeScript {
    match &out.script_ref {
        Some(ScriptRef::NativeScript { script, .. }) => script,
        other => panic!("expected a native reference script, got {other:?}"),
    }
}

/// `out` with every copy of its original bytes removed: the output's own
/// `raw_cbor` and the reference script's memo bytes. What a store that
/// dropped them would hand back.
fn without_original_bytes(out: &TransactionOutput) -> TransactionOutput {
    let mut out = out.clone();
    out.raw_cbor = None;
    if let Some(ScriptRef::NativeScript { raw_cbor, .. }) = &mut out.script_ref {
        *raw_cbor = None;
    }
    out
}

// ─────────────────────────────────────────────────────────────────────────────

/// One preprod case: a producing tx whose outputs #0 (reference script) and
/// #1 (script-locked) are consumed by a spending tx in a later block.
struct Case {
    producing_file: &'static str,
    producing_hash: &'static str,
    spending_file: &'static str,
    spending_hash: &'static str,
    /// Slot of the block that contains the spending tx.
    spending_slot: u64,
    /// The script hash on preprod: the payment credential of output #1, and
    /// the hash Koios reports for output #0's reference script.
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

/// The two stored UTxOs the spending tx needs, with the reference script
/// written with its list's length (see the module docs) and output #1 locked
/// by that script's hash.
fn produced_utxos(case: &Case) -> Vec<(TransactionInput, TransactionOutput)> {
    let mut utxos = real_utxos(case);
    let script = with_list_length(&utxos[0].1);
    let hash = native_hash_hex(&script);
    utxos[0].1 = output_with_native_ref(&utxos[0].1, &script);

    let mut locked = utxos[1].1.raw_cbor.clone().expect("decoded output");
    let old = hex::decode(case.script_hash).unwrap();
    let at: Vec<usize> = (0..=locked.len() - old.len())
        .filter(|&i| locked[i..i + old.len()] == old[..])
        .collect();
    assert_eq!(
        at.len(),
        1,
        "output #1 names the script once, in its address"
    );
    locked[at[0]..at[0] + old.len()].copy_from_slice(&hex::decode(hash).unwrap());
    utxos[1].1 = dugite_serialization::decode_transaction_output(CONWAY_ERA_ID, &locked)
        .expect("a valid Conway output");
    utxos
}

/// The real reference script of `out` with the length of its top list written
/// (`98 n ..`) where preprod's has the end mark (`9f .. ff`): the same script
/// and the same number of bytes. One preprod script is an `atLeast` of 160
/// keys, the other an `all` of 24 `atLeast`s.
fn with_list_length(out: &TransactionOutput) -> Vec<u8> {
    let count = match native_ref(out) {
        NativeScript::ScriptNOfK(_, scripts) | NativeScript::ScriptAll(scripts) => scripts.len(),
        other => panic!("expected a list of scripts, got {other:?}"),
    };
    assert!((24..=255).contains(&count), "{count} scripts");
    let mut script = original_script_bytes(out);
    let start = script
        .iter()
        .position(|&b| b == 0x9f)
        .expect("an end-marked list");
    assert!(start <= 4 && script.pop() == Some(0xff), "not the top list");
    script.splice(start..=start, [0x98, count as u8]);
    script
}

/// The hash of the script that [`produced_utxos`] stores.
fn stored_script_hash(case: &Case) -> String {
    native_hash_hex(&original_script_bytes(&produced_utxos(case)[0].1))
}

/// The two outputs as the producing tx has them.
fn real_utxos(case: &Case) -> Vec<(TransactionInput, TransactionOutput)> {
    let producing = decode(case.producing_file, case.producing_hash);
    (0..2u32)
        .map(|index| {
            let output = producing.body.outputs[index as usize].clone();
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

/// The script's original bytes, recovered from the producing tx's wire bytes
/// independently of the decoder's `ScriptRef`.
fn original_script_bytes(out: &TransactionOutput) -> Vec<u8> {
    dugite_serialization::reference_native_script_original_bytes(
        out.raw_cbor
            .as_deref()
            .expect("decoded output keeps its wire bytes"),
        dugite_primitives::era::Era::Conway,
    )
    .expect("original script bytes are recoverable from the output's wire bytes")
}

fn native_hash_hex(bytes: &[u8]) -> String {
    let mut tagged = vec![0x00];
    tagged.extend_from_slice(bytes);
    dugite_primitives::hash::blake2b_224(&tagged).to_hex()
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

fn validate_tx(case: &Case, tx: &Transaction, utxo: &UtxoSet) -> Result<(), Vec<ValidationError>> {
    let size = tx.raw_cbor.as_ref().map_or(0, |c| c.len() as u64);
    validate_transaction_with_context(
        tx,
        utxo,
        &params(),
        case.spending_slot,
        size,
        None,
        ValidationContext::default(),
    )
}

fn validate(case: &Case, utxo: &UtxoSet) -> Result<(), Vec<ValidationError>> {
    validate_tx(case, &decode(case.spending_file, case.spending_hash), utxo)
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

/// The stored reference script must come back whole, original bytes included.
fn assert_same_script_refs(
    original: &[(TransactionInput, TransactionOutput)],
    read_back: &[TransactionOutput],
    path: &str,
) {
    for ((_, want), got) in original.iter().zip(read_back) {
        assert_eq!(
            got.script_ref, want.script_ref,
            "{path}: the stored reference script must keep its original bytes"
        );
    }
}

/// Write the outputs to an LSM store, close it, reopen it and read them back.
fn lsm_round_trip(utxos: &[(TransactionInput, TransactionOutput)]) -> Vec<TransactionOutput> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("utxo-store");
    {
        let mut store = UtxoStore::open(&path).unwrap();
        for (input, output) in utxos {
            store.insert(input.clone(), output.clone());
        }
        store.flush().unwrap();
    }
    let store = UtxoStore::open(&path).unwrap();
    utxos
        .iter()
        .map(|(i, _)| store.lookup(i).expect("stored"))
        .collect()
}

/// Save the outputs in a ledger snapshot and load it back.
fn snapshot_round_trip(utxos: &[(TransactionInput, TransactionOutput)]) -> Vec<TransactionOutput> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger-snapshot.bin");
    let mut state = LedgerState::new(params());
    for (input, output) in utxos {
        state.utxo.utxo_set.insert(input.clone(), output.clone());
    }
    state.save_snapshot(&path).unwrap();
    let loaded = LedgerState::load_snapshot(&path).unwrap();
    utxos
        .iter()
        .map(|(i, _)| loaded.utxo.utxo_set.lookup(i).expect("stored"))
        .collect()
}

/// The `referenceScript` hash a Plutus script sees for `out` in TxInfo.
///
/// Mirrors the production path: `plutus.rs` hands the evaluator the output's
/// wire bytes, or a re-encode when it has none; `phase_two` decodes them with
/// `decode_transaction_output`; `output_to_plutus` builds the TxInfo output.
fn txinfo_reference_script_hash(out: &TransactionOutput) -> String {
    let cbor = out
        .raw_cbor
        .clone()
        .unwrap_or_else(|| dugite_serialization::encode_transaction_output(out));
    let decoded = dugite_serialization::decode_transaction_output(CONWAY_ERA_ID, &cbor)
        .expect("the evaluator decodes the output");
    let txout = dugite_uplc::tx_info_populate::output_to_plutus(&decoded).expect("TxInfo output");
    hex::encode(txout.reference_script.expect("referenceScript is set"))
}

/// The fixtures exercise the defect: output #0's reference script hashes to
/// output #1's credential only over its ORIGINAL bytes, never over a
/// re-encode. Without this, the tests below could pass on a script whose
/// re-encode happens to be byte-identical.
#[test]
fn fixtures_carry_a_script_whose_reencode_hashes_differently() {
    for case in CASES {
        // Preprod's own bytes: dugite's encoder writes them as they are.
        let real = real_utxos(case);
        let preprod = original_script_bytes(&real[0].1);
        assert_eq!(native_hash_hex(&preprod), case.script_hash);
        assert_eq!(
            dugite_serialization::encode_native_script(native_ref(&real[0].1)),
            preprod
        );

        let utxos = produced_utxos(case);
        let (_, ref_out) = &utxos[0];
        assert_eq!(
            native_ref(ref_out),
            native_ref(&real[0].1),
            "the same script"
        );
        let original = original_script_bytes(ref_out);
        assert_eq!(original.len(), preprod.len(), "and as long");
        let reencoded = dugite_serialization::encode_native_script(native_ref(ref_out));
        assert_ne!(
            native_hash_hex(&reencoded),
            native_hash_hex(&original),
            "the re-encode must differ, or this fixture cannot detect the defect"
        );
    }
}

/// Baseline: straight from the decoder, the txs are accepted. Negative
/// control: with every copy of the original bytes removed, they are rejected
/// for a missing script witness. Together these prove the persistence tests
/// below measure exactly the lost-bytes defect.
#[test]
fn decoded_outputs_are_accepted_and_stripped_outputs_are_not() {
    for case in CASES {
        assert_accepted(case, &in_memory(&real_utxos(case)), "preprod's outputs");
        let utxos = produced_utxos(case);
        assert_accepted(case, &in_memory(&utxos), "decoder");

        let stripped: Vec<_> = utxos
            .iter()
            .map(|(i, o)| (i.clone(), without_original_bytes(o)))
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

/// LSM store: write, close, reopen, read, spend. Also through the store's
/// named snapshot (what `snapshot-convert` reads).
#[test]
fn lsm_store_keeps_original_script_bytes_across_reopen() {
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

        let mut store = UtxoStore::open(&path).unwrap();
        store.count_entries();
        let reread: Vec<_> = utxos
            .iter()
            .map(|(i, _)| store.lookup(i).unwrap())
            .collect();
        let mut set = UtxoSet::new();
        set.attach_store(store);
        assert_accepted(case, &set, "LSM reopen");
        assert_same_script_refs(&utxos, &reread, "LSM reopen");
        drop(set);

        let mut snap = UtxoStore::open_from_snapshot(&path, "ledger").unwrap();
        snap.count_entries();
        let reread: Vec<_> = utxos.iter().map(|(i, _)| snap.lookup(i).unwrap()).collect();
        let mut set = UtxoSet::new();
        set.attach_store(snap);
        assert_accepted(case, &set, "LSM snapshot");
        assert_same_script_refs(&utxos, &reread, "LSM snapshot");
    }
}

/// Ledger snapshot (in-memory UTxO backend): save, load, spend.
#[test]
fn ledger_snapshot_keeps_original_script_bytes() {
    for case in CASES {
        let utxos = produced_utxos(case);
        let reread = snapshot_round_trip(&utxos);
        let loaded = in_memory(
            &utxos
                .iter()
                .map(|(i, _)| i.clone())
                .zip(reread.iter().cloned())
                .collect::<Vec<_>>(),
        );
        assert_accepted(case, &loaded, "ledger snapshot");
        assert_same_script_refs(&utxos, &reread, "ledger snapshot");
    }
}

/// A stored reference native script is EVALUATED, by its original-bytes hash,
/// on every path the output takes (#1279 on top of #1275). Haskell's
/// `validateFailedBabbageScripts` evaluates the needed scripts that are
/// provided, reference scripts included
/// (`eras/babbage/impl/src/Cardano/Ledger/Babbage/Rules/Utxow.hs:211-229`,
/// cardano-ledger f649f975). Here the script locks a spending input, so it is
/// needed. This test strips the spending tx's vkey witnesses, so the real
/// `atLeast` script cannot be satisfied. It must then fail as
/// `NativeScriptFailed`, naming the ORIGINAL-bytes hash, rather than vanishing
/// as `MissingScriptWitness`. The output's own `raw_cbor` is cleared on
/// every path, so the bytes can come only from the script's own memo bytes,
/// the persisted source. The signed tx is accepted on the same paths, which
/// `assert_accepted` covers in the tests above.
#[test]
fn stored_reference_native_script_is_evaluated_by_its_original_hash() {
    for case in CASES {
        let utxos = produced_utxos(case);
        let mut unsigned = decode(case.spending_file, case.spending_hash);
        unsigned.witness_set.vkey_witnesses.clear();
        let paths: Vec<(&str, Vec<TransactionOutput>)> = vec![
            ("decoder", utxos.iter().map(|(_, o)| o.clone()).collect()),
            ("LSM reopen", lsm_round_trip(&utxos)),
            ("ledger snapshot", snapshot_round_trip(&utxos)),
        ];
        for (path, outputs) in paths {
            let set = in_memory(
                &utxos
                    .iter()
                    .map(|(i, _)| i.clone())
                    .zip(outputs.into_iter().map(|mut o| {
                        o.raw_cbor = None;
                        o
                    }))
                    .collect::<Vec<_>>(),
            );
            let errors = validate_tx(case, &unsigned, &set).expect_err("unsigned must fail");
            let native: Vec<&Vec<String>> = errors
                .iter()
                .filter_map(|e| match e {
                    ValidationError::NativeScriptFailed { hashes } => Some(hashes),
                    _ => None,
                })
                .collect();
            assert_eq!(
                native,
                vec![&vec![stored_script_hash(case)]],
                "{path}: the stored script must be evaluated under its original hash: {errors:?}"
            );
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::MissingScriptWitness(_))),
                "{path}: the stored script must be found: {errors:?}"
            );
        }
    }
}

/// Plutus TxInfo `referenceScript` is `hashScript` of the script, so it must
/// be the script's real hash on every path a stored output takes. It used to
/// re-encode the script on all of them, giving `f9fb32c0...` for
/// `8ec13824#0` instead of `a5dd2449...`.
#[test]
fn txinfo_reference_script_hash_is_the_script_hash_on_every_path() {
    for case in CASES {
        let utxos = produced_utxos(case);
        let paths = [
            ("decoder", utxos[0].1.clone()),
            ("LSM round trip", lsm_round_trip(&utxos)[0].clone()),
            (
                "snapshot round trip",
                snapshot_round_trip(&utxos)[0].clone(),
            ),
        ];
        for (path, out) in paths {
            assert_eq!(
                txinfo_reference_script_hash(&out),
                stored_script_hash(case),
                "TxInfo referenceScript of {}#0 via {path}",
                case.producing_hash
            );
        }
    }
}

/// A non-canonical but valid native script that is LONGER than its re-encode:
/// `RequireAnyOf` over 20 `RequireTimeStart 5`, each slot written as an 8-byte
/// integer (`1b 00 00 00 00 00 00 00 05`) instead of the one-byte `05`. CBOR
/// decoders accept the long form, as Haskell's does; a re-encode is 160 B
/// shorter.
fn long_noncanonical_script() -> Vec<u8> {
    let mut script = vec![0x82, 0x02, 0x94];
    for _ in 0..20 {
        script.extend_from_slice(&[0x82, 0x04, 0x1b, 0, 0, 0, 0, 0, 0, 0, 0x05]);
    }
    script
}

/// `like` with its reference script replaced by `script_cbor`, built the way
/// block application builds a stored output: by decoding its wire CBOR.
fn output_with_native_ref(like: &TransactionOutput, script_cbor: &[u8]) -> TransactionOutput {
    use dugite_serialization::{encode_bytes, encode_map_header, encode_tag, encode_uint};
    let mut script_ref = vec![0x82, 0x00];
    script_ref.extend_from_slice(script_cbor);
    let mut cbor = encode_map_header(3);
    cbor.extend(encode_uint(0));
    cbor.extend(encode_bytes(&like.address.to_bytes()));
    cbor.extend(encode_uint(1));
    cbor.extend(encode_uint(like.value.coin.0));
    cbor.extend(encode_uint(3));
    cbor.extend(encode_tag(24));
    cbor.extend(encode_bytes(&script_ref));
    dugite_serialization::decode_transaction_output(CONWAY_ERA_ID, &cbor)
        .expect("a valid Conway output")
}

/// The Conway reference-script fee is charged on `originalBytesSize` of each
/// reference script: `txNonDistinctRefScriptsSize` sums `originalBytesSize`
/// (cardano-ledger f649f975 `eras/conway/impl/src/Cardano/Ledger/Conway/UTxO.hs:166-170`),
/// the same total that the per-tx and per-block reference-script size limits
/// read. Sizing by the re-encode under-charges a script that is longer than
/// its re-encode, so dugite would accept (or forge) a tx whose fee Haskell
/// rejects.
///
/// The stored fixture scripts are as long as their re-encodes (only their
/// bytes differ), so this test puts a synthetic non-canonical script in the
/// reference input of the real spending tx. The tx then also fails for a
/// missing script witness; the test reads only the `FeeTooSmall` minimum.
#[test]
fn reference_script_fee_is_charged_on_the_original_script_length() {
    let case = &CASE_5182921;
    let mut utxos = produced_utxos(case);
    let script = long_noncanonical_script();
    utxos[0].1 = output_with_native_ref(&utxos[0].1, &script);

    let original_len = script.len() as u64;
    let reencoded_len =
        dugite_serialization::encode_native_script(native_ref(&utxos[0].1)).len() as u64;
    assert_eq!((original_len, reencoded_len), (223, 63));
    let price = params().min_fee_ref_script_cost_per_byte;
    let ref_fee = |len: u64| len * price.numerator / price.denominator;

    // The minimum fee dugite demands, read from `FeeTooSmall`.
    let minimum = |utxos: &[(TransactionInput, TransactionOutput)], fee: u64| {
        let mut tx = decode(case.spending_file, case.spending_hash);
        tx.body.fee = dugite_primitives::value::Lovelace(fee);
        let errors = validate_tx(case, &tx, &in_memory(utxos))
            .err()
            .unwrap_or_default();
        errors.iter().find_map(|e| match e {
            ValidationError::FeeTooSmall { minimum, .. } => Some(*minimum),
            _ => None,
        })
    };

    // Base: the same tx with no reference script at all.
    let mut no_ref = utxos.clone();
    no_ref[0].1.script_ref = None;
    no_ref[0].1.raw_cbor = None;
    let base = minimum(&no_ref, 0).expect("a zero fee is too small");

    for (path, stored) in [
        ("decoder", utxos.iter().map(|(_, o)| o.clone()).collect()),
        ("LSM round trip", lsm_round_trip(&utxos)),
        ("snapshot round trip", snapshot_round_trip(&utxos)),
    ] {
        let stored: Vec<_> = utxos.iter().map(|(i, _)| i.clone()).zip(stored).collect();
        assert_eq!(
            minimum(&stored, 0),
            Some(base + ref_fee(original_len)),
            "{path}: the reference-script fee is charged on the original \
             {original_len} B, not the {reencoded_len} B re-encode"
        );
        // It decides: a fee covering only the re-encode is too small, as in Haskell.
        let short = base + ref_fee(reencoded_len);
        assert!(
            minimum(&stored, short).is_some(),
            "{path}: a fee of {short} covers only the re-encode and must be rejected"
        );
    }
}
