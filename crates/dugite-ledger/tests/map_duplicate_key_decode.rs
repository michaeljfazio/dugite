//! Repeated keys in the witness set, the block auxiliary-data set, metadata labels, withdrawals
//! and voting procedures, through the decode paths block apply and the mempool use (#1377).
//!
//! cardano-ledger rev 95b369053fd3. Every era decodes at `eraProtVerLow`: blocks through
//! `decodeShelleyBlock` and mempool transactions through the `GenTx` `FromCBOR`, both
//! `eraDecoder @era` (ouroboros-consensus `Shelley/Ledger/Block.hs` L347-354,
//! `Shelley/Ledger/Mempool.hs` L314-319). The decoder versions are Shelley 2, Allegra 3, Mary 4,
//! Alonzo 5, Babbage 7, Conway 9, Dijkstra 12, so the only version boundary between real eras is
//! Babbage (7) against Conway (9).
//!
//! | map | Haskell decoder | repeated key |
//! |---|---|---|
//! | witness set | `SparseKeyed` (`Shelley/TxWits.hs` L242-253, `Alonzo/TxWits.hs` L627-628) | refused in every era, no version gate |
//! | aux-data set (tx index -> aux data) | `IntMap`, `decodeIntMap` (`Decoder.hs` L848-868) | refused from version 9, last wins below |
//! | metadata labels | `Map Word64 Metadatum`, `decodeMap` (`Decoder.hs` L800-820) | refused from version 9, last wins below |
//! | withdrawals | `Map AccountAddress Coin`, `decodeMap` (`Address.hs` L980-982) | refused from version 9, last wins below |
//! | voting procedures | `decodeMapByKey`, outer and inner (`Procedures.hs` L447-455) | refused from version 9 (Conway and Dijkstra only) |
//!
//! `Metadatum::Map` is a list of pairs (`Metadata.hs` L62, `decodeMapN` L240-257), so a repeated key INSIDE a
//! metadatum is never an error.
//!
//! Each case builds wire bytes and runs them through `decode_block` and `decode_block_minimal`
//! (block apply) and `decode_transaction` (the N2C `LocalTxSubmission` and N2N `TxSubmission2`
//! entry the mempool uses). The control rows decode and apply the same bytes without the repeat,
//! so a refusal can only be the repeated key.

#[path = "../../dugite-serialization/tests/support/dijkstra.rs"]
mod dijkstra;

use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{
    OutputDatum, TransactionInput, TransactionMetadatum, TransactionOutput,
};
use dugite_primitives::value::{Lovelace, Value};
use dugite_serialization::{decode_block, decode_block_minimal, decode_transaction};

#[path = "common/byron_fixture.rs"]
mod byron_fixture;

const INPUT_ID: [u8; 32] = [0x77; 32];
const INPUT_VALUE: u64 = 10_000_000;
const FEE: u64 = 2_000_000;

struct EraCase {
    name: &'static str,
    /// HFC era tag of the block envelope.
    tag: u8,
    /// `decode_transaction` era id.
    era_id: u16,
    /// Real block vector whose header is reused (the decoder family picks the era). Not for
    /// Dijkstra, which has a block of its own.
    vector: &'static str,
    /// Protocol major version of the ledger the block is applied to.
    protocol_major: u64,
    /// Alonzo to Conway blocks carry a fifth element, the invalid-tx index list.
    five_elements: bool,
    /// Shelley's body also requires key 3 (ttl).
    needs_ttl: bool,
    /// Conway wraps the input set in tag 258.
    tagged_inputs: bool,
    /// Alonzo through Conway transactions carry the `isValid` flag; Dijkstra (CIP-0167) does not.
    has_is_valid: bool,
    /// The Haskell decoder version (`eraProtVerLow`).
    decoder_version: u8,
}

const ERAS: [EraCase; 7] = [
    EraCase {
        name: "Shelley",
        tag: 2,
        era_id: 1,
        vector: "shelley.hex",
        protocol_major: 2,
        five_elements: false,
        needs_ttl: true,
        tagged_inputs: false,
        has_is_valid: false,
        decoder_version: 2,
    },
    EraCase {
        name: "Allegra",
        tag: 3,
        era_id: 2,
        vector: "mary.hex",
        protocol_major: 3,
        five_elements: false,
        needs_ttl: false,
        tagged_inputs: false,
        has_is_valid: false,
        decoder_version: 3,
    },
    EraCase {
        name: "Mary",
        tag: 4,
        era_id: 3,
        vector: "mary.hex",
        protocol_major: 4,
        five_elements: false,
        needs_ttl: false,
        tagged_inputs: false,
        has_is_valid: false,
        decoder_version: 4,
    },
    EraCase {
        name: "Alonzo",
        tag: 5,
        era_id: 4,
        vector: "alonzo.hex",
        protocol_major: 5,
        five_elements: true,
        needs_ttl: false,
        tagged_inputs: false,
        has_is_valid: true,
        decoder_version: 5,
    },
    EraCase {
        name: "Babbage",
        tag: 6,
        era_id: 5,
        vector: "babbage.hex",
        protocol_major: 7,
        five_elements: true,
        needs_ttl: false,
        tagged_inputs: false,
        has_is_valid: true,
        decoder_version: 7,
    },
    EraCase {
        name: "Conway",
        tag: 7,
        era_id: 6,
        vector: "conway.hex",
        protocol_major: 10,
        five_elements: true,
        needs_ttl: false,
        tagged_inputs: true,
        has_is_valid: true,
        decoder_version: 9,
    },
    EraCase {
        name: "Dijkstra",
        tag: 8,
        era_id: 7,
        vector: "conway.hex",
        protocol_major: 12,
        five_elements: true,
        needs_ttl: false,
        tagged_inputs: true,
        has_is_valid: false,
        decoder_version: 12,
    },
];

/// Run `check` for every era, collecting each era's failure so one run names ALL the eras that
/// disagree with Haskell rather than stopping at the first.
fn each_era<'a>(eras: impl Iterator<Item = &'a EraCase>, check: impl Fn(&EraCase)) {
    let mut failures = Vec::new();
    for era in eras {
        if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check(era))) {
            let msg = p
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_else(|| "panic".into());
            failures.push(format!("[{}] {msg}", era.name));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

fn header_of(vector: &str) -> Vec<u8> {
    let path = format!(
        "{}/../dugite-serialization/tests/test_vectors/{vector}",
        env!("CARGO_MANIFEST_DIR")
    );
    let full = hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap();
    let mut d = minicbor::Decoder::new(&full);
    d.array().unwrap();
    d.u64().unwrap();
    d.array().unwrap();
    let hs = d.position();
    d.skip().unwrap();
    full[hs..d.position()].to_vec()
}

fn uint(v: u64) -> Vec<u8> {
    let mut e = minicbor::Encoder::new(Vec::new());
    e.u64(v).unwrap();
    e.into_writer()
}

fn bstr(b: &[u8]) -> Vec<u8> {
    let mut e = minicbor::Encoder::new(Vec::new());
    e.bytes(b).unwrap();
    e.into_writer()
}

// ---------------------------------------------------------------------------------------------
// Wire builders
// ---------------------------------------------------------------------------------------------

/// A body map holding the required keys plus `extra` (key, encoded value) entries, key < 24.
fn body_bytes(era: &EraCase, extra: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut entries: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut inputs = Vec::new();
    if era.tagged_inputs {
        inputs.extend([0xd9, 0x01, 0x02]);
    }
    inputs.extend([0x81, 0x82]);
    inputs.extend(bstr(&INPUT_ID));
    inputs.push(0x00);
    entries.push((0, inputs));
    // output: [enterprise address (0x61 + 28 bytes), coin]
    let mut out = vec![0x81, 0x82];
    let mut addr = vec![0x61];
    addr.extend([0xbb; 28]);
    out.extend(bstr(&addr));
    out.extend(uint(INPUT_VALUE - FEE));
    entries.push((1, out));
    entries.push((2, uint(FEE)));
    if era.needs_ttl {
        entries.push((3, uint(20)));
    }
    // An `extra` entry with a required key replaces it (an output with a multi-asset value).
    entries.retain(|(k, _)| !extra.iter().any(|(ek, _)| ek == k));
    entries.extend(extra.iter().cloned());
    entries.sort_by_key(|(k, _)| *k);
    let mut body = vec![0xa0 + entries.len() as u8];
    for (k, v) in entries {
        body.extend(uint(u64::from(k)));
        body.extend(v);
    }
    body
}

/// One native script witness `[0, keyhash]` (`RequireSignature`), valid in every era.
fn script(fill: u8) -> Vec<u8> {
    let mut s = vec![0x82, 0x00];
    s.extend(bstr(&[fill; 28]));
    s
}

fn script_array(fill: u8) -> Vec<u8> {
    let mut a = vec![0x81];
    a.extend(script(fill));
    a
}

/// A witness set map from raw `(key, value)` entries in the given order.
fn witness_bytes(entries: &[(u8, Vec<u8>)], indefinite: bool) -> Vec<u8> {
    let mut w = if indefinite {
        vec![0xbf]
    } else {
        vec![0xa0 + entries.len() as u8]
    };
    for (k, v) in entries {
        w.extend(uint(u64::from(*k)));
        w.extend(v.iter().copied());
    }
    if indefinite {
        w.push(0xff);
    }
    w
}

/// A transaction as the mempool receives it.
fn tx_bytes(era: &EraCase, body: &[u8], wits: &[u8], aux: Option<&[u8]>) -> Vec<u8> {
    let mut t = vec![if era.has_is_valid { 0x84 } else { 0x83 }];
    t.extend_from_slice(body);
    t.extend_from_slice(wits);
    if era.has_is_valid {
        t.push(0xf5);
    }
    match aux {
        Some(a) => t.extend_from_slice(a),
        None => t.push(0xf6),
    }
    t
}

/// A one-tx block. `aux_map` is the raw auxiliary-data-set map, `a0` when `None`. A Dijkstra
/// block has no such map: the entry for the tx is taken out of it.
fn block_bytes(era: &EraCase, body: &[u8], wits: &[u8], aux_map: Option<&[u8]>) -> Vec<u8> {
    if era.tag == 8 {
        let aux = aux_map.map(|m| m.strip_prefix(&[0xa1, 0x00]).expect("one entry"));
        return dijkstra::block(&[dijkstra::tx(body, wits, aux)]);
    }
    let mut b = vec![0x82, era.tag, if era.five_elements { 0x85 } else { 0x84 }];
    b.extend(header_of(era.vector));
    b.push(0x81);
    b.extend_from_slice(body);
    b.push(0x81);
    b.extend_from_slice(wits);
    match aux_map {
        Some(m) => b.extend_from_slice(m),
        None => b.push(0xa0),
    }
    if era.five_elements {
        b.push(0x80);
    }
    b
}

/// `{ 0 => aux }` repeated for each entry of `auxes`, as the block's auxiliary-data set.
fn aux_set(auxes: &[&[u8]], indefinite: bool) -> Vec<u8> {
    let mut m = if indefinite {
        vec![0xbf]
    } else {
        vec![0xa0 + auxes.len() as u8]
    };
    for a in auxes {
        m.push(0x00);
        m.extend_from_slice(a);
    }
    if indefinite {
        m.push(0xff);
    }
    m
}

/// A bare metadata map `{ label => int }` for each `(label, value)` pair, in order.
fn metadata_map(pairs: &[(u64, u64)]) -> Vec<u8> {
    let mut m = vec![0xa0 + pairs.len() as u8];
    for (l, v) in pairs {
        m.extend(uint(*l));
        m.extend(uint(*v));
    }
    m
}

// ---------------------------------------------------------------------------------------------
// Assertion helpers
// ---------------------------------------------------------------------------------------------

fn empty_witness() -> Vec<u8> {
    vec![0xa0]
}

fn is_duplicate_refusal(err: &str) -> bool {
    let e = err.to_lowercase();
    e.contains("duplicate") || e.contains("final number of elements")
}

/// Every entry point refuses the bytes and names a repeat, so they can never reach
/// `apply_block` or the mempool.
fn assert_block_and_tx_refused(era: &EraCase, block: &[u8], tx: &[u8], what: &str) {
    for (mode, decoded) in [
        ("decode_block", decode_block(block).map(|_| ())),
        (
            "decode_block_minimal",
            decode_block_minimal(block).map(|_| ()),
        ),
        (
            "decode_transaction",
            decode_transaction(era.era_id, tx).map(|_| ()),
        ),
    ] {
        let err = decoded
            .err()
            .unwrap_or_else(|| panic!("{}: {mode}: {what} must be refused at decode", era.name))
            .to_string();
        assert!(
            is_duplicate_refusal(&err),
            "{}: {mode}: {what}: refused for another reason: {err}",
            era.name
        );
    }
}

/// The block (full and minimal) and the transaction all decode; `check` inspects each
/// transaction (`decode_block_minimal` skips the witness set only).
fn assert_block_and_tx_decode(
    era: &EraCase,
    block: &[u8],
    tx: &[u8],
    what: &str,
    check: impl Fn(&dugite_primitives::transaction::Transaction, &str),
) {
    for (mode, decoded) in [
        ("decode_block", decode_block(block)),
        ("decode_block_minimal", decode_block_minimal(block)),
    ] {
        let b = decoded.unwrap_or_else(|e| panic!("{}: {mode}: {what}: {e}", era.name));
        assert_eq!(b.transactions.len(), 1, "{}: {mode}: {what}", era.name);
        check(&b.transactions[0], &format!("{}: {mode}: {what}", era.name));
    }
    let t = decode_transaction(era.era_id, tx)
        .unwrap_or_else(|e| panic!("{}: decode_transaction: {what}: {e}", era.name));
    check(&t, &format!("{}: decode_transaction: {what}", era.name));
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

fn input() -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes(INPUT_ID),
        index: 0,
    }
}

/// Decode with `decode_block` and apply with `ValidateAll`, as the sync pipeline does.
fn assert_block_applies(era: &EraCase, block: &[u8], body_start: usize) {
    apply_block_to_ledger(era, block, body_start);
}

/// As [`assert_block_applies`], returning the ledger after the block.
fn apply_block_to_ledger(era: &EraCase, block: &[u8], body_start: usize) -> LedgerState {
    let mut b = decode_block(block).unwrap_or_else(|e| panic!("{}: decode_block: {e}", era.name));
    b.header.slot = dugite_primitives::time::SlotNo(1);
    let tx_hash = b.transactions[0].hash;
    b.transactions[0]
        .witness_set
        .vkey_witnesses
        .push(byron_fixture::witness(&tx_hash));
    b.header.body_size = (block.len() - body_start) as u64;
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = era.protocol_major;
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.epoch_length = 100;
    ledger.utxo.utxo_set.insert(input(), byron_out(INPUT_VALUE));
    ledger
        .apply_block(&b, BlockValidationMode::ValidateAll)
        .unwrap_or_else(|e| panic!("{}: apply_block: {e}", era.name));
    assert!(
        !ledger.utxo.utxo_set.contains(&input()),
        "{}: the tx was applied, so its input is spent",
        era.name
    );
    ledger
}

fn body_start(era: &EraCase) -> usize {
    if era.tag == 8 {
        return dijkstra::block(&[]).len() - 4;
    }
    3 + header_of(era.vector).len()
}

fn metadata_value(tx: &dugite_primitives::transaction::Transaction, label: u64) -> Option<i128> {
    match tx.auxiliary_data.as_ref()?.metadata.get(&label)? {
        TransactionMetadatum::Int(i) => Some(*i),
        other => panic!("unexpected metadatum {other:?}"),
    }
}

// ---------------------------------------------------------------------------------------------
// Witness set: refused in every era
// ---------------------------------------------------------------------------------------------

/// The same witness-set key twice is refused in every era (`SparseKeyed` has no version gate),
/// with the same and a different value, definite and indefinite.
#[test]
fn witness_set_repeating_a_key_is_refused_in_every_era() {
    each_era(ERAS.iter(), |era| {
        let body = body_bytes(era, &[]);
        // Control: one native-script entry decodes.
        let ok = witness_bytes(&[(1, script_array(0x01))], false);
        assert_block_and_tx_decode(
            era,
            &block_bytes(era, &body, &ok, None),
            &tx_bytes(era, &body, &ok, None),
            "witness set without a repeat",
            |_, _| {},
        );
        for (label, entries) in [
            (
                "same value",
                vec![(1, script_array(0x01)), (1, script_array(0x01))],
            ),
            (
                "different value",
                vec![(1, script_array(0x01)), (1, script_array(0x02))],
            ),
        ] {
            for indefinite in [false, true] {
                let wits = witness_bytes(&entries, indefinite);
                assert_block_and_tx_refused(
                    era,
                    &block_bytes(era, &body, &wits, None),
                    &tx_bytes(era, &body, &wits, None),
                    &format!("witness-set key 1 twice ({label}, indefinite={indefinite})"),
                );
            }
        }
    });
}

/// The repeat need not be adjacent and need not be the first key.
#[test]
fn witness_set_repeating_a_key_after_another_key_is_refused() {
    each_era(ERAS.iter(), |era| {
        let body = body_bytes(era, &[]);
        let mut vkey_witness = vec![0x81, 0x82];
        vkey_witness.extend(bstr(&[0x03; 32]));
        vkey_witness.extend(bstr(&[0x04; 64]));
        let wits = witness_bytes(
            &[
                (0, vkey_witness.clone()),
                (1, script_array(0x01)),
                (0, vkey_witness),
            ],
            false,
        );
        assert_block_and_tx_refused(
            era,
            &block_bytes(era, &body, &wits, None),
            &tx_bytes(era, &body, &wits, None),
            "witness-set key 0 twice around key 1",
        );
    });
}

// ---------------------------------------------------------------------------------------------
// Metadata label map and the block auxiliary-data set (decodeMap / decodeIntMap)
// ---------------------------------------------------------------------------------------------

/// A repeated metadata LABEL: refused from decoder version 9 (Conway, Dijkstra), last wins
/// below it (Shelley through Babbage). Bare map form, which every era accepts.
#[test]
fn metadata_label_repeat_is_refused_from_version_9_and_last_wins_below() {
    each_era(ERAS.iter(), |era| {
        let body = body_bytes(era, &[]);
        let wits = empty_witness();
        let aux = metadata_map(&[(5, 7), (5, 9)]);
        let block = block_bytes(era, &body, &wits, Some(&aux_set(&[&aux], false)));
        let tx = tx_bytes(era, &body, &wits, Some(&aux));
        if era.decoder_version >= 9 {
            assert_block_and_tx_refused(era, &block, &tx, "metadata label 5 twice");
        } else {
            assert_block_and_tx_decode(
                era,
                &block,
                &tx,
                "metadata label 5 twice keeps the last",
                |t, ctx| assert_eq!(metadata_value(t, 5), Some(9), "{ctx}"),
            );
        }
    });
}

/// The same label repeat inside the tag-259 form (Alonzo onwards) and the `[metadata, scripts]`
/// array form (Allegra onwards).
#[test]
fn metadata_label_repeat_in_the_tagged_and_array_forms() {
    each_era(ERAS.iter(), |era| {
        let body = body_bytes(era, &[]);
        let wits = empty_witness();
        let meta = metadata_map(&[(5, 7), (5, 9)]);
        let mut forms: Vec<(&str, Vec<u8>)> = Vec::new();
        if era.tag >= 3 {
            let mut arr = vec![0x82];
            arr.extend(&meta);
            arr.push(0x80);
            forms.push(("array form", arr));
        }
        if era.tag >= 5 {
            let mut tagged = vec![0xd9, 0x01, 0x03, 0xa1, 0x00];
            tagged.extend(&meta);
            forms.push(("tag-259 form", tagged));
        }
        for (form, aux) in forms {
            let block = block_bytes(era, &body, &wits, Some(&aux_set(&[&aux], false)));
            let tx = tx_bytes(era, &body, &wits, Some(&aux));
            if era.decoder_version >= 9 {
                assert_block_and_tx_refused(era, &block, &tx, &format!("{form}: label 5 twice"));
            } else {
                assert_block_and_tx_decode(era, &block, &tx, form, |t, ctx| {
                    assert_eq!(metadata_value(t, 5), Some(9), "{ctx}")
                });
            }
        }
    });
}

/// A repeated key INSIDE a metadatum map is a list of pairs: kept, never refused, in every era.
#[test]
fn a_repeated_key_inside_a_metadatum_is_accepted_and_kept() {
    each_era(ERAS.iter(), |era| {
        let body = body_bytes(era, &[]);
        let wits = empty_witness();
        // { 1 => { 2 => 3, 2 => 4 } }
        let aux = vec![0xa1, 0x01, 0xa2, 0x02, 0x03, 0x02, 0x04];
        let block = block_bytes(era, &body, &wits, Some(&aux_set(&[&aux], false)));
        let tx = tx_bytes(era, &body, &wits, Some(&aux));
        assert_block_and_tx_decode(
            era,
            &block,
            &tx,
            "repeated key inside a metadatum",
            |t, ctx| match t.auxiliary_data.as_ref().unwrap().metadata.get(&1) {
                Some(TransactionMetadatum::Map(pairs)) => {
                    assert_eq!(pairs.len(), 2, "{ctx}: both pairs are kept")
                }
                other => panic!("{ctx}: unexpected {other:?}"),
            },
        );
    });
}

/// The block auxiliary-data SET is an `IntMap` keyed by transaction index: the same index
/// twice is refused from version 9, and the last entry wins below it. (Dijkstra has no such
/// set.)
#[test]
fn aux_data_set_index_repeat_is_refused_from_version_9_and_last_wins_below() {
    each_era(ERAS.iter().filter(|e| e.tag <= 7), |era| {
        let body = body_bytes(era, &[]);
        let wits = empty_witness();
        let first = metadata_map(&[(5, 7)]);
        let second = metadata_map(&[(5, 9)]);
        for indefinite in [false, true] {
            let block = block_bytes(
                era,
                &body,
                &wits,
                Some(&aux_set(&[&first, &second], indefinite)),
            );
            let tx = tx_bytes(era, &body, &wits, Some(&second));
            if era.decoder_version >= 9 {
                for (mode, decoded) in [
                    ("decode_block", decode_block(&block).map(|_| ())),
                    (
                        "decode_block_minimal",
                        decode_block_minimal(&block).map(|_| ()),
                    ),
                ] {
                    let err = decoded
                        .err()
                        .unwrap_or_else(|| {
                            panic!("{}: {mode}: tx index 0 twice must be refused", era.name)
                        })
                        .to_string();
                    assert!(is_duplicate_refusal(&err), "{}: {mode}: {err}", era.name);
                }
            } else {
                for (mode, decoded) in [
                    ("decode_block", decode_block(&block)),
                    ("decode_block_minimal", decode_block_minimal(&block)),
                ] {
                    let b = decoded.unwrap_or_else(|e| panic!("{}: {mode}: {e}", era.name));
                    assert_eq!(
                        metadata_value(&b.transactions[0], 5),
                        Some(9),
                        "{}: {mode}: the last aux-data entry for index 0 wins",
                        era.name
                    );
                }
            }
            // The control (a single entry) decodes in every era; the mempool never sees the set.
            let single = block_bytes(era, &body, &wits, Some(&aux_set(&[&second], indefinite)));
            assert!(decode_block(&single).is_ok(), "{}: control", era.name);
            assert!(
                decode_transaction(era.era_id, &tx).is_ok(),
                "{}: control tx",
                era.name
            );
        }
    });
}

/// A block whose aux data repeats nothing applies, and so does a pre-Conway block that repeats
/// a metadata label (last wins), with the body's `auxiliary_data_hash` over the raw bytes: the
/// accepted rows are not just decoded but applied.
#[test]
fn accepted_metadata_rows_apply_with_the_hash_over_the_raw_bytes() {
    each_era(ERAS.iter().filter(|e| e.tag <= 7), |era| {
        let aux = if era.decoder_version >= 9 {
            metadata_map(&[(5, 9)])
        } else {
            metadata_map(&[(5, 7), (5, 9)])
        };
        let hash = blake2b_256(&aux);
        let body = body_bytes(era, &[(7, bstr(hash.as_bytes()))]);
        let block = block_bytes(era, &body, &empty_witness(), Some(&aux_set(&[&aux], false)));
        assert_block_applies(era, &block, body_start(era));
    });
}

// ---------------------------------------------------------------------------------------------
// Withdrawals (body key 5)
// ---------------------------------------------------------------------------------------------

fn reward_account(fill: u8) -> Vec<u8> {
    let mut a = vec![0xe1];
    a.extend([fill; 28]);
    a
}

fn withdrawals_map(pairs: &[(u8, u64)]) -> Vec<u8> {
    let mut m = vec![0xa0 + pairs.len() as u8];
    for (fill, coin) in pairs {
        m.extend(bstr(&reward_account(*fill)));
        m.extend(uint(*coin));
    }
    m
}

/// The same reward account twice in `withdrawals`: refused from version 9, last wins below.
#[test]
fn withdrawals_repeat_is_refused_from_version_9_and_last_wins_below() {
    each_era(ERAS.iter(), |era| {
        let wits = empty_witness();
        let repeated = withdrawals_map(&[(0xaa, 100), (0xaa, 250)]);
        let body = body_bytes(era, &[(5, repeated)]);
        let block = block_bytes(era, &body, &wits, None);
        let tx = tx_bytes(era, &body, &wits, None);
        if era.decoder_version >= 9 {
            assert_block_and_tx_refused(era, &block, &tx, "withdrawals account twice");
        } else {
            assert_block_and_tx_decode(
                era,
                &block,
                &tx,
                "withdrawals account twice keeps the last",
                |t, ctx| {
                    assert_eq!(t.body.withdrawals.len(), 1, "{ctx}");
                    assert_eq!(
                        t.body.withdrawals.get(&reward_account(0xaa)),
                        Some(&Lovelace(250)),
                        "{ctx}"
                    );
                },
            );
        }
        // Control: two distinct accounts decode everywhere.
        let distinct = body_bytes(era, &[(5, withdrawals_map(&[(0xaa, 100), (0xab, 250)]))]);
        assert_block_and_tx_decode(
            era,
            &block_bytes(era, &distinct, &wits, None),
            &tx_bytes(era, &distinct, &wits, None),
            "two distinct withdrawal accounts",
            |t, ctx| assert_eq!(t.body.withdrawals.len(), 2, "{ctx}"),
        );
    });
}

/// An indefinite-length withdrawals map follows the same rule.
#[test]
fn withdrawals_repeat_in_an_indefinite_map() {
    each_era(ERAS.iter(), |era| {
        let wits = empty_witness();
        let mut m = vec![0xbf];
        for coin in [100, 250] {
            m.extend(bstr(&reward_account(0xaa)));
            m.extend(uint(coin));
        }
        m.push(0xff);
        let body = body_bytes(era, &[(5, m)]);
        let block = block_bytes(era, &body, &wits, None);
        let tx = tx_bytes(era, &body, &wits, None);
        if era.decoder_version >= 9 {
            assert_block_and_tx_refused(era, &block, &tx, "indefinite withdrawals account twice");
        } else {
            assert_block_and_tx_decode(era, &block, &tx, "indefinite withdrawals", |t, ctx| {
                assert_eq!(
                    t.body.withdrawals.get(&reward_account(0xaa)),
                    Some(&Lovelace(250)),
                    "{ctx}"
                )
            });
        }
    });
}

// ---------------------------------------------------------------------------------------------
// Voting procedures (Conway body key 19): Conway and Dijkstra only, both at version >= 9
// ---------------------------------------------------------------------------------------------

fn voter(fill: u8) -> Vec<u8> {
    let mut v = vec![0x82, 0x00];
    v.extend(bstr(&[fill; 28]));
    v
}

fn gov_action_id(index: u64) -> Vec<u8> {
    let mut g = vec![0x82];
    g.extend(bstr(&[0x42; 32]));
    g.extend(uint(index));
    g
}

/// `[vote, null]`.
fn procedure(vote: u64) -> Vec<u8> {
    let mut p = vec![0x82];
    p.extend(uint(vote));
    p.push(0xf6);
    p
}

fn votes_for(voter_fill: u8, gov_indices: &[(u64, u64)]) -> Vec<u8> {
    let mut e = voter(voter_fill);
    e.push(0xa0 + gov_indices.len() as u8);
    for (ix, vote) in gov_indices {
        e.extend(gov_action_id(*ix));
        e.extend(procedure(*vote));
    }
    e
}

fn voting_map(per_voter: &[Vec<u8>]) -> Vec<u8> {
    let mut m = vec![0xa0 + per_voter.len() as u8];
    for v in per_voter {
        m.extend_from_slice(v);
    }
    m
}

/// Voting procedures repeating a voter or a governance action id are refused in Conway and
/// Dijkstra; the control with distinct keys decodes.
#[test]
fn voting_procedures_repeat_is_refused() {
    each_era(ERAS.iter().filter(|e| e.tag >= 7), |era| {
        let wits = empty_witness();
        // Control: two voters, each voting on two actions.
        let control = voting_map(&[
            votes_for(0x11, &[(0, 1), (1, 0)]),
            votes_for(0x12, &[(0, 1)]),
        ]);
        let body = body_bytes(era, &[(19, control)]);
        assert_block_and_tx_decode(
            era,
            &block_bytes(era, &body, &wits, None),
            &tx_bytes(era, &body, &wits, None),
            "voting procedures without a repeat",
            |t, ctx| assert_eq!(t.body.voting_procedures.len(), 2, "{ctx}"),
        );
        for (label, map) in [
            (
                "same voter twice",
                voting_map(&[votes_for(0x11, &[(0, 1)]), votes_for(0x11, &[(1, 0)])]),
            ),
            (
                "same governance action id twice for one voter",
                voting_map(&[votes_for(0x11, &[(0, 1), (0, 0)])]),
            ),
        ] {
            let body = body_bytes(era, &[(19, map)]);
            assert_block_and_tx_refused(
                era,
                &block_bytes(era, &body, &wits, None),
                &tx_bytes(era, &body, &wits, None),
                label,
            );
        }
    });
}

// ---------------------------------------------------------------------------------------------
// The remaining `decodeMap` users (#1410)
//
// cardano-ledger rev 95b369053fd3. Every map below is a plain `Map`/`decodeMap` or
// `decodeMapByKey`, so it follows the version-gated rule of `Decoder.hs` L770-868: a repeated
// key is refused from decoder version 9 and the LAST value wins below it.
//
// | map | Haskell decoder | where |
// |---|---|---|
// | mint, output value (policy map and asset map) | `decodeMultiAsset`: `decodeMap decCBOR (decodeMap ..)` below 9, `decodeMap decCBOR (decodeNonEmptyMap ..)` at 9, both levels non-empty at 12 (`Mary/Value.hs` L335-352) | body key 9, outputs |
// | treasury withdrawals | `decCBOR` of `Map RewardAccount Coin` (`Procedures.hs` L967-969) | proposals |
// | committee members to add | `decCBOR` of `Map ColdCredential EpochNo` (`Procedures.hs` L951) | proposals |
// | cost models | `decodeMapByKey` below 9, `decCBOR` of `Map Word8 [Int64]` from 9 (`CostModels.hs` L380-392) | pparams update |
// | MIR credentials | `StakeAddressesMIR <$> decCBOR` (`Shelley/TxCert.hs` L360-375) | pre-Conway certs |
// | proposed updates | `Map (KeyHash GenesisRole) (PParamsUpdate)` (`Shelley/PParams.hs` L312) | pre-Conway body key 6 |
// | per-voter votes | `decodeMapByKey` with `when (null subMap) (fail "VotingProcedures require votes ...")` (`Procedures.hs` L447-455) | Conway+ voting |
// ---------------------------------------------------------------------------------------------

fn ma_assets(pairs: &[(&[u8], u64)]) -> Vec<u8> {
    let mut m = vec![0xa0 + pairs.len() as u8];
    for (name, amount) in pairs {
        m.extend(bstr(name));
        m.extend(uint(*amount));
    }
    m
}

fn ma_policies(entries: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut m = vec![0xa0 + entries.len() as u8];
    for (fill, assets) in entries {
        m.extend(bstr(&[*fill; 28]));
        m.extend_from_slice(assets);
    }
    m
}

/// An output `[address, [coin, multiasset]]` as body key 1.
fn output_with_assets(multiasset: &[u8]) -> (u8, Vec<u8>) {
    let mut out = vec![0x81, 0x82];
    let mut addr = vec![0x61];
    addr.extend([0xbb; 28]);
    out.extend(bstr(&addr));
    out.push(0x82);
    out.extend(uint(INPUT_VALUE - FEE));
    out.extend_from_slice(multiasset);
    (1, out)
}

fn policy_of(fill: u8) -> dugite_primitives::hash::Hash28 {
    dugite_primitives::hash::Hash28::from_bytes([fill; 28])
}

fn asset(name: &[u8]) -> dugite_primitives::value::AssetName {
    dugite_primitives::value::AssetName::new(name.to_vec()).unwrap()
}

/// Mint and output values: policy repeated, asset repeated, from Mary (the first era with
/// multi-assets).
#[test]
fn multiasset_repeats_are_refused_from_version_9_and_last_wins_below() {
    each_era(ERAS.iter().filter(|e| e.tag >= 4), |era| {
        let wits = empty_witness();
        let repeated_policy = ma_policies(&[
            (0x10, ma_assets(&[(b"a", 5)])),
            (0x10, ma_assets(&[(b"b", 7)])),
        ]);
        let repeated_asset = ma_policies(&[(0x10, ma_assets(&[(b"a", 5), (b"a", 9)]))]);
        let distinct = ma_policies(&[
            (0x10, ma_assets(&[(b"a", 5)])),
            (0x11, ma_assets(&[(b"b", 7)])),
        ]);
        for (label, ma) in [
            ("policy twice", &repeated_policy),
            ("asset twice", &repeated_asset),
        ] {
            // The mint field (body key 9) and an output value share `decodeMultiAsset`.
            let bodies = [
                ("mint", body_bytes(era, &[(9, ma.clone())])),
                ("output", body_bytes(era, &[output_with_assets(ma)])),
            ];
            for (field, body) in bodies {
                let block = block_bytes(era, &body, &wits, None);
                let tx = tx_bytes(era, &body, &wits, None);
                let what = format!("{field}: {label}");
                if era.decoder_version >= 9 {
                    assert_block_and_tx_refused(era, &block, &tx, &what);
                } else {
                    assert_block_and_tx_decode(era, &block, &tx, &what, |t, ctx| {
                        let got = if field == "mint" {
                            t.body
                                .mint
                                .get(&policy_of(0x10))
                                .map(|m| m.iter().map(|(k, v)| (k.clone(), *v as u64)).collect())
                        } else {
                            t.body.outputs[0]
                                .value
                                .multi_asset
                                .get(&policy_of(0x10))
                                .cloned()
                                .map(|m| m.into_iter().collect::<Vec<_>>())
                        };
                        let got: Vec<_> = got.unwrap_or_else(|| panic!("{ctx}: policy kept"));
                        let want = if label == "policy twice" {
                            vec![(asset(b"b"), 7u64)]
                        } else {
                            vec![(asset(b"a"), 9u64)]
                        };
                        assert_eq!(got, want, "{ctx}: the last value wins");
                    });
                }
            }
        }
        // Control: distinct keys decode everywhere.
        for (field, body) in [
            ("mint", body_bytes(era, &[(9, distinct.clone())])),
            ("output", body_bytes(era, &[output_with_assets(&distinct)])),
        ] {
            assert_block_and_tx_decode(
                era,
                &block_bytes(era, &body, &wits, None),
                &tx_bytes(era, &body, &wits, None),
                &format!("{field}: distinct policies"),
                |t, ctx| {
                    let n = if field == "mint" {
                        t.body.mint.len()
                    } else {
                        t.body.outputs[0].value.multi_asset.len()
                    };
                    assert_eq!(n, 2, "{ctx}");
                },
            );
        }
    });
}

/// `decodeMultiAsset` (`Mary/Value.hs` L330-354): from decoder version 12 (`decodeDijkstra`) the
/// OUTER map is non-empty too; at 9 through 11 (`decodeConway`) an empty outer map decodes. This
/// is a property of the multi-asset decoder, shown on an output value `[coin, {}]`, where
/// Haskell accepts the empty map at 9-11. The mint FIELD is stricter than the decoder: Conway's
/// body guards key 9 with `fieldGuarded (emptyFailure "Mint" "non-empty") (== mempty)`
/// (`Conway/TxBody.hs` L216-221), so an empty mint is refused from 9; that predates this change
/// and is tracked separately, so nothing is asserted about a Conway empty mint here.
#[test]
fn an_empty_outer_multiasset_map_is_refused_from_version_12_only() {
    each_era(ERAS.iter().filter(|e| e.tag >= 7), |era| {
        let wits = empty_witness();
        let body = body_bytes(era, &[output_with_assets(&[0xa0])]);
        let block = block_bytes(era, &body, &wits, None);
        let tx = tx_bytes(era, &body, &wits, None);
        if era.decoder_version >= 12 {
            for (mode, r) in [
                ("decode_block", decode_block(&block).map(|_| ())),
                (
                    "decode_transaction",
                    decode_transaction(era.era_id, &tx).map(|_| ()),
                ),
            ] {
                let e = r.expect_err(&format!("{}: {mode}: empty value map refused", era.name));
                assert!(
                    e.to_string().contains("Empty Assets"),
                    "{}: {mode}: {e}",
                    era.name
                );
            }
        } else {
            assert_block_and_tx_decode(era, &block, &tx, "output value [coin, {}]", |t, ctx| {
                assert_eq!(t.body.outputs.len(), 1, "{ctx}");
                assert!(t.body.outputs[0].value.multi_asset.is_empty(), "{ctx}");
            });
        }
    });
}

/// The same outer-map rule on the mint field at version 12: refused (the multi-asset decoder
/// and, independently, the Dijkstra body field guard), by every entry point, for that reason.
#[test]
fn an_empty_mint_map_is_refused_in_dijkstra() {
    each_era(ERAS.iter().filter(|e| e.decoder_version >= 12), |era| {
        let wits = empty_witness();
        let body = body_bytes(era, &[(9, vec![0xa0])]);
        let block = block_bytes(era, &body, &wits, None);
        let tx = tx_bytes(era, &body, &wits, None);
        for (mode, r) in [
            ("decode_block", decode_block(&block).map(|_| ())),
            (
                "decode_block_minimal",
                decode_block_minimal(&block).map(|_| ()),
            ),
            (
                "decode_transaction",
                decode_transaction(era.era_id, &tx).map(|_| ()),
            ),
        ] {
            let e = r
                .expect_err(&format!("{}: {mode}: empty mint refused", era.name))
                .to_string();
            assert!(
                e.contains("mint: Empty Assets are not allowed"),
                "{}: {mode}: refused for another reason: {e}",
                era.name
            );
        }
    });
}

/// A repeated policy whose LAST entry prunes to nothing: `{P: {a: 5}, P: {a: 0}}` and
/// `{P: {a: 5}, P: {}}`. Below version 9 `decodeMultiAsset` is `pruneZeroMultiAsset .
/// MultiAsset <$> decodeMap ..` (cardano-ledger 95b369053fd3 `Mary/Value.hs` L345-346): the
/// map is built first, last entry wins, THEN zeros and empty policies are pruned, so P is
/// gone. Pruning each entry before the last-wins insert kept `{P: {a: 5}}`. Mint and output
/// value, Mary through Babbage, every decode entry point.
#[test]
fn a_repeated_policy_whose_last_entry_prunes_away_is_dropped_below_version_9() {
    each_era(
        ERAS.iter().filter(|e| e.tag >= 4 && e.decoder_version < 9),
        |era| {
            let wits = empty_witness();
            for (label, ma) in [
                (
                    "{P:{a:5}, P:{a:0}}",
                    ma_policies(&[
                        (0x10, ma_assets(&[(b"a", 5)])),
                        (0x10, ma_assets(&[(b"a", 0)])),
                    ]),
                ),
                (
                    "{P:{a:5}, P:{}}",
                    ma_policies(&[(0x10, ma_assets(&[(b"a", 5)])), (0x10, ma_assets(&[]))]),
                ),
            ] {
                for (field, body) in [
                    ("mint", body_bytes(era, &[(9, ma.clone())])),
                    ("output", body_bytes(era, &[output_with_assets(&ma)])),
                ] {
                    assert_block_and_tx_decode(
                        era,
                        &block_bytes(era, &body, &wits, None),
                        &tx_bytes(era, &body, &wits, None),
                        &format!("{field}: {label}"),
                        |t, ctx| {
                            if field == "mint" {
                                assert!(t.body.mint.is_empty(), "{ctx}: mint {:?}", t.body.mint);
                            } else {
                                assert!(
                                    t.body.outputs[0].value.multi_asset.is_empty(),
                                    "{ctx}: output value {:?}",
                                    t.body.outputs[0].value.multi_asset
                                );
                            }
                        },
                    );
                }
            }
        },
    );
}

/// The same, through block APPLY: a block whose mint AND output both carry `{P:{a:5}, P:{a:0}}`
/// applies with no minting script (nothing is minted) and leaves an ada-only output in the UTxO
/// set. With the per-entry prune the mint kept `P:a:5`, which needs P's script: refused.
#[test]
fn a_repeated_policy_whose_last_entry_prunes_away_applies_as_ada_only() {
    each_era(
        ERAS.iter().filter(|e| e.tag >= 4 && e.decoder_version < 9),
        |era| {
            let ma = ma_policies(&[
                (0x10, ma_assets(&[(b"a", 5)])),
                (0x10, ma_assets(&[(b"a", 0)])),
            ]);
            let body = body_bytes(era, &[(9, ma.clone()), output_with_assets(&ma)]);
            let block = block_bytes(era, &body, &empty_witness(), None);
            let ledger = apply_block_to_ledger(era, &block, body_start(era));
            let outs: Vec<Value> = ledger
                .utxo
                .utxo_set
                .iter()
                .into_iter()
                .map(|(_, o)| o.value)
                .collect();
            assert_eq!(outs.len(), 1, "{}: one output, the new one", era.name);
            assert!(
                outs[0].multi_asset.is_empty(),
                "{}: the stored output is ada-only: {:?}",
                era.name,
                outs[0].multi_asset
            );
            assert_eq!(outs[0].coin, Lovelace(INPUT_VALUE - FEE), "{}", era.name);
        },
    );
}

fn proposal(gov_action: &[u8]) -> Vec<u8> {
    // [deposit, reward_account, gov_action, anchor]
    let mut p = vec![0x84];
    p.extend(uint(1_000_000));
    p.extend(bstr(&reward_account(0xcc)));
    p.extend_from_slice(gov_action);
    p.push(0x82);
    p.extend([0x61, b'u']);
    p.extend(bstr(&[0x55; 32]));
    p
}

fn proposals(p: Vec<u8>) -> (u8, Vec<u8>) {
    let mut v = vec![0x81];
    v.extend(p);
    (20, v)
}

fn cred(fill: u8) -> Vec<u8> {
    let mut c = vec![0x82, 0x00];
    c.extend(bstr(&[fill; 28]));
    c
}

/// `[2, { account => coin }, null]`
fn treasury_action(pairs: &[(u8, u64)]) -> Vec<u8> {
    let mut a = vec![0x83, 0x02];
    a.extend(withdrawals_map(pairs));
    a.push(0xf6);
    a
}

/// `[4, null, #6.258([]), { cred => epoch }, 30([1, 2])]`
fn committee_action(adds: &[(u8, u64)]) -> Vec<u8> {
    let mut a = vec![0x85, 0x04, 0xf6, 0xd9, 0x01, 0x02, 0x80];
    a.push(0xa0 + adds.len() as u8);
    for (fill, epoch) in adds {
        a.extend(cred(*fill));
        a.extend(uint(*epoch));
    }
    a.extend([0xd8, 0x1e, 0x82, 0x01, 0x02]);
    a
}

/// `[0, null, { 18: { language => [..] } }, null]`
fn param_change_with_cost_models(models: &[(u64, &[u64])]) -> Vec<u8> {
    let mut a = vec![0x84, 0x00, 0xf6, 0xa1, 0x12];
    a.push(0xa0 + models.len() as u8);
    for (lang, costs) in models {
        a.extend(uint(*lang));
        a.push(0x80 + costs.len() as u8);
        for c in *costs {
            a.extend(uint(*c));
        }
    }
    a.push(0xf6);
    a
}

/// Treasury withdrawals, committee members to add and cost models in a governance action: a
/// repeated key is refused (Conway and Dijkstra decode at version >= 9); each control decodes.
#[test]
fn governance_action_maps_refuse_a_repeated_key() {
    each_era(ERAS.iter().filter(|e| e.tag >= 7), |era| {
        let wits = empty_witness();
        let cases: [(&str, Vec<u8>, Vec<u8>); 3] = [
            (
                "treasury withdrawals",
                treasury_action(&[(0xaa, 100), (0xaa, 250)]),
                treasury_action(&[(0xaa, 100), (0xab, 250)]),
            ),
            (
                "committee members to add",
                committee_action(&[(0x31, 10), (0x31, 11)]),
                committee_action(&[(0x31, 10), (0x32, 11)]),
            ),
            (
                "cost models",
                param_change_with_cost_models(&[(0, &[1, 2]), (0, &[3])]),
                param_change_with_cost_models(&[(0, &[1, 2]), (1, &[3])]),
            ),
        ];
        for (label, repeated, control) in cases {
            let body = body_bytes(era, &[proposals(proposal(&control))]);
            assert_block_and_tx_decode(
                era,
                &block_bytes(era, &body, &wits, None),
                &tx_bytes(era, &body, &wits, None),
                &format!("{label}: distinct keys"),
                |t, ctx| assert_eq!(t.body.proposal_procedures.len(), 1, "{ctx}"),
            );
            let body = body_bytes(era, &[proposals(proposal(&repeated))]);
            assert_block_and_tx_refused(
                era,
                &block_bytes(era, &body, &wits, None),
                &tx_bytes(era, &body, &wits, None),
                label,
            );
        }
    });
}

/// A voter with no votes is refused at decode, in every era that has voting procedures, and
/// the same voters with votes decode.
#[test]
fn a_voter_with_no_votes_is_refused() {
    each_era(ERAS.iter().filter(|e| e.tag >= 7), |era| {
        let wits = empty_witness();
        let mut empty = voter(0x11);
        empty.push(0xa0);
        for (label, map) in [
            ("only voter has no votes", voting_map(&[empty.clone()])),
            (
                "second voter has no votes",
                voting_map(&[votes_for(0x12, &[(0, 1)]), empty.clone()]),
            ),
        ] {
            let body = body_bytes(era, &[(19, map)]);
            let block = block_bytes(era, &body, &wits, None);
            let tx = tx_bytes(era, &body, &wits, None);
            for (mode, r) in [
                ("decode_block", decode_block(&block).map(|_| ())),
                (
                    "decode_block_minimal",
                    decode_block_minimal(&block).map(|_| ()),
                ),
                (
                    "decode_transaction",
                    decode_transaction(era.era_id, &tx).map(|_| ()),
                ),
            ] {
                let e = r.expect_err(&format!("{}: {mode}: {label}", era.name));
                assert!(
                    e.to_string().contains("VotingProcedures require votes"),
                    "{}: {mode}: {label}: {e}",
                    era.name
                );
            }
        }
        let body = body_bytes(era, &[(19, voting_map(&[votes_for(0x11, &[(0, 1)])]))]);
        assert_block_and_tx_decode(
            era,
            &block_bytes(era, &body, &wits, None),
            &tx_bytes(era, &body, &wits, None),
            "a voter with a vote",
            |t, ctx| assert_eq!(t.body.voting_procedures.len(), 1, "{ctx}"),
        );
    });
}

/// MIR credentials (pre-Conway only): the repeated credential keeps its last amount, ONCE.
#[test]
fn mir_credentials_repeat_keeps_the_last_amount_once() {
    each_era(ERAS.iter().filter(|e| e.decoder_version < 9), |era| {
        let wits = empty_witness();
        // certificates: [[6, [0, { cred => delta, cred => delta }]]]
        let mut cert = vec![0x81, 0x82, 0x06, 0x82, 0x00, 0xa2];
        for delta in [100u64, 250] {
            cert.extend(cred(0x61));
            cert.extend(uint(delta));
        }
        let body = body_bytes(era, &[(4, cert)]);
        assert_block_and_tx_decode(
            era,
            &block_bytes(era, &body, &wits, None),
            &tx_bytes(era, &body, &wits, None),
            "MIR credential twice",
            |t, ctx| match &t.body.certificates[0] {
                dugite_primitives::transaction::Certificate::MoveInstantaneousRewards {
                    target: dugite_primitives::transaction::MIRTarget::StakeCredentials(c),
                    ..
                } => {
                    assert_eq!(c.len(), 1, "{ctx}: one entry");
                    assert_eq!(c[0].1, 250, "{ctx}: the last amount survives");
                }
                other => panic!("{ctx}: {other:?}"),
            },
        );
    });
}

/// Pre-Conway proposed updates: a repeated genesis key keeps the last update, once. (A repeated
/// cost-model language inside one is `proposed_update_cost_model_language_repeat_keeps_the_last`.)
#[test]
fn proposed_updates_repeat_keeps_the_last_update_once() {
    each_era(ERAS.iter().filter(|e| e.decoder_version < 9), |era| {
        let wits = empty_witness();
        // update = [ { genesis_key => { 0: min_fee_a } , genesis_key => { 0: min_fee_a } }, epoch ]
        let mut update = vec![0x82, 0xa2];
        for fee in [44u64, 55] {
            update.extend(bstr(&[0x77; 28]));
            update.push(0xa1);
            update.push(0x00);
            update.extend(uint(fee));
        }
        update.extend(uint(9));
        let body = body_bytes(era, &[(6, update)]);
        assert_block_and_tx_decode(
            era,
            &block_bytes(era, &body, &wits, None),
            &tx_bytes(era, &body, &wits, None),
            "proposed update genesis key twice",
            |t, ctx| {
                let u = t
                    .body
                    .update
                    .as_ref()
                    .unwrap_or_else(|| panic!("{ctx}: update"));
                assert_eq!(u.proposed_updates.len(), 1, "{ctx}: one entry, the last");
                assert_eq!(u.proposed_updates[0].1.min_fee_a, Some(55), "{ctx}");
            },
        );
    });
}

/// A CBOR array of `n` small uints, the last one `last`.
fn cost_array(n: usize, last: u64) -> Vec<u8> {
    let mut a = vec![0x98, n as u8];
    a.extend(std::iter::repeat_n(0x01, n - 1));
    a.extend(uint(last));
    a
}

/// `update = [ { genesis_key => { 18: { (language, model).. } } }, epoch ]`, body key 6.
fn update_with_cost_models(models: &[(u8, Vec<u8>)]) -> (u8, Vec<u8>) {
    let mut update = vec![0x82, 0xa1];
    update.extend(bstr(&[0x77; 28]));
    update.extend([0xa1, 0x12, 0xa0 + models.len() as u8]);
    for (lang, model) in models {
        update.push(*lang);
        update.extend_from_slice(model);
    }
    update.extend(uint(9));
    (6, update)
}

/// A cost-model language repeated inside a proposed update (Alonzo and Babbage, the pre-Conway
/// eras with Plutus parameters, key 18) keeps the LAST model: `decodeCostModelsFailing` is
/// `decodeMapByKey`, last-wins below version 9 (`CostModels.hs` L380-392). Both models have the
/// length `decodeCostModelLegacy` requires below version 9 (`costModelInitParamCount`, L299-307:
/// PlutusV1 166, PlutusV2 175) and differ only in their last value.
#[test]
fn proposed_update_cost_model_language_repeat_keeps_the_last() {
    each_era(
        ERAS.iter()
            .filter(|e| e.decoder_version >= 5 && e.decoder_version < 9),
        |era| {
            let wits = empty_witness();
            for (lang, n) in [(0u8, 166usize), (1, 175)] {
                let body = body_bytes(
                    era,
                    &[update_with_cost_models(&[
                        (lang, cost_array(n, 2)),
                        (lang, cost_array(n, 3)),
                    ])],
                );
                assert_block_and_tx_decode(
                    era,
                    &block_bytes(era, &body, &wits, None),
                    &tx_bytes(era, &body, &wits, None),
                    &format!("cost-model language {lang} twice"),
                    |t, ctx| {
                        let u = t
                            .body
                            .update
                            .as_ref()
                            .unwrap_or_else(|| panic!("{ctx}: update"));
                        let cm = u.proposed_updates[0]
                            .1
                            .cost_models
                            .as_ref()
                            .unwrap_or_else(|| panic!("{ctx}: cost models"));
                        let model = if lang == 0 {
                            cm.plutus_v1.as_ref()
                        } else {
                            cm.plutus_v2.as_ref()
                        };
                        let model = model.unwrap_or_else(|| panic!("{ctx}: model"));
                        assert_eq!(model.len(), n, "{ctx}");
                        assert_eq!(model.last(), Some(&3), "{ctx}: the last model wins");
                    },
                );
            }
        },
    );
}

/// Below version 9 `decodeMapByKey` runs `decodeCostModelLegacy` on EVERY entry as it reads it
/// (`CostModels.hs` L391-408), so a wrong-length model is refused even when a later entry for the
/// same language would replace it, and so is a model for a language above PlutusV2 or an unknown
/// language (`decodeEnumBounded`, `Language.hs` L332-333).
#[test]
fn proposed_update_cost_model_of_the_wrong_length_is_refused_below_version_9() {
    each_era(
        ERAS.iter()
            .filter(|e| e.decoder_version >= 5 && e.decoder_version < 9),
        |era| {
            let wits = empty_witness();
            for (what, models, reason) in [
                (
                    "dropped V1 entry of the wrong length",
                    vec![(0u8, cost_array(2, 1)), (0, cost_array(166, 3))],
                    "Expected array with 166 entries, but encoded array has 2 entries",
                ),
                (
                    "kept V1 entry of the wrong length",
                    vec![(0u8, cost_array(166, 1)), (0, cost_array(165, 3))],
                    "Expected array with 166 entries, but encoded array has 165 entries",
                ),
                (
                    "V2 of the V1 length",
                    vec![(1u8, cost_array(166, 1))],
                    "Expected array with 175 entries, but encoded array has 166 entries",
                ),
                (
                    "PlutusV3",
                    vec![(2u8, cost_array(175, 1))],
                    "Legacy CostModel decoding is not supported",
                ),
                (
                    "unknown language",
                    vec![(4u8, cost_array(175, 1))],
                    "is not a known language",
                ),
            ] {
                let body = body_bytes(era, &[update_with_cost_models(&models)]);
                let block = block_bytes(era, &body, &wits, None);
                let tx = tx_bytes(era, &body, &wits, None);
                for (mode, r) in [
                    ("decode_block", decode_block(&block).map(|_| ())),
                    (
                        "decode_block_minimal",
                        decode_block_minimal(&block).map(|_| ()),
                    ),
                    (
                        "decode_transaction",
                        decode_transaction(era.era_id, &tx).map(|_| ()),
                    ),
                ] {
                    let e = r
                        .err()
                        .unwrap_or_else(|| panic!("{}: {mode}: {what} must be refused", era.name))
                        .to_string();
                    assert!(
                        e.contains(reason),
                        "{}: {mode}: {what}: refused for another reason: {e}",
                        era.name
                    );
                }
            }
        },
    );
}

// ---------------------------------------------------------------------------------------------
// Legacy cost-model lengths on real preview transactions
// ---------------------------------------------------------------------------------------------

/// Real preview Babbage transactions whose update proposals carry PlutusV1 (166 values) and
/// PlutusV2 (175 values) cost models. See `fixtures/legacy_cost_model_lengths/README.md`.
const LEGACY_COST_MODEL_TXS: [(&str, usize); 2] = [("tx_edb991bb.hex", 3), ("tx_4f5be2c3.hex", 7)];

fn legacy_cost_model_fixture(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/fixtures/legacy_cost_model_lengths/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap()
}

/// The body, witness set and auxiliary data (`None` for null) of a 4-element transaction.
fn tx_parts(tx: &[u8]) -> (Vec<u8>, Vec<u8>, Option<Vec<u8>>) {
    let mut d = minicbor::Decoder::new(tx);
    assert_eq!(d.array().unwrap(), Some(4));
    let slice = |d: &mut minicbor::Decoder<'_>| {
        let s = d.position();
        d.skip().unwrap();
        tx[s..d.position()].to_vec()
    };
    let body = slice(&mut d);
    let wits = slice(&mut d);
    assert!(d.bool().unwrap(), "isValid");
    let aux = if d.datatype().unwrap() == minicbor::data::Type::Null {
        None
    } else {
        Some(slice(&mut d))
    };
    (body, wits, aux)
}

/// Byte offset and length of the `lang` cost-model array in the FIRST proposal of body key 6.
fn first_proposal_cost_model(tx: &[u8], lang: u64) -> (usize, u64) {
    let mut d = minicbor::Decoder::new(tx);
    d.array().unwrap();
    for _ in 0..d.map().unwrap().unwrap() {
        if d.u64().unwrap() != 6 {
            d.skip().unwrap();
            continue;
        }
        assert_eq!(d.array().unwrap(), Some(2), "update = [proposals, epoch]");
        d.map().unwrap();
        d.skip().unwrap(); // genesis key hash
        for _ in 0..d.map().unwrap().unwrap() {
            if d.u64().unwrap() != 18 {
                d.skip().unwrap();
                continue;
            }
            for _ in 0..d.map().unwrap().unwrap() {
                let l = d.u64().unwrap();
                let at = d.position();
                let len = d.array().unwrap().unwrap();
                if l == lang {
                    return (at, len);
                }
                for _ in 0..len {
                    d.skip().unwrap();
                }
            }
        }
        panic!("no cost model for language {lang} in the first proposal");
    }
    panic!("no update (body key 6)");
}

/// `tx` with the last value of the first proposal's `lang` cost model removed. The array header
/// is rewritten; nothing else changes (the body hash does, which decoding does not check).
fn drop_last_cost_value(tx: &[u8], lang: u64) -> Vec<u8> {
    let (at, len) = first_proposal_cost_model(tx, lang);
    assert_eq!(tx[at], 0x98, "a one-byte-length array header");
    let mut d = minicbor::Decoder::new(tx);
    d.set_position(at);
    d.array().unwrap();
    for _ in 0..len - 1 {
        d.skip().unwrap();
    }
    let last = d.position();
    d.skip().unwrap();
    let mut out = tx[..at].to_vec();
    out.extend([0x98, (len - 1) as u8]);
    out.extend_from_slice(&tx[at + 2..last]);
    out.extend_from_slice(&tx[d.position()..]);
    out
}

/// Below decoder version 9 `decodeCostModelsFailing` runs `decodeCostModelLegacy` on every entry,
/// which requires exactly `costModelInitParamCount` values: PlutusV1 166, PlutusV2 175
/// (cardano-ledger 95b369053fd3 `CostModels.hs` L299-307, L378, L391-408). Two real preview
/// Babbage update proposals (decoder version 7) carry exactly those lengths and must decode,
/// as cardano-node accepted them; the same transactions with one value dropped from one model
/// (165 / 174) must be refused, through block decode and the mempool's `decode_transaction`.
#[test]
fn legacy_cost_models_of_real_preview_txs_decode_and_one_value_short_is_refused() {
    let era = ERAS.iter().find(|e| e.name == "Babbage").unwrap();
    for (name, proposals) in LEGACY_COST_MODEL_TXS {
        let tx = legacy_cost_model_fixture(name);
        let block_of = |tx: &[u8]| {
            let (body, wits, aux) = tx_parts(tx);
            let aux_map = aux.map(|a| aux_set(&[&a], false));
            block_bytes(era, &body, &wits, aux_map.as_deref())
        };
        assert_block_and_tx_decode(era, &block_of(&tx), &tx, name, |t, ctx| {
            let u = t
                .body
                .update
                .as_ref()
                .unwrap_or_else(|| panic!("{ctx}: update"));
            assert_eq!(u.proposed_updates.len(), proposals, "{ctx}");
            for (_, p) in &u.proposed_updates {
                let cm = p
                    .cost_models
                    .as_ref()
                    .unwrap_or_else(|| panic!("{ctx}: cost models"));
                assert_eq!(cm.plutus_v1.as_ref().map(Vec::len), Some(166), "{ctx}");
                assert_eq!(cm.plutus_v2.as_ref().map(Vec::len), Some(175), "{ctx}");
            }
        });
        for (lang, expected) in [(0u64, 166usize), (1, 175)] {
            assert_eq!(first_proposal_cost_model(&tx, lang).1, expected as u64);
            let short = drop_last_cost_value(&tx, lang);
            assert_eq!(
                first_proposal_cost_model(&short, lang).1,
                expected as u64 - 1
            );
            let reason = format!(
                "Expected array with {expected} entries, but encoded array has {} entries",
                expected - 1
            );
            let block = block_of(&short);
            for (mode, r) in [
                ("decode_block", decode_block(&block).map(|_| ())),
                (
                    "decode_block_minimal",
                    decode_block_minimal(&block).map(|_| ()),
                ),
                (
                    "decode_transaction",
                    decode_transaction(era.era_id, &short).map(|_| ()),
                ),
            ] {
                let e = r
                    .err()
                    .unwrap_or_else(|| {
                        panic!("{name}: {mode}: language {lang} one value short must be refused")
                    })
                    .to_string();
                assert!(
                    e.contains(&reason),
                    "{name}: {mode}: language {lang}: refused for another reason: {e}"
                );
            }
        }
    }
}
