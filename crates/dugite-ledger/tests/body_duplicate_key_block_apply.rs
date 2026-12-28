//! A tx-body map that repeats a key is REFUSED at decode in every era (#1364).
//!
//! cardano-ledger rev 95b369053fd3, Shelley through Conway: each era decodes its body through
//! `SparseKeyed`, whose `decodeSparse` (cardano-ledger-binary `Decoding/Coders.hs` L552-559)
//! threads a `seen` set through `applyField` (L565-572): a key already seen fails with
//! `duplicateKey name tag` (L634-640), `DecoderErrorCustom "Duplicate key:" "<k> while decoding
//! type <name>"`, BEFORE the field is looked up or its value decoded, with no decoder-version
//! gate. Dijkstra decodes with `decodeSparseKeyed` (`Decoding/Decoder.hs` L1267-1276), whose
//! `step` fails `"Duplicate field key <k>"` the same way.
//!
//! Before the fix dugite's body loops overwrote on a repeat (last value wins) and applied the
//! block. Each case builds wire bytes, runs them through `decode_block` / `decode_block_minimal`,
//! and applies the decoded block with `apply_block(ValidateAll)` as the sync pipeline does. The
//! control rows apply the same body without the repeat, so a refusal can only be the repeated key.

#[path = "../../dugite-serialization/tests/support/dijkstra.rs"]
mod dijkstra;

use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_primitives::hash::Hash32;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{OutputDatum, TransactionInput, TransactionOutput};
use dugite_primitives::value::Value;
use dugite_serialization::{decode_block, decode_block_minimal};

#[path = "common/byron_fixture.rs"]
mod byron_fixture;

const INPUT_ID: [u8; 32] = [0x77; 32];
const INPUT_VALUE: u64 = 10_000_000;
const FEE: u64 = 2_000_000;

struct EraCase {
    name: &'static str,
    /// HFC era tag of the block envelope.
    tag: u8,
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
}

const ERAS: [EraCase; 6] = [
    EraCase {
        name: "Shelley",
        tag: 2,
        vector: "shelley.hex",
        protocol_major: 2,
        five_elements: false,
        needs_ttl: true,
        tagged_inputs: false,
    },
    EraCase {
        name: "Allegra",
        tag: 3,
        vector: "mary.hex",
        protocol_major: 3,
        five_elements: false,
        needs_ttl: false,
        tagged_inputs: false,
    },
    EraCase {
        name: "Mary",
        tag: 4,
        vector: "mary.hex",
        protocol_major: 4,
        five_elements: false,
        needs_ttl: false,
        tagged_inputs: false,
    },
    EraCase {
        name: "Alonzo",
        tag: 5,
        vector: "alonzo.hex",
        protocol_major: 5,
        five_elements: true,
        needs_ttl: false,
        tagged_inputs: false,
    },
    EraCase {
        name: "Babbage",
        tag: 6,
        vector: "babbage.hex",
        protocol_major: 7,
        five_elements: true,
        needs_ttl: false,
        tagged_inputs: false,
    },
    EraCase {
        name: "Conway",
        tag: 7,
        vector: "conway.hex",
        protocol_major: 10,
        five_elements: true,
        needs_ttl: false,
        tagged_inputs: true,
    },
];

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

fn bstr32(b: &[u8; 32]) -> Vec<u8> {
    let mut v = vec![0x58, 0x20];
    v.extend_from_slice(b);
    v
}

/// How the body map is built.
#[derive(Clone, Copy)]
struct Shape {
    /// Key whose entry is written a second time, after all the others.
    dup_key: Option<u8>,
    /// Fee of the repeated key-2 entry when `dup_key == Some(2)`; any other repeated entry is a
    /// byte copy of the first.
    dup_fee: u64,
    /// Encode the map with an indefinite length (`0xbf` ... `0xff`).
    indefinite: bool,
}

impl Shape {
    fn plain() -> Self {
        Shape {
            dup_key: None,
            dup_fee: FEE,
            indefinite: false,
        }
    }
}

fn body_bytes(era: &EraCase, shape: Shape) -> Vec<u8> {
    // (key, encoded key + value) for each entry.
    let mut entries: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut inputs = vec![0x00];
    if era.tagged_inputs {
        inputs.extend([0xd9, 0x01, 0x02]);
    }
    inputs.extend([0x81, 0x82]);
    inputs.extend(bstr32(&INPUT_ID));
    inputs.push(0x00);
    entries.push((0, inputs));
    // output: [address bytes (enterprise 0x61 + 28), coin]
    let mut outputs = vec![0x01, 0x81, 0x82, 0x58, 0x1d, 0x61];
    outputs.extend([0xbb; 28]);
    outputs.extend(uint(INPUT_VALUE - FEE));
    entries.push((1, outputs));
    let mut fee = vec![0x02];
    fee.extend(uint(FEE));
    entries.push((2, fee));
    if era.needs_ttl {
        entries.push((3, vec![0x03, 0x14]));
    }
    if let Some(k) = shape.dup_key {
        let mut again = entries
            .iter()
            .find(|(key, _)| *key == k)
            .expect("the repeated key is one the body carries")
            .1
            .clone();
        if k == 2 {
            again = vec![0x02];
            again.extend(uint(shape.dup_fee));
        }
        entries.push((k, again));
    }
    let mut body = if shape.indefinite {
        vec![0xbf]
    } else {
        vec![0xa0 + entries.len() as u8]
    };
    for (_, e) in entries {
        body.extend(e);
    }
    if shape.indefinite {
        body.push(0xff);
    }
    body
}

/// Wire bytes of a one-tx block of `era`.
fn block_bytes(era: &EraCase, shape: Shape) -> Vec<u8> {
    if era.tag == 8 {
        return dijkstra::block(&[dijkstra::tx(&body_bytes(era, shape), &[0xa0], None)]);
    }
    let mut b = vec![0x82, era.tag, if era.five_elements { 0x85 } else { 0x84 }];
    b.extend(header_of(era.vector));
    b.push(0x81);
    b.extend(body_bytes(era, shape));
    b.extend([0x81, 0xa0]); // one empty witness set
    b.push(0xa0); // no auxiliary data
    if era.five_elements {
        b.push(0x80); // no invalid transactions
    }
    b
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

fn ledger(era: &EraCase) -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = era.protocol_major;
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.epoch_length = 100;
    ledger.utxo.utxo_set.insert(input(), byron_out(INPUT_VALUE));
    ledger
}

fn header_len(era: &EraCase) -> usize {
    header_of(era.vector).len()
}

/// Decode with both entry points, apply the block, and require the input to be spent.
fn assert_decodes_and_applies(era: &EraCase, bytes: &[u8]) {
    for (mode, decoded) in [
        ("decode_block", decode_block(bytes)),
        ("decode_block_minimal", decode_block_minimal(bytes)),
    ] {
        let mut block = decoded.unwrap_or_else(|e| panic!("{}: {mode}: {e}", era.name));
        assert_eq!(block.transactions.len(), 1, "{}: {mode}", era.name);
        // Inside the ttl window, and the header's claimed body size made the real one.
        block.header.slot = dugite_primitives::time::SlotNo(1);
        // The spent input is at the fixture Byron address: the tx needs its witness.
        let tx_hash = block.transactions[0].hash;
        block.transactions[0]
            .witness_set
            .vkey_witnesses
            .push(byron_fixture::witness(&tx_hash));
        block.header.body_size = (bytes.len() - 3 - header_len(era)) as u64;
        let mut ledger = ledger(era);
        ledger
            .apply_block(&block, BlockValidationMode::ValidateAll)
            .unwrap_or_else(|e| panic!("{}: {mode}: apply_block: {e}", era.name));
        assert!(
            !ledger.utxo.utxo_set.contains(&input()),
            "{}: {mode}: the tx was applied, so its input is spent",
            era.name
        );
    }
}

/// Both decode entry points refuse the block, naming the repeated key, so it can never reach
/// `apply_block`.
fn assert_refused(era: &EraCase, bytes: &[u8], key: u8) {
    for (mode, decoded) in [
        ("decode_block", decode_block(bytes)),
        ("decode_block_minimal", decode_block_minimal(bytes)),
    ] {
        let err = decoded
            .err()
            .unwrap_or_else(|| {
                panic!(
                    "{}: {mode}: a body that repeats key {key} must be refused at decode",
                    era.name
                )
            })
            .to_string();
        assert!(
            err.contains(&format!("Duplicate key: {key} while decoding type")),
            "{}: {mode}: unexpected error: {err}",
            era.name
        );
    }
}

/// Control: the same body without a repeat decodes and applies, in every era, definite and
/// indefinite map alike.
#[test]
fn body_without_a_repeated_key_decodes_and_applies() {
    for era in &ERAS {
        assert_decodes_and_applies(era, &block_bytes(era, Shape::plain()));
        let indefinite = Shape {
            indefinite: true,
            ..Shape::plain()
        };
        assert_decodes_and_applies(era, &block_bytes(era, indefinite));
    }
}

/// Key 0 twice with the SAME value (the dataset's `auto-repeated-entry` shape): refused.
#[test]
fn block_repeating_the_inputs_key_is_refused() {
    for era in &ERAS {
        let shape = Shape {
            dup_key: Some(0),
            ..Shape::plain()
        };
        assert_refused(era, &block_bytes(era, shape), 0);
    }
}

/// Key 2 twice with DIFFERENT values: refused. Last-wins would have applied the block with the
/// later fee, so this separates "refuse" from "keep the first" and from "keep the last".
#[test]
fn block_repeating_the_fee_key_with_a_different_value_is_refused() {
    for era in &ERAS {
        let shape = Shape {
            dup_key: Some(2),
            dup_fee: FEE + 1,
            ..Shape::plain()
        };
        assert_refused(era, &block_bytes(era, shape), 2);
    }
}

/// The same refusal when the map is indefinite-length (Haskell's `getSparseBlockIndef`).
#[test]
fn block_repeating_a_key_in_an_indefinite_map_is_refused() {
    for era in &ERAS {
        for key in [0u8, 1, 2] {
            let shape = Shape {
                dup_key: Some(key),
                indefinite: true,
                ..Shape::plain()
            };
            assert_refused(era, &block_bytes(era, shape), key);
        }
    }
}

/// Shelley's key 3 (`ttl`) is part of the same map: repeating it is refused too.
#[test]
fn shelley_block_repeating_the_ttl_key_is_refused() {
    let era = &ERAS[0];
    assert_eq!(era.name, "Shelley");
    let shape = Shape {
        dup_key: Some(3),
        ..Shape::plain()
    };
    assert_refused(era, &block_bytes(era, shape), 3);
}

/// Dijkstra (era tag 8) through `decode_block` and `decode_block_minimal`. Decode only: the block
/// is not applied, because the Dijkstra ledger rules are out of scope here. The refusal is the
/// `decodeSparseKeyed` one (`Decoding/Decoder.hs` L1267-1276), whose name is the decoded type.
#[test]
fn dijkstra_block_repeating_a_key_is_refused_at_decode() {
    let era = EraCase {
        name: "Dijkstra",
        tag: 8,
        vector: "conway.hex",
        protocol_major: 12,
        five_elements: true,
        needs_ttl: false,
        tagged_inputs: true,
    };
    // Control: the same block without a repeat decodes.
    for (mode, decoded) in [
        (
            "decode_block",
            decode_block(&block_bytes(&era, Shape::plain())),
        ),
        (
            "decode_block_minimal",
            decode_block_minimal(&block_bytes(&era, Shape::plain())),
        ),
    ] {
        let block = decoded.unwrap_or_else(|e| panic!("Dijkstra: {mode}: {e}"));
        assert_eq!(block.transactions.len(), 1, "Dijkstra: {mode}");
    }
    for key in [0u8, 1, 2] {
        for indefinite in [false, true] {
            let shape = Shape {
                dup_key: Some(key),
                indefinite,
                ..Shape::plain()
            };
            let bytes = block_bytes(&era, shape);
            for (mode, decoded) in [
                ("decode_block", decode_block(&bytes)),
                ("decode_block_minimal", decode_block_minimal(&bytes)),
            ] {
                let err = decoded
                    .err()
                    .unwrap_or_else(|| {
                        panic!("Dijkstra: {mode}: a body that repeats key {key} must be refused")
                    })
                    .to_string();
                assert!(
                    err.contains(&format!(
                        "Annotator (DijkstraTxBodyRaw 'TopTx DijkstraEra): Duplicate field key {key}"
                    )),
                    "Dijkstra: {mode}: unexpected error: {err}"
                );
            }
        }
    }
}
