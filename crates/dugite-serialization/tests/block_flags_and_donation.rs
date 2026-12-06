//! Two Conway-family block/transaction rules.
//!
//! 1. `IsValid` flags of a block. cardano-ledger `95b369053fd3`,
//!    `Alonzo/BlockBody/Internal.hs` L225-260: `invalid_transactions` is a plain `decodeList`
//!    checked only for range; the per-transaction flags are `alignedValidFlags` (L282-290), a
//!    recursion over the list, zipped with the bodies. A repeated or unsorted list is
//!    ACCEPTED by cardano-node and gets the flags that recursion yields (`[0, 0]` over two
//!    transactions flags both, `[1, 0]` flags only the second), not those of set membership
//!    (`[0, 0]` -> only tx 0, `[1, 0]` -> both) that dugite computed.
//! 2. Treasury donation (body key 22): `decodePositiveCoin` (`Conway/TxBody.hs` L257-260,
//!    `Dijkstra/TxBody.hs` L437, `Coin.hs` L226-231) refuses zero.

use dugite_serialization::{decode_block, decode_block_minimal, decode_transaction};

fn load_vector(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/test_vectors/{}.hex",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap()
}

fn body() -> Vec<u8> {
    vec![0xa3, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00]
}

/// A block of the vector's era with two transactions and the given invalid-index list.
fn block(vector: &str, invalid: &[u8]) -> Vec<u8> {
    let full = load_vector(vector);
    let mut d = minicbor::Decoder::new(&full);
    d.array().unwrap();
    let era = d.u64().unwrap();
    d.array().unwrap();
    let hs = d.position();
    d.skip().unwrap();
    let mut blk = vec![0x82, era as u8, 0x85];
    blk.extend_from_slice(&full[hs..d.position()]);
    blk.push(0x82);
    blk.extend(body());
    blk.extend(body());
    blk.extend([0x82, 0xa0, 0xa0]);
    blk.push(0xa0);
    blk.extend_from_slice(invalid);
    blk
}

#[test]
fn is_valid_flags_follow_aligned_valid_flags() {
    // (invalid list bytes, expected is_valid of tx 0 and tx 1)
    let cases: [(&[u8], [bool; 2]); 6] = [
        (&[0x80], [true, true]),
        (&[0x81, 0x01], [true, false]),
        (&[0x82, 0x00, 0x01], [false, false]),
        (&[0x82, 0x00, 0x00], [false, false]), // set membership said [false, true]
        (&[0x82, 0x01, 0x00], [true, false]),  // set membership said [false, false]
        (&[0x82, 0x01, 0x01], [true, false]),
    ];
    for vector in ["alonzo", "babbage", "conway"] {
        for (list, expected) in cases {
            let blk = block(vector, list);
            for (path, r) in [
                ("decode_block", decode_block(&blk)),
                ("decode_block_minimal", decode_block_minimal(&blk)),
            ] {
                let b = r.unwrap_or_else(|e| panic!("{vector} {list:02x?} {path}: {e}"));
                let got = [b.transactions[0].is_valid, b.transactions[1].is_valid];
                assert_eq!(got, expected, "{vector} {list:02x?} {path}");
            }
        }
    }
}

#[test]
fn an_out_of_range_invalid_index_is_still_refused() {
    for vector in ["alonzo", "babbage", "conway"] {
        assert!(
            decode_block(&block(vector, &[0x81, 0x02])).is_err(),
            "{vector}"
        );
    }
}

fn tx_with_donation(donation: Option<u8>) -> Vec<u8> {
    let mut b = vec![0xa4, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x03, 0x00];
    if let Some(d) = donation {
        b[0] = 0xa5;
        b.extend([0x16, d]);
    }
    let mut t = vec![0x84];
    t.extend(b);
    t.extend([0xa0, 0xf5, 0xf6]);
    t
}

#[test]
fn a_zero_treasury_donation_is_refused() {
    assert!(decode_transaction(6, &tx_with_donation(None)).is_ok());
    assert!(decode_transaction(6, &tx_with_donation(Some(1))).is_ok());
    let err = decode_transaction(6, &tx_with_donation(Some(0))).unwrap_err();
    assert!(
        err.to_string().contains("Expected a positive Coin"),
        "{err}"
    );
    // Dijkstra: `[body, witnesses, aux]`
    let dijkstra = |d: u8| {
        let mut t = vec![
            0x83, 0xa5, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x03, 0x00, 0x16, d,
        ];
        t.extend([0xa0, 0xf6]);
        t
    };
    assert!(decode_transaction(7, &dijkstra(1)).is_ok());
    assert!(decode_transaction(7, &dijkstra(0)).is_err());
}
