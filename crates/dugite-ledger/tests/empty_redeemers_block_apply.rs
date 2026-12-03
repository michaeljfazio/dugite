//! An EMPTY redeemers field (witness-set key 5) is REFUSED at decode from decoder version 9.
//!
//! cardano-ledger rev 95b369053fd3, `eras/alonzo/impl/src/Cardano/Ledger/Alonzo/TxWits.hs`
//! L566-597, `DecCBOR (Annotator (RedeemersRaw era))`:
//!
//! ```haskell
//! ifDecoderVersionAtLeast (natVersion @9)
//!   ( peekTokenType >>= \case
//!       TypeMapLenIndef -> decodeMapRedeemers
//!       TypeMapLen -> decodeMapRedeemers
//!       _ -> ifDecoderVersionAtLeast (natVersion @12)
//!              (fail "List encoding of redeemers not supported starting with PV 12")
//!              decodeListRedeemers )
//!   ( mapTraverseableDecoderA (decodeList decodeAnnElement) (RedeemersRaw . Map.fromList) )
//!   where
//!     decodeMapRedeemers = decodeRedeemersWith $ do
//!       (_, xs) <- decodeListLikeWithCount decodeMapLenOrIndef (:) $ \_ -> ...
//!       case NE.nonEmpty xs of
//!         Nothing -> fail "Expected redeemers map to be non-empty"
//!         Just neList -> pure $ NE.reverse neList
//!     decodeListRedeemers = decodeRedeemersWith (decodeNonEmptyList decodeAnnElement)
//! ```
//!
//! `decodeNonEmptyList` (cardano-ledger-binary `Decoding/Decoder.hs` L545-550) fails "Empty
//! list found, expected non-empty". Conway blocks decode at version 9 (its `eraProtVerLow`), so
//! a Conway block whose tx carries `5: {}` or `5: []` (definite or indefinite) never reaches
//! the ledger rules. Below version 9 (Alonzo, Babbage) the branch is a plain `decodeList`, so an
//! empty list stays legal there: the Babbage control row decodes and APPLIES the same shape.
//!
//! Each case builds wire bytes, runs them through `decode_block` / `decode_block_minimal`, and
//! applies the decoded block with `apply_block(ValidateAll)` as the sync pipeline does.

use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_primitives::hash::Hash32;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{OutputDatum, TransactionInput, TransactionOutput};
use dugite_primitives::value::Value;
use dugite_serialization::{decode_block, decode_block_minimal};

#[path = "common/byron_fixture.rs"]
mod byron_fixture;

const INPUT_ID: [u8; 32] = [0x78; 32];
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
    /// Conway wraps the input set in tag 258.
    tagged_inputs: bool,
}

const BABBAGE: EraCase = EraCase {
    name: "Babbage",
    tag: 6,
    vector: "babbage.hex",
    protocol_major: 8,
    tagged_inputs: false,
};

const CONWAY: EraCase = EraCase {
    name: "Conway",
    tag: 7,
    vector: "conway.hex",
    protocol_major: 10,
    tagged_inputs: true,
};

/// The four empty redeemers encodings: definite/indefinite map and list.
const EMPTIES: [(&[u8], &str); 4] = [
    (&[0xa0], "definite empty map"),
    (&[0xbf, 0xff], "indefinite empty map"),
    (&[0x80], "definite empty list"),
    (&[0x9f, 0xff], "indefinite empty list"),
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

fn body_bytes(era: &EraCase) -> Vec<u8> {
    let mut body = vec![0xa3, 0x00];
    if era.tagged_inputs {
        body.extend([0xd9, 0x01, 0x02]);
    }
    body.extend([0x81, 0x82]);
    body.extend(bstr32(&INPUT_ID));
    body.push(0x00);
    // output: [address bytes (enterprise 0x61 + 28), coin]
    body.extend([0x01, 0x81, 0x82, 0x58, 0x1d, 0x61]);
    body.extend([0xbb; 28]);
    body.extend(uint(INPUT_VALUE - FEE));
    body.push(0x02);
    body.extend(uint(FEE));
    body
}

/// Wire bytes of a one-tx block of `era`. `redeemers` is the raw key-5 value of the witness
/// set; `None` omits the key (a witness set of `{}`).
fn block_bytes(era: &EraCase, redeemers: Option<&[u8]>) -> Vec<u8> {
    let mut b = vec![0x82, era.tag, 0x85];
    b.extend(header_of(era.vector));
    b.push(0x81);
    b.extend(body_bytes(era));
    b.push(0x81); // one witness set
    match redeemers {
        None => b.push(0xa0),
        Some(r) => {
            b.extend([0xa1, 0x05]);
            b.extend(r);
        }
    }
    b.push(0xa0); // no auxiliary data
    b.push(0x80); // no invalid transactions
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
fn assert_decodes_and_applies(era: &EraCase, bytes: &[u8], what: &str) {
    for (mode, decoded) in [
        ("decode_block", decode_block(bytes)),
        ("decode_block_minimal", decode_block_minimal(bytes)),
    ] {
        let mut block = decoded.unwrap_or_else(|e| panic!("{} {what}: {mode}: {e}", era.name));
        assert_eq!(block.transactions.len(), 1, "{} {what}: {mode}", era.name);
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
            .unwrap_or_else(|e| panic!("{} {what}: {mode}: apply_block: {e}", era.name));
        assert!(
            !ledger.utxo.utxo_set.contains(&input()),
            "{} {what}: {mode}: the tx was applied, so its input is spent",
            era.name
        );
    }
}

/// Both decode entry points refuse the block, so it can never reach `apply_block`.
fn assert_refused(era: &EraCase, bytes: &[u8], what: &str, expected: &str) {
    for (mode, decoded) in [
        ("decode_block", decode_block(bytes)),
        ("decode_block_minimal", decode_block_minimal(bytes)),
    ] {
        let err = decoded
            .err()
            .unwrap_or_else(|| {
                panic!(
                    "{}: {mode}: a tx whose redeemers field is a {what} must be refused at decode",
                    era.name
                )
            })
            .to_string();
        assert!(
            err.contains(expected),
            "{} {what}: {mode}: unexpected error: {err}",
            era.name
        );
    }
}

/// Control: a Conway tx that OMITS the redeemers key decodes and applies (the key is optional;
/// only an empty value is refused).
#[test]
fn conway_block_without_a_redeemers_key_decodes_and_applies() {
    assert_decodes_and_applies(&CONWAY, &block_bytes(&CONWAY, None), "no redeemers key");
}

/// Conway (decoder version 9): every empty redeemers encoding is refused at decode.
#[test]
fn conway_block_with_an_empty_redeemers_field_is_refused() {
    for (bytes, what) in EMPTIES {
        let expected = if what.contains("map") {
            "Expected redeemers map to be non-empty"
        } else {
            "Empty list found, expected non-empty"
        };
        assert_refused(&CONWAY, &block_bytes(&CONWAY, Some(bytes)), what, expected);
    }
}

/// Babbage (decoder version 7/8): the plain `decodeList` branch accepts an empty list, so the
/// same tx with `5: []` decodes and applies. This pins the version gate to Conway.
#[test]
fn babbage_block_with_an_empty_redeemers_list_decodes_and_applies() {
    for (bytes, what) in [
        (&[0x80][..], "definite empty list"),
        (&[0x9f, 0xff][..], "indefinite empty list"),
    ] {
        assert_decodes_and_applies(&BABBAGE, &block_bytes(&BABBAGE, Some(bytes)), what);
    }
    assert_decodes_and_applies(&BABBAGE, &block_bytes(&BABBAGE, None), "no redeemers key");
}
