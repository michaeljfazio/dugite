//! A native reference script is sized, hashed and spent over its ORIGINAL bytes on the
//! block path, whichever way it was written, and keeps them through every store.
//!
//! cardano-ledger 95b369053fd3 (`cardano-ledger-conway-1.24.0.1`, the revision
//! cardano-node 11.2.x resolves; f649f975 reads the same):
//!
//! * `eras/conway/impl/src/Cardano/Ledger/Conway/UTxO.hs:157-170`
//!   `txNonDistinctRefScriptsSize utxo tx = getSum $ foldMap (Sum . originalBytesSize . snd)
//!   refScripts`, over `referenceInputs ∪ inputs`, feeds `getConwayMinFeeTxUtxo`, the per-tx
//!   limit (`Conway/Rules/Ledger.hs:473-477`) and the per-block limit (`Rules/Bbody.hs:371-384`);
//! * `libs/cardano-ledger-core/src/Cardano/Ledger/Core.hs:615-620`
//!   `hashScript = ScriptHash . hashWith (\x -> scriptPrefixTag x <> originalBytes x)`;
//! * `eras/babbage/impl/src/Cardano/Ledger/Babbage/TxInfo.hs:108`
//!   `transReferenceScript (SJust s) = Just . transScriptHash . hashScript @era $ s`;
//! * `Allegra/Scripts.hs:277-280`: a `Timelock` is packed in the UTxO as its memo bytes and
//!   unpacked by decoding them back into a `MemoBytes`, so the bytes survive the store.
//!
//! `RequireMOf` is `TimelockMOf !Int` (`Allegra/Scripts.hs:194-195`), decoded by cborg's
//! `decodeInt`, so a negative `m`, a long-form head and an indefinite outer array are all
//! valid and none of them survives a re-encode.
//!
//! Every test builds wire CBOR, decodes it with the production decoder and runs the
//! production entry point: `apply_block(ValidateAll)` with one-transaction blocks. The
//! stored output comes from a block that PRODUCED it, then goes through the LSM UTxO store
//! and a ledger snapshot before it is spent.

use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::utxo_store::UtxoStore;
use dugite_ledger::validation::{validate_transaction_with_context, ValidationError};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    OutputDatum, ScriptRef, Transaction, TransactionInput, TransactionOutput,
};
use dugite_primitives::value::Value;
use dugite_serialization::decode_transaction;

#[path = "common/byron_fixture.rs"]
mod byron_fixture;
use minicbor::Encoder;

const CONWAY_ERA_ID: u16 = 6;
const PV: u64 = 10;
const PLAIN_INPUT_ID: [u8; 32] = [0x77; 32];
const PRODUCER_FEE: u64 = 2_000_000;
const PLAIN_VALUE: u64 = 400_000_000;
const HOLDER_VALUE: u64 = 10_000_000;
const LOCKED_VALUE: u64 = 10_000_000;
/// Any fee in `[65_536, 2^32)` is written as a 4-byte integer, so the transaction size does
/// not depend on which fee a test tries.
const PROBE_FEE: u64 = 65_536;

/// A script padded with 20 children that carry long-form integers (`1b` + 8 bytes for a slot
/// that fits one byte), so the original is far longer than its re-encode, behind a
/// `RequireMOf` head written the non-canonical way `head` says. Every variant evaluates to
/// true (`m <= 0`, `isValidMOf`), so a spend needs no signer.
struct Variant {
    name: &'static str,
    bytes: Vec<u8>,
}

fn children_long_form() -> Vec<u8> {
    let mut v = vec![0x94]; // array(20)
    for _ in 0..20 {
        v.extend_from_slice(&[0x82, 0x04, 0x1b, 0, 0, 0, 0, 0, 0, 0, 0x05]);
    }
    v
}

fn variants() -> Vec<Variant> {
    let kids = children_long_form();
    let mut out = Vec::new();
    // m = -25 (major type 1), definite array.
    let mut a = vec![0x83, 0x03, 0x38, 0x18];
    a.extend_from_slice(&kids);
    out.push(Variant {
        name: "negative m",
        bytes: a,
    });
    // m = -(2^40) - 1, an 8-byte head.
    let mut b = vec![0x83, 0x03, 0x3b, 0, 0, 1, 0, 0, 0, 0, 0];
    b.extend_from_slice(&kids);
    out.push(Variant {
        name: "8-byte negative m",
        bytes: b,
    });
    // m = 0 in a non-minimal head, indefinite outer array.
    let mut c = vec![0x9f, 0x03, 0x18, 0x00];
    c.extend_from_slice(&kids);
    c.push(0xff);
    out.push(Variant {
        name: "non-minimal m, indefinite outer array",
        bytes: c,
    });
    out
}

fn native_script_hash(script: &[u8]) -> dugite_primitives::hash::Hash28 {
    let mut tagged = vec![0x00u8];
    tagged.extend_from_slice(script);
    blake2b_224(&tagged)
}

fn params() -> ProtocolParameters {
    let mut p = ProtocolParameters::mainnet_defaults();
    p.protocol_version_major = PV;
    p
}

fn ledger_with(utxos: &[(TransactionInput, TransactionOutput)]) -> LedgerState {
    let p = params();
    let mut ledger = LedgerState::new(p.clone());
    ledger.epochs.protocol_params = p;
    ledger.epoch_length = 100;
    for (i, o) in utxos {
        ledger.utxo.utxo_set.insert(i.clone(), o.clone());
    }
    ledger
}

fn byron_out(lovelace: u64) -> TransactionOutput {
    TransactionOutput {
        address: byron_fixture::address(),
        value: Value::lovelace(lovelace),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

fn block_of(tx: Transaction, number: u64, prev: Hash32) -> Block {
    Block {
        header: BlockHeader {
            header_hash: Hash32::from_bytes([number as u8; 32]),
            prev_hash: prev,
            issuer_vkey: vec![],
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: vec![],
                proof: vec![],
            },
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
            leios: None,
            block_number: BlockNo(number),
            slot: SlotNo(number),
            epoch_nonce: Hash32::ZERO,
            body_size: 0,
            body_hash: Hash32::ZERO,
            operational_cert: OperationalCert {
                hot_vkey: vec![],
                sequence_number: 0,
                kes_period: 0,
                sigma: vec![],
            },
            protocol_version: ProtocolVersion {
                major: PV,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: vec![tx],
        era: Era::Conway,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

fn tx_in(enc: &mut Encoder<&mut Vec<u8>>, id: &[u8; 32], ix: u8) {
    enc.array(2).unwrap();
    enc.bytes(id).unwrap();
    enc.u8(ix).unwrap();
}

fn recipient(enc: &mut Encoder<&mut Vec<u8>>, lovelace: u64, ref_script: Option<&[u8]>) {
    enc.map(if ref_script.is_some() { 3 } else { 2 }).unwrap();
    enc.u8(0).unwrap();
    let mut addr = vec![0x61u8];
    addr.extend_from_slice(&[0xBB; 28]);
    enc.bytes(&addr).unwrap();
    enc.u8(1).unwrap();
    enc.u64(lovelace).unwrap();
    if let Some(script) = ref_script {
        let mut inner = vec![0x82, 0x00];
        inner.extend_from_slice(script);
        enc.u8(3).unwrap();
        enc.tag(minicbor::data::Tag::new(24)).unwrap();
        enc.bytes(&inner).unwrap();
    }
}

fn script_locked(enc: &mut Encoder<&mut Vec<u8>>, lovelace: u64, script: &[u8]) {
    enc.map(2).unwrap();
    enc.u8(0).unwrap();
    let mut addr = vec![0x71u8]; // enterprise, script credential, mainnet
    addr.extend_from_slice(native_script_hash(script).as_bytes());
    enc.bytes(&addr).unwrap();
    enc.u8(1).unwrap();
    enc.u64(lovelace).unwrap();
}

/// The producing tx: spends a plain output and creates #0 (the reference script holder),
/// #1 (locked by the script) and #2 (change).
fn producer_cbor(script: &[u8]) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(4).unwrap();
    enc.map(3).unwrap();
    enc.u8(0).unwrap();
    enc.array(1).unwrap();
    tx_in(&mut enc, &PLAIN_INPUT_ID, 0);
    enc.u8(1).unwrap();
    enc.array(3).unwrap();
    recipient(&mut enc, HOLDER_VALUE, Some(script));
    script_locked(&mut enc, LOCKED_VALUE, script);
    recipient(
        &mut enc,
        PLAIN_VALUE - PRODUCER_FEE - HOLDER_VALUE - LOCKED_VALUE,
        None,
    );
    enc.u8(2).unwrap();
    enc.u64(PRODUCER_FEE).unwrap();
    enc.map(0).unwrap();
    enc.bool(true).unwrap();
    enc.null().unwrap();
    buf
}

/// The spending tx: spends output #1 of `producer`, references output #0 for the script.
fn spender_cbor(producer: &Hash32, fee: u64) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(4).unwrap();
    enc.map(4).unwrap();
    enc.u8(0).unwrap();
    enc.array(1).unwrap();
    tx_in(&mut enc, producer.as_bytes(), 1);
    enc.u8(1).unwrap();
    enc.array(1).unwrap();
    recipient(&mut enc, LOCKED_VALUE - fee, None);
    enc.u8(2).unwrap();
    enc.u64(fee).unwrap();
    enc.u8(18).unwrap();
    enc.array(1).unwrap();
    tx_in(&mut enc, producer.as_bytes(), 0);
    enc.map(0).unwrap();
    enc.bool(true).unwrap();
    enc.null().unwrap();
    buf
}

struct Produced {
    producer_hash: Hash32,
    holder: (TransactionInput, TransactionOutput),
    locked: (TransactionInput, TransactionOutput),
    ledger: LedgerState,
}

/// Apply the producing block under `ValidateAll`; the outputs are the ones block application
/// stores.
fn produce(script: &[u8]) -> Produced {
    let mut tx =
        decode_transaction(CONWAY_ERA_ID, &producer_cbor(script)).expect("decode producer");
    // The producer spends a UTxO at the fixture Byron address: it needs its witness.
    tx.witness_set
        .vkey_witnesses
        .push(byron_fixture::witness(&tx.hash));
    let hash = tx.hash;
    let mut ledger = ledger_with(&[(
        TransactionInput {
            transaction_id: Hash32::from_bytes(PLAIN_INPUT_ID),
            index: 0,
        },
        byron_out(PLAIN_VALUE),
    )]);
    ledger
        .apply_block(
            &block_of(tx, 1, Hash32::ZERO),
            BlockValidationMode::ValidateAll,
        )
        .expect("the producing block applies");
    let get = |ix: u32| {
        let i = TransactionInput {
            transaction_id: hash,
            index: ix,
        };
        let o = ledger.utxo.utxo_set.lookup(&i).expect("output stored");
        (i, o)
    };
    Produced {
        producer_hash: hash,
        holder: get(0),
        locked: get(1),
        ledger,
    }
}

fn spender(producer: &Hash32, fee: u64) -> Transaction {
    decode_transaction(CONWAY_ERA_ID, &spender_cbor(producer, fee)).expect("decode spender")
}

/// The minimum fee dugite demands for the spender over `utxos`, read from `FeeTooSmall`.
fn demanded_minimum(producer: &Hash32, utxos: &[(TransactionInput, TransactionOutput)]) -> u64 {
    let tx = spender(producer, PROBE_FEE);
    let mut set = UtxoSet::new();
    for (i, o) in utxos {
        set.insert(i.clone(), o.clone());
    }
    let size = tx.raw_cbor.as_ref().expect("raw").len() as u64;
    let errors =
        validate_transaction_with_context(&tx, &set, &params(), 10, size, None, Default::default())
            .err()
            .unwrap_or_default();
    errors
        .iter()
        .find_map(|e| match e {
            ValidationError::FeeTooSmall { minimum, .. } => Some(*minimum),
            _ => None,
        })
        .unwrap_or_else(|| panic!("a {PROBE_FEE} fee must be too small, got {errors:?}"))
}

/// Apply the spender as block 2 on top of `prev` (the tip the ledger is at: the zero hash
/// for a ledger rebuilt from stored UTxOs, block 1's hash after the producing block).
fn apply_spender_after(
    ledger: &mut LedgerState,
    producer: &Hash32,
    fee: u64,
    prev: Hash32,
) -> Result<(), String> {
    ledger
        .apply_block(
            &block_of(spender(producer, fee), 2, prev),
            BlockValidationMode::ValidateAll,
        )
        .map_err(|e| e.to_string())
}

fn apply_spender(ledger: &mut LedgerState, producer: &Hash32, fee: u64) -> Result<(), String> {
    apply_spender_after(ledger, producer, fee, Hash32::ZERO)
}

/// The size Haskell's fee is computed on: the transaction without its `is_valid` byte
/// (`toCBORForSizeComputation`).
fn fee_size(producer: &Hash32) -> u64 {
    spender_cbor(producer, PROBE_FEE).len() as u64 - 1
}

fn script_ref_bytes(
    out: &TransactionOutput,
) -> (&[u8], &dugite_primitives::transaction::NativeScript) {
    match &out.script_ref {
        Some(ScriptRef::NativeScript {
            script,
            raw_cbor: Some(bytes),
        }) => (bytes, script),
        other => panic!("expected a native reference script with original bytes, got {other:?}"),
    }
}

fn lsm_round_trip(
    utxos: &[(TransactionInput, TransactionOutput)],
) -> Vec<(TransactionInput, TransactionOutput)> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("utxo-store");
    {
        let mut store = UtxoStore::open(&path).unwrap();
        for (i, o) in utxos {
            store.insert(i.clone(), o.clone());
        }
        store.flush().unwrap();
    }
    let store = UtxoStore::open(&path).unwrap();
    utxos
        .iter()
        .map(|(i, _)| (i.clone(), store.lookup(i).expect("stored")))
        .collect()
}

/// Preconditions that make every other assertion mean something: the script is valid, its
/// original is not its re-encode, and the hash that locks output #1 is over the original.
#[test]
fn variants_are_valid_and_differ_from_their_reencode() {
    for v in variants() {
        let decoded = dugite_serialization::decode_native_script_cbor(&v.bytes)
            .unwrap_or_else(|e| panic!("{}: must decode: {e}", v.name));
        let reencoded = dugite_serialization::encode_native_script(&decoded);
        assert_ne!(reencoded, v.bytes, "{}", v.name);
        assert!(reencoded.len() < v.bytes.len(), "{}", v.name);
        assert_ne!(
            native_script_hash(&reencoded),
            native_script_hash(&v.bytes),
            "{}",
            v.name
        );
    }
}

/// (a) The reference-script fee is charged on the original length, on the block path.
#[test]
fn block_apply_charges_the_ref_script_fee_on_the_original_length() {
    for v in variants() {
        let p = produce(&v.bytes);
        let utxos = [p.holder.clone(), p.locked.clone()];
        let (stored, decoded) = script_ref_bytes(&p.holder.1);
        assert_eq!(stored, v.bytes.as_slice(), "{}: stored bytes", v.name);
        let original = v.bytes.len() as u64;
        let reencoded = dugite_serialization::encode_native_script(decoded).len() as u64;
        assert!(original > reencoded + 100, "{}", v.name);

        // Haskell's `getMinFeeTx`: `a * size + b + refScriptsFee`, 15 per byte below 25 KiB.
        let prm = params();
        let expected = |script_len: u64| {
            prm.min_fee_a * fee_size(&p.producer_hash) + prm.min_fee_b + 15 * script_len
        };
        let via: [(&str, Vec<(TransactionInput, TransactionOutput)>); 2] = [
            ("block apply", utxos.to_vec()),
            ("LSM reload", lsm_round_trip(&utxos)),
        ];
        for (path, stored_utxos) in via {
            assert_eq!(
                demanded_minimum(&p.producer_hash, &stored_utxos),
                expected(original),
                "{} via {path}: the fee is charged on the original {original} B, not the \
                 {reencoded} B re-encode",
                v.name
            );
        }

        // It decides: the exact fee is applied, the re-encode's fee is refused.
        let mut ok = ledger_with(&utxos);
        apply_spender(&mut ok, &p.producer_hash, expected(original))
            .unwrap_or_else(|e| panic!("{}: the exact fee must apply: {e}", v.name));
        let mut short = ledger_with(&utxos);
        let err = apply_spender(&mut short, &p.producer_hash, expected(reencoded))
            .expect_err("a fee covering only the re-encode must be refused");
        assert!(
            err.to_lowercase().contains("fee"),
            "{}: refused for the fee, got: {err}",
            v.name
        );
    }
}

/// (b) The output is spendable after a UTxO-store save and reload, and after a ledger
/// snapshot, because the script hash is taken over the original bytes both times.
#[test]
fn block_apply_spends_the_output_after_store_and_snapshot_reload() {
    for v in variants() {
        let p = produce(&v.bytes);
        let utxos = [p.holder.clone(), p.locked.clone()];
        let fee = 1_000_000;

        // Control: straight from the producing block's ledger.
        let mut direct = p.ledger;
        apply_spender_after(
            &mut direct,
            &p.producer_hash,
            fee,
            Hash32::from_bytes([1u8; 32]),
        )
        .unwrap_or_else(|e| panic!("{}: direct spend: {e}", v.name));

        // LSM store reload.
        let mut ledger = ledger_with(&lsm_round_trip(&utxos));
        apply_spender(&mut ledger, &p.producer_hash, fee)
            .unwrap_or_else(|e| panic!("{}: spend after LSM reload: {e}", v.name));
        assert!(
            !ledger.utxo.utxo_set.contains(&p.locked.0),
            "{}: the locked output is spent",
            v.name
        );

        // Ledger snapshot reload.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger-snapshot.bin");
        ledger_with(&utxos).save_snapshot(&path).unwrap();
        let mut loaded = LedgerState::load_snapshot(&path).unwrap();
        apply_spender(&mut loaded, &p.producer_hash, fee)
            .unwrap_or_else(|e| panic!("{}: spend after snapshot reload: {e}", v.name));
        assert!(!loaded.utxo.utxo_set.contains(&p.locked.0));

        // Negative control: the same outputs stripped of their original bytes, which is what
        // a store that dropped them hands back, are NOT spendable (the hash no longer
        // matches the script credential). This shows the spend above depends on the bytes.
        let mut stripped = utxos.to_vec();
        if let Some(ScriptRef::NativeScript { raw_cbor, .. }) = &mut stripped[0].1.script_ref {
            *raw_cbor = None;
        }
        stripped[0].1.raw_cbor = None;
        let mut lost = ledger_with(&stripped);
        assert!(
            apply_spender(&mut lost, &p.producer_hash, fee).is_err(),
            "{}: without the original bytes the script hash cannot match",
            v.name
        );
    }
}

/// (c) The `referenceScript` hash a Plutus script sees in TxInfo is the original-bytes hash,
/// for the output as block application stored it and as each store returns it.
#[test]
fn txinfo_reference_script_hash_is_the_original_bytes_hash() {
    for v in variants() {
        let p = produce(&v.bytes);
        let want = native_script_hash(&v.bytes);
        let utxos = [p.holder.clone(), p.locked.clone()];
        let stored: Vec<(&str, TransactionOutput)> = vec![
            ("block apply", p.holder.1.clone()),
            ("LSM reload", lsm_round_trip(&utxos).remove(0).1),
        ];
        for (path, out) in stored {
            let txout = dugite_uplc::tx_info_populate::output_to_plutus(&out).expect("TxInfo");
            assert_eq!(
                txout.reference_script.expect("referenceScript is set"),
                *want.as_bytes(),
                "{} via {path}",
                v.name
            );
            // The evaluator is handed the output's wire bytes, or a re-encode of it.
            let wire = dugite_serialization::encode_transaction_output(&out);
            let decoded =
                dugite_serialization::decode_transaction_output(CONWAY_ERA_ID, &wire).unwrap();
            let again = dugite_uplc::tx_info_populate::output_to_plutus(&decoded).unwrap();
            assert_eq!(
                again.reference_script.expect("referenceScript is set"),
                *want.as_bytes(),
                "{} via {path}, re-encoded output",
                v.name
            );
        }
    }
}
