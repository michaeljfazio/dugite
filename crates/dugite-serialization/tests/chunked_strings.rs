//! Chunked (indefinite-length) byte and text strings in a Dijkstra transaction.
//!
//! Haskell's `decodeBytes` and `decodeString` accept `0x5f <chunk>* 0xff` / `0x7f <chunk>* 0xff`
//! from decoder version 12, concatenating the chunks, and refuse them below it
//! (`Cardano.Ledger.Binary.Decoding.Decoder`: `ifDecoderVersionAtLeast (natVersion @12)
//! decodeBytesDefOrIndef decodeBytesDefinite`, the same shape for `decodeString`). Every hash,
//! `Url` and `DnsName` decoder goes through them. These tests drive the public transaction
//! decoder, the consumer the block path uses, with the same transaction written definite and
//! chunked.

use dugite_primitives::hash::blake2b_256;
use dugite_primitives::transaction::{Certificate, Relay, ScriptRef, Transaction};
use dugite_serialization::decode_transaction;

const DIJKSTRA: u16 = 7;
const CONWAY: u16 = 6;

/// A byte or text string of `major` (2 or 3): one definite string, or, when `chunked`, the
/// content split into 3-byte chunks inside an indefinite string.
fn string(major: u8, content: &[u8], chunked: bool) -> Vec<u8> {
    fn head(major: u8, n: usize) -> Vec<u8> {
        if n < 24 {
            vec![major << 5 | n as u8]
        } else {
            vec![major << 5 | 24, n as u8]
        }
    }
    if !chunked {
        let mut v = head(major, content.len());
        v.extend_from_slice(content);
        return v;
    }
    let mut v = vec![major << 5 | 31];
    for chunk in content.chunks(3) {
        v.extend(head(major, chunk.len()));
        v.extend_from_slice(chunk);
    }
    v.push(0xff);
    v
}

fn bytes(content: &[u8], chunked: bool) -> Vec<u8> {
    string(2, content, chunked)
}

fn text(content: &str, chunked: bool) -> Vec<u8> {
    string(3, content.as_bytes(), chunked)
}

/// The transaction body: a chunked tx id in the input, a chunked auxiliary data hash, a DRep
/// registration with a chunked anchor, a pool registration with a chunked relay name, chunked
/// pool metadata and chunked key hashes, and an output carrying a script reference whose
/// `#6.24` payload is itself chunked and holds a chunked key hash.
fn body(chunked: bool) -> Vec<u8> {
    let h28 = |b: u8| bytes(&[b; 28], chunked);
    let h32 = |b: u8| bytes(&[b; 32], chunked);

    let mut b = vec![0xa5];
    // 0: inputs [[txid, 0]]
    b.extend([0x00, 0x81, 0x82]);
    b.extend(h32(0x01));
    b.push(0x00);
    // 1: outputs [{0: addr, 1: 3 ADA, 3: script_ref}]
    let mut native = vec![0x82, 0x00, 0x82, 0x00];
    native.extend(h28(0x44));
    let mut script = vec![0x82, 0x00];
    script.extend_from_slice(&native[2..]);
    let mut out = vec![0xa3, 0x00, 0x58, 29, 0x61];
    out.extend([0x11u8; 28]);
    out.extend([0x01, 0x1a, 0x00, 0x2d, 0xc6, 0xc0, 0x03, 0xd8, 0x18]);
    out.extend(bytes(&script, chunked));
    b.extend([0x01, 0x81]);
    b.extend(out);
    // 2: fee
    b.extend([0x02, 0x1a, 0x00, 0x03, 0x0d, 0x40]);
    // 4: certificates
    b.extend([0x04, 0x82]);
    // [16, [0, keyhash], deposit, [url, hash]]
    b.extend([0x84, 0x10, 0x82, 0x00]);
    b.extend(h28(0x22));
    b.extend([0x1a, 0x00, 0x07, 0xa1, 0x20, 0x82]);
    b.extend(text("https://example.org/drep.json", chunked));
    b.extend(h32(0x33));
    // [3, operator, vrf, pledge, cost, margin, reward account, owners, relays, metadata]
    b.extend([0x8a, 0x03]);
    b.extend(h28(0x55));
    b.extend(h32(0x66));
    b.extend([
        0x00, 0x1a, 0x00, 0x0a, 0x2c, 0x2a, 0xd8, 0x1e, 0x82, 0x01, 0x0a,
    ]);
    let mut reward = vec![0xe1];
    reward.extend([0x77u8; 28]);
    b.extend(bytes(&reward, chunked));
    b.push(0x81);
    b.extend(h28(0x88));
    // relays: [[2, "relay.example.org"]]
    b.extend([0x81, 0x82, 0x02]);
    b.extend(text("relay.example.org", chunked));
    // metadata: [url, hash]
    b.push(0x82);
    b.extend(text("https://example.org/pool.json", chunked));
    b.extend(h32(0x99));
    // 7: auxiliary data hash
    b.extend([0x07]);
    b.extend(h32(0xaa));
    b
}

fn dijkstra_tx(body: &[u8]) -> Vec<u8> {
    // Dijkstra: `[body, witness set, auxiliary data]`, no `is_valid`.
    let mut tx = vec![0x83];
    tx.extend_from_slice(body);
    tx.extend([0xa0, 0xf6]);
    tx
}

fn conway_tx(body: &[u8]) -> Vec<u8> {
    let mut tx = vec![0x84];
    tx.extend_from_slice(body);
    tx.extend([0xa0, 0xf5, 0xf6]);
    tx
}

fn decoded(era: u16, chunked: bool) -> Result<(Transaction, Vec<u8>), String> {
    let body = body(chunked);
    let tx = if era == DIJKSTRA {
        dijkstra_tx(&body)
    } else {
        conway_tx(&body)
    };
    decode_transaction(era, &tx)
        .map(|t| (t, body))
        .map_err(|e| e.to_string())
}

#[test]
fn dijkstra_chunked_hashes_urls_and_names_decode_to_the_definite_value() {
    let (plain, plain_body) = decoded(DIJKSTRA, false).expect("definite form decodes");
    let (chunk, chunk_body) = decoded(DIJKSTRA, true).expect("chunked form decodes at Dijkstra");

    assert_eq!(plain.body.inputs, chunk.body.inputs);
    assert_eq!(plain.body.certificates, chunk.body.certificates);
    assert_eq!(
        plain.body.auxiliary_data_hash,
        chunk.body.auxiliary_data_hash
    );
    assert_eq!(plain.body.fee, chunk.body.fee);

    // The values are the concatenated chunks, not the first chunk or an empty string.
    let Certificate::RegDRep { anchor, .. } = &chunk.body.certificates[0] else {
        panic!(
            "expected a DRep registration, got {:?}",
            chunk.body.certificates[0]
        );
    };
    assert_eq!(
        anchor.as_ref().unwrap().url,
        "https://example.org/drep.json"
    );
    assert_eq!(anchor.as_ref().unwrap().data_hash.as_bytes(), &[0x33; 32]);
    let Certificate::PoolRegistration(pool) = &chunk.body.certificates[1] else {
        panic!("expected a pool registration");
    };
    assert_eq!(
        pool.relays,
        vec![Relay::MultiHostName {
            dns_name: "relay.example.org".into()
        }]
    );
    assert_eq!(
        pool.pool_metadata.as_ref().unwrap().url,
        "https://example.org/pool.json"
    );
    assert_eq!(chunk.body.inputs[0].transaction_id.as_bytes(), &[0x01; 32]);
    let Some(ScriptRef::NativeScript { .. }) = &chunk.body.outputs[0].script_ref else {
        panic!("expected a native script reference");
    };

    // The transaction id is over the ORIGINAL body bytes: the chunked body hashes to its own
    // bytes, never to the definite twin's, and a decoder that re-encoded would get this wrong.
    assert_eq!(chunk.hash, blake2b_256(&chunk_body));
    assert_eq!(plain.hash, blake2b_256(&plain_body));
    assert_ne!(chunk.hash, plain.hash);
}

#[test]
fn conway_still_refuses_every_chunked_string() {
    // Below decoder version 12 `decodeBytes` / `decodeString` are the plain cborg decoders.
    assert!(
        decoded(CONWAY, false).is_ok(),
        "the definite twin decodes at Conway"
    );
    let err = decoded(CONWAY, true).expect_err("Conway refuses a chunked string");
    assert!(err.contains("indefinite"), "{err}");
}

#[test]
fn dijkstra_refuses_a_chunk_that_is_not_a_definite_string_of_the_same_kind() {
    // `decodeBytesIndefLen` reads each chunk with `decodeBytesDefinite`: a nested indefinite
    // chunk, or a text chunk inside a byte string, is an error even at version 12.
    let mut b = body(false);
    let pos = b.windows(3).position(|w| w == [0x82, 0x58, 0x20]).unwrap();
    let mut nested = vec![0x82, 0x5f, 0x5f, 0x41, 0x01, 0xff, 0xff];
    nested.extend([0x00]);
    b.splice(pos..pos + 3 + 32 + 1, nested);
    assert!(decode_transaction(DIJKSTRA, &dijkstra_tx(&b)).is_err());

    let mut b = body(false);
    let mut mixed = vec![0x82, 0x5f, 0x61, b'x', 0xff, 0x00];
    let pos = b.windows(3).position(|w| w == [0x82, 0x58, 0x20]).unwrap();
    b.splice(pos..pos + 3 + 32 + 1, mixed.drain(..));
    assert!(decode_transaction(DIJKSTRA, &dijkstra_tx(&b)).is_err());
}

#[test]
fn dijkstra_checks_the_hash_length_after_concatenation() {
    // 27 bytes in chunks is still not a 28-byte hash; 28 bytes split unevenly is one.
    let mut b = body(false);
    let target = bytes(&[0x22; 28], false);
    let pos = b.windows(target.len()).position(|w| w == target).unwrap();
    b.splice(pos..pos + target.len(), bytes(&[0x22; 27], true));
    assert!(decode_transaction(DIJKSTRA, &dijkstra_tx(&b)).is_err());

    let mut b = body(false);
    let mut uneven = vec![0x5f, 0x41, 0x22, 0x58, 27];
    uneven.extend([0x22u8; 27]);
    uneven.push(0xff);
    b.splice(pos..pos + target.len(), uneven);
    let tx = decode_transaction(DIJKSTRA, &dijkstra_tx(&b)).expect("28 bytes in two chunks");
    assert_eq!(tx.body.certificates.len(), 2);
}
