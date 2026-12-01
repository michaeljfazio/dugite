//! Tx-body keys 0 (inputs), 1 (outputs) and 2 (fee) are REQUIRED in every era (#1345).
//!
//! cardano-ledger rev 95b369053fd3 decodes each era's body through `SparseKeyed` with a
//! required-field list: Shelley `Shelley/TxBody.hs` L136-144 (`[(0,"inputs"),(1,"outputs"),
//! (2,"fee"),(3,"ttl")]`), Allegra and Mary `Allegra/TxBody.hs` L149-156 (`[0,1,2]`), Alonzo
//! `Alonzo/TxBody.hs` L494-498, Babbage `Babbage/TxBody.hs` L561-565 and Conway
//! `Conway/TxBody.hs` L263-267 (`inputs`, `outputs`, `fee`). `decodeSparse` (cardano-ledger-binary
//! `Decoding/Coders.hs` L552-559) fails through `unusedRequiredKeys` (L642-653) with
//! "field <name> with key <k>, not decoded." when one is absent, with no decoder-version gate.
//!
//! The harm of a decoder that defaults them: a body without outputs, or without a fee, decodes
//! with an empty output list or a zero fee and is then judged by Phase-1. Under a zero
//! `minFeeA/B` a body with no fee key is a VALID block to dugite that cardano-node refuses.
//!
//! Each case builds wire bytes, puts them through `decode_block` / `decode_block_minimal`, and
//! applies the decoded block with `apply_block(ValidateAll)` as the sync pipeline does. The
//! control rows prove the harness applies a block whose keys are all present (including an empty
//! outputs array and a zero fee), so a refusal can only be the missing key.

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

/// Which body keys the built tx carries.
#[derive(Clone, Copy)]
struct Keys {
    inputs: bool,
    outputs: bool,
    fee: bool,
    /// Coin of the single output, `None` = the outputs array is empty.
    output_coin: Option<u64>,
    fee_coin: u64,
}

impl Keys {
    /// All keys present, one output, fee `FEE`.
    fn all() -> Self {
        Keys {
            inputs: true,
            outputs: true,
            fee: true,
            output_coin: Some(INPUT_VALUE - FEE),
            fee_coin: FEE,
        }
    }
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

fn bstr32(b: &[u8; 32]) -> Vec<u8> {
    let mut v = vec![0x58, 0x20];
    v.extend_from_slice(b);
    v
}

fn body_bytes(era: &EraCase, keys: Keys) -> Vec<u8> {
    let mut entries: Vec<u8> = Vec::new();
    let mut n = 0u8;
    if keys.inputs {
        n += 1;
        entries.push(0x00);
        if era.tagged_inputs {
            entries.extend([0xd9, 0x01, 0x02]);
        }
        entries.extend([0x81, 0x82]);
        entries.extend(bstr32(&INPUT_ID));
        entries.push(0x00);
    }
    if keys.outputs {
        n += 1;
        entries.push(0x01);
        match keys.output_coin {
            None => entries.push(0x80),
            Some(coin) => {
                // output: [address bytes (enterprise 0x61 + 28), coin]
                entries.extend([0x81, 0x82, 0x58, 0x1d, 0x61]);
                entries.extend([0xbb; 28]);
                entries.extend(uint(coin));
            }
        }
    }
    if keys.fee {
        n += 1;
        entries.push(0x02);
        entries.extend(uint(keys.fee_coin));
    }
    if era.needs_ttl {
        n += 1;
        entries.extend([0x03, 0x14]);
    }
    let mut body = vec![0xa0 + n];
    body.extend(entries);
    body
}

/// Wire bytes of a one-tx block of `era`.
fn block_bytes(era: &EraCase, keys: Keys) -> Vec<u8> {
    let mut b = vec![0x82, era.tag, if era.five_elements { 0x85 } else { 0x84 }];
    b.extend(header_of(era.vector));
    b.push(0x81);
    b.extend(body_bytes(era, keys));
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

fn ledger(era: &EraCase, zero_min_fee: bool) -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = era.protocol_major;
    if zero_min_fee {
        params.min_fee_a = 0;
        params.min_fee_b = 0;
    }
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
fn assert_decodes_and_applies(era: &EraCase, bytes: &[u8], zero_min_fee: bool) {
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
        let mut ledger = ledger(era, zero_min_fee);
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

/// Both decode entry points refuse the block, naming the missing field and key, so it can never
/// reach `apply_block`.
fn assert_refused(era: &EraCase, bytes: &[u8], field_and_key: &str) {
    for (mode, decoded) in [
        ("decode_block", decode_block(bytes)),
        ("decode_block_minimal", decode_block_minimal(bytes)),
    ] {
        let err = decoded
            .err()
            .unwrap_or_else(|| {
                panic!(
                    "{}: {mode}: a body without `{field_and_key}` must be refused at decode",
                    era.name
                )
            })
            .to_string();
        assert!(
            err.contains(field_and_key) && err.contains("not decoded"),
            "{}: {mode}: unexpected error: {err}",
            era.name
        );
    }
}

/// Control: with every required key present the block decodes and applies, in every era.
#[test]
fn all_required_keys_present_decodes_and_applies() {
    for era in &ERAS {
        assert_decodes_and_applies(era, &block_bytes(era, Keys::all()), false);
    }
}

/// No outputs KEY: refused. (An empty outputs ARRAY is a legal body and applies: see below.)
#[test]
fn block_without_outputs_key_is_refused() {
    for era in &ERAS {
        let keys = Keys {
            outputs: false,
            // The tx that spends the whole input as fee, as a withdraw-only or burn-only tx would.
            fee_coin: INPUT_VALUE,
            ..Keys::all()
        };
        assert_refused(era, &block_bytes(era, keys), "field outputs with key 1");
    }
}

/// An empty outputs array is a different wire body and is accepted: the key is what is required,
/// not a non-empty list.
#[test]
fn block_with_empty_outputs_array_applies() {
    for era in &ERAS {
        let keys = Keys {
            output_coin: None,
            fee_coin: INPUT_VALUE,
            ..Keys::all()
        };
        assert_decodes_and_applies(era, &block_bytes(era, keys), false);
    }
}

/// No fee KEY: refused, even under a zero `minFeeA/B` where a defaulted zero fee would pass
/// Phase-1 and dugite would accept a block cardano-node refuses.
#[test]
fn block_without_fee_key_is_refused_even_when_min_fee_is_zero() {
    for era in &ERAS {
        let keys = Keys {
            fee: false,
            output_coin: Some(INPUT_VALUE),
            fee_coin: 0,
            ..Keys::all()
        };
        assert_refused(era, &block_bytes(era, keys), "field fee with key 2");
    }
}

/// Control for the row above: the same body with an explicit zero fee applies under a zero
/// `minFeeA/B`, so the refusal there is the missing key, not the fee amount.
#[test]
fn block_with_explicit_zero_fee_applies_when_min_fee_is_zero() {
    for era in &ERAS {
        let keys = Keys {
            output_coin: Some(INPUT_VALUE),
            fee_coin: 0,
            ..Keys::all()
        };
        assert_decodes_and_applies(era, &block_bytes(era, keys), true);
    }
}

/// No inputs KEY: refused.
#[test]
fn block_without_inputs_key_is_refused() {
    for era in &ERAS {
        let keys = Keys {
            inputs: false,
            ..Keys::all()
        };
        assert_refused(era, &block_bytes(era, keys), "field inputs with key 0");
    }
}

/// All three missing: Haskell's `unusedRequiredKeys` reports every missing field in one message.
#[test]
fn block_without_any_required_key_reports_all_of_them() {
    for era in &ERAS {
        let keys = Keys {
            inputs: false,
            outputs: false,
            fee: false,
            ..Keys::all()
        };
        assert_refused(
            era,
            &block_bytes(era, keys),
            "field inputs with key 0, and field outputs with key 1, and field fee with key 2",
        );
    }
}
