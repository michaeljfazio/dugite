//! Key 3 (`ttl`) of a transaction body is REQUIRED in the Shelley era and optional from Allegra.
//!
//! cardano-ledger-shelley 1.20.0.1 `Shelley/TxBody.hs` L136-144 decodes the body with
//! `SparseKeyed "TxBody" basicShelleyTxBodyRaw boxBody [(0,"inputs"),(1,"outputs"),(2,"fee"),(3,"ttl")]`,
//! so `decodeSparse` (cardano-ledger-binary `Decoding/Coders.hs` L557-559, L642-653) fails with
//! "field ttl with key 3, not decoded." when it is absent, with no decoder-version gate.
//! Allegra (`Allegra/TxBody.hs` L202-209) reads key 3 with `ofield`, and every later era keeps it
//! optional. The decoder is chosen by the block's HFC era tag (consensus `Cardano/Node.hs`
//! `decodeDisk` and `Shelley/Ledger/Block.hs` `decodeShelleyBlock = eraDecoder @era ...`), never by
//! the protocol version in the header (issue #1219).
//!
//! The block is built as wire bytes, put through `decode_block` / `decode_block_minimal`, and the
//! decoded block is applied with `apply_block(ValidateAll)`, as the sync pipeline does.

use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_primitives::hash::Hash32;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{OutputDatum, TransactionInput, TransactionOutput};
use dugite_primitives::value::Value;
use dugite_serialization::{decode_block, decode_block_minimal};

#[path = "common/byron_fixture.rs"]
mod byron_fixture;

const INPUT_ID: [u8; 32] = [0x77; 32];
const FEE: u64 = 2_000_000;
const INPUT_VALUE: u64 = 10_000_000;
const SHELLEY_TAG: u8 = 2;
const ALLEGRA_TAG: u8 = 3;

/// The header of the real Shelley block vector (the decoder family, not the header's contents,
/// picks the era, so the same header serves an Allegra-tagged envelope).
fn shelley_fixture_header() -> Vec<u8> {
    let path = format!(
        "{}/../dugite-serialization/tests/test_vectors/shelley.hex",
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

fn bstr32(b: &[u8; 32]) -> Vec<u8> {
    let mut v = vec![0x58, 0x20];
    v.extend_from_slice(b);
    v
}

/// Wire bytes of a block under `era_tag` with one tx `{0: [in], 1: [out], 2: fee [, 3: ttl]}`.
fn block_bytes(era_tag: u8, ttl: Option<u8>) -> Vec<u8> {
    let mut body = vec![if ttl.is_some() { 0xa4 } else { 0xa3 }];
    body.extend([0x00, 0x81, 0x82]);
    body.extend(bstr32(&INPUT_ID));
    body.push(0x00);
    // output: [address bytes (enterprise 0x61 + 28), coin]
    body.extend([0x01, 0x81, 0x82, 0x58, 0x1d, 0x61]);
    body.extend([0xbb; 28]);
    body.push(0x1a);
    body.extend(((INPUT_VALUE - FEE) as u32).to_be_bytes());
    body.extend([0x02, 0x1a]);
    body.extend((FEE as u32).to_be_bytes());
    if let Some(ttl) = ttl {
        body.extend([0x03, ttl]);
    }

    let mut b = vec![0x82, era_tag, 0x84];
    b.extend(shelley_fixture_header());
    b.push(0x81);
    b.extend(body);
    b.extend([0x81, 0xa0]); // one empty witness set
    b.push(0xa0); // no auxiliary data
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

fn ledger(protocol_major: u64) -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = protocol_major;
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.epoch_length = 100;
    ledger.utxo.utxo_set.insert(input(), byron_out(INPUT_VALUE));
    ledger
}

/// Decode with both entry points, apply the block, and require the input to be spent.
fn assert_decodes_and_applies(bytes: &[u8], protocol_major: u64, expect_ttl: Option<u64>) {
    for (mode, decoded) in [
        ("decode_block", decode_block(bytes)),
        ("decode_block_minimal", decode_block_minimal(bytes)),
    ] {
        let mut block = decoded.unwrap_or_else(|e| panic!("{mode}: {e}"));
        assert_eq!(block.transactions.len(), 1, "{mode}");
        assert_eq!(
            block.transactions[0].body.ttl.map(|s| s.0),
            expect_ttl,
            "{mode}: ttl"
        );
        // Place the block inside the ttl window, and make the header's claimed body size the
        // real one (the fixture header belongs to another block).
        block.header.slot = dugite_primitives::time::SlotNo(1);
        // The spent input is at the fixture Byron address: the tx needs its witness.
        let tx_hash = block.transactions[0].hash;
        block.transactions[0]
            .witness_set
            .vkey_witnesses
            .push(byron_fixture::witness(&tx_hash));
        block.header.body_size = (bytes.len() - 3 - shelley_fixture_header().len()) as u64;
        let mut ledger = ledger(protocol_major);
        ledger
            .apply_block(&block, BlockValidationMode::ValidateAll)
            .unwrap_or_else(|e| panic!("{mode}: apply_block: {e}"));
        assert!(
            !ledger.utxo.utxo_set.contains(&input()),
            "{mode}: the tx was applied, so its input is spent"
        );
    }
}

/// A Shelley-era block whose tx omits ttl is refused at decode, so it can never be applied.
#[test]
fn shelley_block_without_ttl_is_refused() {
    let bytes = block_bytes(SHELLEY_TAG, None);
    for (mode, decoded) in [
        ("decode_block", decode_block(&bytes)),
        ("decode_block_minimal", decode_block_minimal(&bytes)),
    ] {
        let err = decoded.expect_err(mode).to_string();
        assert!(err.contains("ttl"), "{mode}: {err}");
    }
}

/// The same body bytes in an Allegra-era block are accepted and apply: ttl is optional there.
#[test]
fn allegra_block_without_ttl_is_accepted_and_applies() {
    assert_decodes_and_applies(&block_bytes(ALLEGRA_TAG, None), 3, None);
}

/// Control: a Shelley-era block that carries ttl decodes and applies.
#[test]
fn shelley_block_with_ttl_is_accepted_and_applies() {
    assert_decodes_and_applies(&block_bytes(SHELLEY_TAG, Some(20)), 2, Some(20));
}
