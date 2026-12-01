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
    /// Real block vector whose header is reused (the decoder family picks the era).
    vector: &'static str,
    /// Protocol major version of the ledger the block is applied to.
    protocol_major: u64,
    /// Alonzo and later blocks carry a fifth element, the invalid-tx index list.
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

/// A one-tx block. `aux_map` is the raw auxiliary-data-set map, `a0` when `None`.
fn block_bytes(era: &EraCase, body: &[u8], wits: &[u8], aux_map: Option<&[u8]>) -> Vec<u8> {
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
}

fn body_start(era: &EraCase) -> usize {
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
/// twice is refused from version 9, and the last entry wins below it.
#[test]
fn aux_data_set_index_repeat_is_refused_from_version_9_and_last_wins_below() {
    each_era(ERAS.iter(), |era| {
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
