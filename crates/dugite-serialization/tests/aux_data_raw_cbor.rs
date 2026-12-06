//! `encode_auxiliary_data` / `encode_auxiliary_data_for_era` reproduce decoded auxiliary data
//! byte for byte.
//!
//! The auxiliary-data hash is `blake2b_256` of the ORIGINAL bytes (cardano-ledger
//! `MemoBytes`/`Annotator` keeps them), so any form the decoder accepts must survive an
//! encode unchanged: an indefinite-length map, metadata keys out of order, an Alonzo map whose
//! keys are not in ascending order, the Allegra/Mary array form. Re-encoding from the parsed
//! fields canonicalises all of them. Every other encoder keeps `raw_cbor`; this one did not.

use dugite_primitives::era::Era;
use dugite_serialization::{
    decode_block, decode_transaction, encode_auxiliary_data, encode_auxiliary_data_for_era,
};

/// A transaction `[body, witnesses, aux]` / `[body, witnesses, true, aux]` carrying `aux`.
fn tx_with_aux(era_id: u16, aux: &[u8]) -> Vec<u8> {
    let body = [0xa4u8, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x03, 0x00];
    let mut t = if era_id >= 4 { vec![0x84] } else { vec![0x83] };
    t.extend(body);
    t.push(0xa0);
    if era_id >= 4 {
        t.push(0xf5);
    }
    t.extend_from_slice(aux);
    t
}

/// (label, era ids that decode it, bytes)
fn forms() -> Vec<(&'static str, Vec<u16>, Vec<u8>)> {
    vec![
        // {_ 1: "a", 0: "b"}: indefinite map, keys out of order
        (
            "indefinite metadata map, keys out of order",
            vec![1, 2, 3, 4, 5, 6],
            vec![0xbf, 0x01, 0x61, 0x61, 0x00, 0x61, 0x62, 0xff],
        ),
        // [{1: "a"}, [[0, h28]]]: the Allegra/Mary array form, with an indefinite script array
        (
            "allegra array form with an indefinite script list",
            vec![2, 3],
            {
                let mut v = vec![0x82, 0xa1, 0x01, 0x61, 0x61, 0x9f, 0x82, 0x00, 0x58, 0x1c];
                v.extend([0x11; 28]);
                v.push(0xff);
                v
            },
        ),
        // 259({1: [], 0: {1: "a"}}): Alonzo map, scripts key before metadata key
        (
            "alonzo tag 259 map, keys out of order",
            vec![4, 5, 6],
            vec![
                0xd9, 0x01, 0x03, 0xa2, 0x01, 0x80, 0x00, 0xa1, 0x01, 0x61, 0x61,
            ],
        ),
        // 259({_ 0: {_ 1: "a"}})
        (
            "alonzo tag 259 indefinite map with indefinite metadata",
            vec![4, 5, 6],
            vec![
                0xd9, 0x01, 0x03, 0xbf, 0x00, 0xbf, 0x01, 0x61, 0x61, 0xff, 0xff,
            ],
        ),
    ]
}

fn era_of(era_id: u16) -> Era {
    match era_id {
        1 => Era::Shelley,
        2 => Era::Allegra,
        3 => Era::Mary,
        4 => Era::Alonzo,
        5 => Era::Babbage,
        6 => Era::Conway,
        _ => unreachable!(),
    }
}

#[test]
fn decoded_auxiliary_data_encodes_to_its_original_bytes() {
    let mut checked = 0;
    for (label, eras, raw) in forms() {
        for era_id in eras {
            let tx = decode_transaction(era_id, &tx_with_aux(era_id, &raw))
                .unwrap_or_else(|e| panic!("{label}, era {era_id}: {e}"));
            let aux = tx.auxiliary_data.as_ref().expect("aux data");
            assert_eq!(aux.raw_cbor.as_deref(), Some(&raw[..]), "{label}: raw_cbor");
            assert_eq!(
                encode_auxiliary_data(aux),
                raw,
                "{label}, era {era_id}: encode_auxiliary_data"
            );
            assert_eq!(
                encode_auxiliary_data_for_era(aux, era_of(era_id)),
                raw,
                "{label}, era {era_id}: encode_auxiliary_data_for_era"
            );
            checked += 1;
        }
    }
    assert!(checked >= 10, "{checked}");
}

/// Real auxiliary data from the repository's real blocks: every transaction that carries one
/// re-encodes to the exact bytes the block holds.
#[test]
fn real_block_auxiliary_data_round_trips() {
    let mut seen = 0;
    for name in ["shelley", "mary", "alonzo", "babbage", "conway"] {
        let path = format!(
            "{}/tests/test_vectors/{}.hex",
            env!("CARGO_MANIFEST_DIR"),
            name
        );
        let bytes = hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap();
        let block = decode_block(&bytes).unwrap();
        for tx in &block.transactions {
            if let Some(aux) = &tx.auxiliary_data {
                let raw = aux
                    .raw_cbor
                    .as_ref()
                    .expect("a decoded aux keeps its bytes");
                assert_eq!(&encode_auxiliary_data(aux), raw, "{name}");
                assert_eq!(&encode_auxiliary_data_for_era(aux, tx.era), raw, "{name}");
                seen += 1;
            }
        }
    }
    eprintln!("real aux data seen: {seen}");
    assert!(seen > 0, "no real auxiliary data was reached");
}

/// A locally built auxiliary data (no `raw_cbor`) still gets the era's form.
#[test]
fn a_locally_built_auxiliary_data_is_still_encoded_from_its_fields() {
    let tx = decode_transaction(4, &tx_with_aux(4, &[0xa1, 0x01, 0x61, 0x61])).unwrap();
    let mut aux = tx.auxiliary_data.unwrap();
    aux.raw_cbor = None;
    assert_eq!(encode_auxiliary_data(&aux), vec![0xa1, 0x01, 0x61, 0x61]);
}
