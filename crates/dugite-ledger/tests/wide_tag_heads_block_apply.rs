//! A CBOR tag written with a non-minimal (wide) head, on the real block and transaction paths.
//!
//! cardano-ledger rev 95b369053fd3 reads every ledger tag by VALUE. `allowTag setTag`
//! (`cardano-ledger-binary` `Decoding/Decoder.hs` L1338-1345) runs `decodeTagMaybe` (`Plain.hs`
//! L191-196: `TypeTag -> decodeTag`, `TypeTag64 -> decodeTag64`), and cborg 0.2.10's
//! `tryConsumeTag` (`Codec/CBOR/Read.hs` L2115-2152) reads the value from `d8 NN`, `d9 NNNN`,
//! `da NNNNNNNN` and `db NN*8` alike, with no canonicity check (only `ConsumeTagCanonical`
//! has one). So the set tag 258 is the same tag as `d9 0102`, `da 00000102` or
//! `db 0000000000000102`, as are `#6.24` (`decodeNestedCborTag`, `Decoding.hs` L213-216) and
//! the plutus-data constructor tags (`decodeConstr` = `decodeTag64`, plutus-core
//! `PlutusCore/Data.hs`).
//!
//! The bignum tags 2 and 3 are the one exception: cborg's `decodeInteger` reads a bignum only
//! from the one-byte heads `0xc2` / `0xc3`, and `peekTokenType` reports `TypeInteger` for those
//! two bytes alone (`decodeTokenTypeTable`, `Read.hs` L1486-1489), so plutus-core's `decodeData`
//! sends a wide `d8 02` to `decodeConstr`, which fails with "Unrecognized tag 2". Likewise
//! `0xbb` (`TypeMapLen64`) is not the redeemers map form (`Alonzo/TxWits.hs` L566-577).
//!
//! Each case builds wire bytes and runs them through `decode_block` / `decode_block_minimal`
//! (and `apply_block(ValidateAll)` where the block must be adopted) or `decode_transaction`, as
//! the sync pipeline and the mempool do.

use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{
    OutputDatum, PlutusData, TransactionInput, TransactionOutput,
};
use dugite_primitives::value::Value;
use dugite_serialization::{decode_block, decode_block_minimal, decode_transaction};
use num_bigint::BigInt;

#[path = "common/byron_fixture.rs"]
mod byron_fixture;

const INPUT_ID: [u8; 32] = [0x77; 32];
const INPUT_VALUE: u64 = 10_000_000;
const FEE: u64 = 2_000_000;
/// Conway's HFC era tag.
const CONWAY: u8 = 7;
/// `decode_transaction`'s Conway era id.
const CONWAY_TX: u16 = 6;

/// Every head width cborg reads tag 258 from.
const SET_TAG_HEADS: [&[u8]; 3] = [
    &[0xd9, 0x01, 0x02],
    &[0xda, 0x00, 0x00, 0x01, 0x02],
    &[0xdb, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02],
];

fn header() -> Vec<u8> {
    let path = format!(
        "{}/../dugite-serialization/tests/test_vectors/conway.hex",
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

/// A Conway body spending `INPUT_ID#0`, its input set behind `set_tag`.
fn body(set_tag: &[u8]) -> Vec<u8> {
    let mut b = vec![0xa3, 0x00];
    b.extend_from_slice(set_tag);
    b.extend([0x81, 0x82]);
    b.extend(bstr32(&INPUT_ID));
    b.push(0x00);
    // output: [enterprise address, coin]
    b.extend([0x01, 0x81, 0x82, 0x58, 0x1d, 0x61]);
    b.extend([0xbb; 28]);
    b.extend(uint(INPUT_VALUE - FEE));
    b.push(0x02);
    b.extend(uint(FEE));
    b
}

/// A one-tx Conway block.
fn block(body: &[u8], witness_set: &[u8]) -> Vec<u8> {
    let mut b = vec![0x82, CONWAY, 0x85];
    b.extend(header());
    b.push(0x81);
    b.extend_from_slice(body);
    b.push(0x81);
    b.extend_from_slice(witness_set);
    b.push(0xa0); // no auxiliary data
    b.push(0x80); // no invalid transactions
    b
}

/// A standalone Conway tx `[body, witness_set, true, null]`.
fn tx(body: &[u8], witness_set: &[u8]) -> Vec<u8> {
    let mut t = vec![0x84];
    t.extend_from_slice(body);
    t.extend_from_slice(witness_set);
    t.extend([0xf5, 0xf6]);
    t
}

/// A witness set `{4: <set_tag> [data]}` carrying one plutus datum.
fn wits_with_datum(set_tag: &[u8], datum: &[u8]) -> Vec<u8> {
    let mut w = vec![0xa1, 0x04];
    w.extend_from_slice(set_tag);
    w.push(0x81);
    w.extend_from_slice(datum);
    w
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

fn ledger() -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 10;
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.epoch_length = 100;
    ledger.utxo.utxo_set.insert(input(), byron_out(INPUT_VALUE));
    ledger
}

/// The set tag of the input set is tag 258 at every head width: the block decodes with both
/// entry points, the tx id is the hash of the body bytes AS WRITTEN (never of a re-encoding
/// with the minimal head), and `apply_block(ValidateAll)` adopts it and spends the input.
#[test]
fn a_block_whose_input_set_tag_has_a_wide_head_decodes_and_applies() {
    for set_tag in SET_TAG_HEADS {
        let body = body(set_tag);
        let bytes = block(&body, &[0xa0]);
        let tag_hex = hex::encode(set_tag);
        for (mode, decoded) in [
            ("decode_block", decode_block(&bytes)),
            ("decode_block_minimal", decode_block_minimal(&bytes)),
        ] {
            let mut block = decoded.unwrap_or_else(|e| panic!("set tag {tag_hex}: {mode}: {e}"));
            assert_eq!(block.transactions.len(), 1, "set tag {tag_hex}: {mode}");
            let tx_hash = block.transactions[0].hash;
            assert_eq!(
                tx_hash,
                blake2b_256(&body),
                "set tag {tag_hex}: {mode}: the tx id is the hash of the original body bytes"
            );
            assert_eq!(block.transactions[0].body.inputs, vec![input()]);
            block.header.slot = dugite_primitives::time::SlotNo(1);
            block.transactions[0]
                .witness_set
                .vkey_witnesses
                .push(byron_fixture::witness(&tx_hash));
            block.header.body_size = (bytes.len() - 3 - header().len()) as u64;
            let mut ledger = ledger();
            ledger
                .apply_block(&block, BlockValidationMode::ValidateAll)
                .unwrap_or_else(|e| panic!("set tag {tag_hex}: {mode}: apply_block: {e}"));
            assert!(
                !ledger.utxo.utxo_set.contains(&input()),
                "set tag {tag_hex}: {mode}: the tx was applied, so its input is spent"
            );
        }
    }
}

/// The witness-set sets (`vkeywitness` key 0, `plutus_data` key 4) behind a wide set tag decode
/// through `decode_transaction`, to the same values as the minimal head, and the raw datum bytes
/// kept for the script-integrity hash are the bytes as written.
#[test]
fn a_transaction_whose_witness_sets_have_wide_set_tags_decodes() {
    let body = body(SET_TAG_HEADS[0]);
    let mut reference = None;
    for set_tag in SET_TAG_HEADS {
        let mut w = vec![0xa2, 0x00];
        w.extend_from_slice(set_tag);
        w.extend([0x81, 0x82, 0x58, 0x20]);
        w.extend([0x11; 32]);
        w.extend([0x58, 0x40]);
        w.extend([0x22; 64]);
        w.push(0x04);
        w.extend_from_slice(set_tag);
        w.extend([0x81, 0x05]);
        let t = decode_transaction(CONWAY_TX, &tx(&body, &w))
            .unwrap_or_else(|e| panic!("set tag {}: {e}", hex::encode(set_tag)));
        assert_eq!(t.witness_set.vkey_witnesses.len(), 1);
        // The script-integrity preimage is the datum set AS WRITTEN, wide tag head included
        // (Haskell hashes the `TxDats` `originalBytes`), never a minimal-head re-encoding.
        let mut written = set_tag.to_vec();
        written.extend([0x81, 0x05]);
        assert_eq!(
            t.witness_set.raw_plutus_data_cbor.as_deref(),
            Some(&written[..]),
            "set tag {}",
            hex::encode(set_tag)
        );
        assert_eq!(
            t.witness_set.plutus_data,
            vec![PlutusData::Integer(BigInt::from(5))]
        );
        let got = (
            t.witness_set.vkey_witnesses[0].vkey.clone(),
            t.witness_set.vkey_witnesses[0].signature.clone(),
        );
        match &reference {
            None => reference = Some(got),
            Some(r) => assert_eq!(&got, r, "set tag {}", hex::encode(set_tag)),
        }
    }
}

/// A bignum is the one-byte `c2` / `c3` head only. `d8 02`, `d9 0002`, `da 00000002` and
/// `db 00..02` are refused by `decode_transaction` and `decode_block` (Haskell: `TypeTag` ->
/// `decodeConstr` -> "Unrecognized tag 2"); `c2` and `c3` decode. `decode_block_minimal` is not
/// asked: it skips the witness set by design (replay of blocks already adopted).
#[test]
fn a_bignum_tag_with_a_wide_head_is_refused_in_plutus_data() {
    let body = body(SET_TAG_HEADS[0]);
    // tag 2 / tag 3 over h'05'
    let accepted: [(&[u8], i64); 2] = [(&[0xc2, 0x41, 0x05], 5), (&[0xc3, 0x41, 0x05], -6)];
    for (datum, value) in accepted {
        let w = wits_with_datum(SET_TAG_HEADS[0], datum);
        let t = decode_transaction(CONWAY_TX, &tx(&body, &w))
            .unwrap_or_else(|e| panic!("{}: {e}", hex::encode(datum)));
        assert_eq!(
            t.witness_set.plutus_data,
            vec![PlutusData::Integer(BigInt::from(value))]
        );
        decode_block(&block(&body, &w)).expect("a c2/c3 bignum decodes in a block");
    }
    let refused: [&[u8]; 5] = [
        &[0xd8, 0x02, 0x41, 0x05],
        &[0xd9, 0x00, 0x02, 0x41, 0x05],
        &[0xda, 0x00, 0x00, 0x00, 0x02, 0x41, 0x05],
        &[0xdb, 0, 0, 0, 0, 0, 0, 0, 0x02, 0x41, 0x05],
        &[0xd8, 0x03, 0x41, 0x05],
    ];
    for datum in refused {
        let w = wits_with_datum(SET_TAG_HEADS[0], datum);
        let d = hex::encode(datum);
        assert!(
            decode_transaction(CONWAY_TX, &tx(&body, &w)).is_err(),
            "{d}: a wide bignum head must be refused by decode_transaction"
        );
        assert!(
            decode_block(&block(&body, &w)).is_err(),
            "{d}: a wide bignum head must be refused by decode_block"
        );
    }
}

/// The constructor tags (121..127, 1280..1400, 102) are read by value at any head width.
#[test]
fn a_constructor_tag_with_a_wide_head_decodes() {
    let body = body(SET_TAG_HEADS[0]);
    let cases: [(&[u8], u64); 5] = [
        (&[0xd8, 0x79, 0x80], 0),
        (&[0xd9, 0x00, 0x79, 0x80], 0),
        (&[0xdb, 0, 0, 0, 0, 0, 0, 0, 0x7f, 0x80], 6),
        (&[0xda, 0x00, 0x00, 0x05, 0x00, 0x80], 7),
        (&[0xd9, 0x00, 0x66, 0x82, 0x18, 0x2a, 0x80], 42),
    ];
    for (datum, constr) in cases {
        let w = wits_with_datum(SET_TAG_HEADS[1], datum);
        let t = decode_transaction(CONWAY_TX, &tx(&body, &w))
            .unwrap_or_else(|e| panic!("{}: {e}", hex::encode(datum)));
        assert_eq!(
            t.witness_set.plutus_data,
            vec![PlutusData::Constr(constr, vec![])],
            "{}",
            hex::encode(datum)
        );
    }
}

/// An inline datum behind a wide `#6.24` head decodes (`decodeNestedCborTag` reads the value).
#[test]
fn an_inline_datum_behind_a_wide_tag_24_head_decodes() {
    for tag24 in [
        &[0xd8, 0x18][..],
        &[0xd9, 0x00, 0x18],
        &[0xda, 0, 0, 0, 0x18],
    ] {
        let mut b = vec![0xa3, 0x00, 0x81, 0x82];
        b.extend(bstr32(&INPUT_ID));
        b.push(0x00);
        // output {0: addr, 1: coin, 2: [1, #6.24(h'05')]}
        b.extend([0x01, 0x81, 0xa3, 0x00, 0x58, 0x1d, 0x61]);
        b.extend([0xbb; 28]);
        b.push(0x01);
        b.extend(uint(INPUT_VALUE - FEE));
        b.extend([0x02, 0x82, 0x01]);
        b.extend_from_slice(tag24);
        b.extend([0x41, 0x05]);
        b.push(0x02);
        b.extend(uint(FEE));
        let t = decode_transaction(CONWAY_TX, &tx(&b, &[0xa0]))
            .unwrap_or_else(|e| panic!("{}: {e}", hex::encode(tag24)));
        match &t.body.outputs[0].datum {
            OutputDatum::InlineDatum { data, .. } => {
                assert_eq!(*data, PlutusData::Integer(BigInt::from(5)))
            }
            other => panic!(
                "{}: expected an inline datum, got {other:?}",
                hex::encode(tag24)
            ),
        }
    }
}

/// The redeemers map form is `TypeMapLen` / `TypeMapLenIndef` only: an 8-byte map head `bb`
/// is `TypeMapLen64`, which Haskell sends to the list decoder, and is refused by
/// `decode_transaction` and `decode_block`. The 1-, 2-, 3- and 5-byte heads of the same map
/// decode.
#[test]
fn a_redeemers_map_with_an_eight_byte_head_is_refused() {
    let body = body(SET_TAG_HEADS[0]);
    // {[0, 0]: [0, [1, 1]]}
    let entry = [0x82, 0x00, 0x00, 0x82, 0x00, 0x82, 0x01, 0x01];
    let wits = |map_head: &[u8]| {
        let mut w = vec![0xa1, 0x05];
        w.extend_from_slice(map_head);
        w.extend(entry);
        w
    };
    for head in [
        &[0xa1][..],
        &[0xb8, 0x01],
        &[0xb9, 0x00, 0x01],
        &[0xba, 0, 0, 0, 1],
    ] {
        let w = wits(head);
        let t = decode_transaction(CONWAY_TX, &tx(&body, &w))
            .unwrap_or_else(|e| panic!("{}: {e}", hex::encode(head)));
        assert_eq!(t.witness_set.redeemers.len(), 1);
        decode_block(&block(&body, &w)).expect("a redeemers map decodes in a block");
    }
    let w = wits(&[0xbb, 0, 0, 0, 0, 0, 0, 0, 1]);
    assert!(
        decode_transaction(CONWAY_TX, &tx(&body, &w)).is_err(),
        "a bb redeemers map must be refused by decode_transaction"
    );
    assert!(
        decode_block(&block(&body, &w)).is_err(),
        "a bb redeemers map must be refused by decode_block"
    );
}
