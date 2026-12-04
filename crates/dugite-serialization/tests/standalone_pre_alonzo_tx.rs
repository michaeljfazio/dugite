//! The standalone Shelley, Allegra and Mary transaction is the 3-element `[body, witnesses,
//! aux / null]`, and only that.
//!
//! cardano-ledger `95b369053fd3`, `eras/shelley/impl/src/Cardano/Ledger/Shelley/Tx.hs` L185-194:
//!
//! ```text
//! instance ... => DecCBOR (Annotator (ShelleyTx l era)) where
//!   decCBOR = ... decode $ Ann (RecD ShelleyTx) <*! From <*! From
//!                          <*! D (sequence <$> decodeNullStrictMaybe decCBOR)
//! ```
//!
//! Allegra (`Allegra/Tx.hs` L97) and Mary (`Mary/Tx.hs` L94) reuse it. There is no `isValid`
//! slot before Alonzo, so a 4-element array is a size mismatch. Alonzo and later
//! (`Alonzo/Tx.hs` L587-604) peek the token after the witnesses: a bool is `isValid` (4
//! elements), anything else means it was omitted (3).
//!
//! The transactions here are real: the transactions of the Shelley and Mary fixture blocks (the
//! repository has no real Allegra block, so the Mary one re-tagged is the convention), taken
//! from `decode_block`. A block-borne transaction's `raw_cbor` is the 3-element standalone form.

use dugite_primitives::era::Era;
use dugite_primitives::transaction::Transaction;
use dugite_serialization::{
    decode_block, decode_transaction, decode_transaction_for_era, encode_transaction,
};

fn vector(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/test_vectors/{name}.hex",
        env!("CARGO_MANIFEST_DIR")
    );
    hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap()
}

/// (name, HFC era index of its transactions, a real block's transactions)
fn real_txs() -> Vec<(&'static str, u16, Vec<Transaction>)> {
    let allegra = {
        let mut b = vector("mary");
        assert_eq!(&b[..2], &[0x82, 0x04], "the Mary fixture's storage era tag");
        b[1] = 0x03;
        b
    };
    vec![
        (
            "shelley",
            1,
            decode_block(&vector("shelley")).unwrap().transactions,
        ),
        ("allegra", 2, decode_block(&allegra).unwrap().transactions),
        (
            "mary",
            3,
            decode_block(&vector("mary")).unwrap().transactions,
        ),
        (
            "alonzo",
            4,
            decode_block(&vector("alonzo")).unwrap().transactions,
        ),
        (
            "babbage",
            5,
            decode_block(&vector("babbage")).unwrap().transactions,
        ),
        (
            "conway",
            6,
            decode_block(&vector("conway")).unwrap().transactions,
        ),
    ]
}

/// `[body, witnesses, is_valid, aux]` from the original spans of a decoded transaction.
fn four_element(tx: &Transaction) -> Vec<u8> {
    let mut v = vec![0x84];
    v.extend_from_slice(tx.raw_body_cbor.as_deref().unwrap());
    v.extend_from_slice(tx.raw_witness_cbor.as_deref().unwrap());
    v.push(if tx.is_valid { 0xf5 } else { 0xf4 });
    match tx
        .auxiliary_data
        .as_ref()
        .and_then(|a| a.raw_cbor.as_deref())
    {
        Some(aux) => v.extend_from_slice(aux),
        None => v.push(0xf6),
    }
    v
}

#[test]
fn real_pre_alonzo_transactions_decode_in_their_three_element_form() {
    let mut checked = 0;
    for (name, era_id, txs) in real_txs().into_iter().take(3) {
        for (i, tx) in txs.iter().enumerate() {
            let raw = tx.raw_cbor.as_deref().expect("a block tx keeps its bytes");
            assert_eq!(
                raw[0], 0x83,
                "{name} tx {i}: the standalone form is array(3)"
            );
            let decoded =
                decode_transaction(era_id, raw).unwrap_or_else(|e| panic!("{name} tx {i}: {e}"));
            assert_eq!(decoded.hash, tx.hash, "{name} tx {i}");
            assert!(decoded.is_valid, "{name} tx {i}");
            assert_eq!(decoded.raw_cbor.as_deref(), Some(raw));
            decode_transaction_for_era(tx.era, raw)
                .unwrap_or_else(|e| panic!("{name} tx {i} (for_era): {e}"));
            checked += 1;
        }
    }
    assert!(checked >= 3, "the fixtures carry pre-Alonzo transactions");
}

#[test]
fn a_four_element_pre_alonzo_transaction_is_refused() {
    let mut refused = 0;
    for (name, era_id, txs) in real_txs().into_iter().take(3) {
        for (i, tx) in txs.iter().enumerate() {
            let four = four_element(tx);
            let err = decode_transaction(era_id, &four)
                .expect_err(&format!("{name} tx {i}: a 4-element pre-Alonzo tx"));
            assert!(
                err.to_string().contains("expected array(3)"),
                "{name} tx {i}: refused for the envelope: {err}"
            );
            decode_transaction_for_era(tx.era, &four).expect_err(&format!(
                "{name} tx {i}: a 4-element pre-Alonzo tx (for_era)"
            ));
            refused += 1;
        }
    }
    assert!(refused >= 3);
}

/// Alonzo and later still carry the `isValid` flag, and the flag stays optional: the real
/// Alonzo-family block transactions in the fixtures decode in both shapes.
#[test]
fn an_alonzo_family_transaction_keeps_the_optional_is_valid_flag() {
    let mut checked = 0;
    for (name, era_id, txs) in real_txs().into_iter().skip(3) {
        for tx in &txs {
            let raw = tx.raw_cbor.as_deref().unwrap();
            assert_eq!(raw[0], 0x84, "{name}: an on-chain tx has isValid");
            let with_flag = decode_transaction(era_id, raw).unwrap();
            let mut three = vec![0x83];
            three.extend_from_slice(tx.raw_body_cbor.as_deref().unwrap());
            three.extend_from_slice(tx.raw_witness_cbor.as_deref().unwrap());
            match tx
                .auxiliary_data
                .as_ref()
                .and_then(|a| a.raw_cbor.as_deref())
            {
                Some(aux) => three.extend_from_slice(aux),
                None => three.push(0xf6),
            }
            let without = decode_transaction(era_id, &three).unwrap();
            assert_eq!(with_flag.hash, without.hash, "{name}");
            assert!(without.is_valid, "{name}");
            checked += 1;
        }
    }
    assert!(checked > 0);
}

/// What dugite writes it can read, and what Haskell reads: the standalone encoder emits the
/// 3-element form before Alonzo.
#[test]
fn the_encoder_writes_three_elements_before_alonzo_and_four_from_alonzo() {
    for (name, era_id, txs) in real_txs() {
        for tx in &txs {
            let encoded = encode_transaction(tx);
            let want = if era_id <= 3 { 0x83 } else { 0x84 };
            assert_eq!(encoded[0], want, "{name}: standalone array header");
            let back = decode_transaction(era_id, &encoded)
                .unwrap_or_else(|e| panic!("{name}: dugite's own encoding must decode: {e}"));
            assert_eq!(back.era, tx.era, "{name}");
            assert_eq!(back.body.inputs.len(), tx.body.inputs.len(), "{name}");
        }
    }
    // The Era type used for the comparison above.
    assert!(Era::Mary < Era::Alonzo);
}
