//! A standalone Byron transaction is `tag(30, bstr(cbor [tx, witnesses]))`. The
//! nested payload is decoded with `decodeFull`, so a byte left after the
//! `[tx, witnesses]` array inside the byte string is a decode failure, as a
//! byte after the outer item already is (`decodeFull` of the whole payload).
//!
//! Positive controls: the same payload, and every real mainnet transaction of
//! the corpus re-wrapped in this envelope, decode.

use dugite_serialization::{decode_block, decode_transaction};

const MAINNET: &str =
    "82d818582183581cba970ad36654d8dd8f74274b733452ddeab9a62a397746be3c42ccdda0001a9026da5b";
const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/byron_blocks");

fn bstr(b: &[u8]) -> Vec<u8> {
    let mut out = match b.len() {
        n if n < 24 => vec![0x40 | n as u8],
        n if n < 256 => vec![0x58, n as u8],
        n => vec![0x59, (n >> 8) as u8, n as u8],
    };
    out.extend_from_slice(b);
    out
}

/// `tag(30, bstr(payload))`.
fn envelope(payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0xd8, 0x1e];
    out.extend(bstr(payload));
    out
}

fn small_tx() -> Vec<u8> {
    let mut inner = vec![0x82, 0x58, 0x20];
    inner.extend([0x11; 32]);
    inner.push(0x00);
    let mut tx = vec![0x83, 0x9f, 0x82, 0x00, 0xd8, 0x18];
    tx.extend(bstr(&inner));
    tx.extend([0xff, 0x9f, 0x82]);
    tx.extend(hex::decode(MAINNET).unwrap());
    tx.extend([0x1a, 0x00, 0x0f, 0x42, 0x40]);
    tx.extend([0xff, 0xa0]);
    tx
}

#[test]
fn a_leftover_byte_inside_the_inner_payload_is_refused() {
    let mut payload = vec![0x82];
    payload.extend(small_tx());
    payload.push(0x80); // no witnesses
    decode_transaction(0, &envelope(&payload)).expect("the exact payload decodes");

    let mut leftover = payload.clone();
    leftover.push(0x00);
    let err = decode_transaction(0, &envelope(&leftover)).expect_err("a byte after [tx, wits]");
    assert!(
        err.to_string().contains("byron transaction payload"),
        "{err}"
    );
}

#[test]
fn every_real_mainnet_tx_decodes_in_the_standalone_envelope() {
    let text = std::fs::read_to_string(format!("{FIXTURES}/mainnet_tx_blocks.txt")).unwrap();
    let mut n = 0;
    for line in text.lines() {
        let wire = hex::decode(line.split_once(' ').unwrap().1).unwrap();
        for tx in decode_block(&wire).unwrap().transactions {
            // `[tx, witnesses]` exactly as it sits in the block: array head + Tx + witnesses
            let mut payload = vec![0x82];
            payload.extend(tx.raw_body_cbor.as_ref().unwrap());
            payload.extend(tx.raw_witness_cbor.as_ref().unwrap());
            let decoded = decode_transaction(0, &envelope(&payload)).expect("a real tx decodes");
            assert_eq!(decoded.hash, tx.hash);
            let mut bad = payload.clone();
            bad.push(0x00);
            assert!(decode_transaction(0, &envelope(&bad)).is_err());
            n += 1;
        }
    }
    assert!(n >= 100, "{n} transactions");
}
