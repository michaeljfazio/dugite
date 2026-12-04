//! The 64-byte metadatum leaf bound through `decode_block`, per era.
//!
//! Haskell (cardano-ledger `95b369053fd3`), `Metadata.hs:154-185`: `checkSizes = dv > natVersion
//! @2`. A block decodes at its era's `eraProtVerLow`: Shelley 2 (no check), Allegra 3, Mary 4,
//! Alonzo 5, Babbage 7, Conway 9, Dijkstra 12 (checked). Allegra and Mary blocks go through
//! `decode_alonzo_family_block` (`Reader::for_era`), Shelley blocks through `decode_shelley_block`.

use dugite_serialization::decode_block;

fn head(major: u8, n: usize) -> Vec<u8> {
    if n < 24 {
        vec![major << 5 | n as u8]
    } else if n < 256 {
        vec![major << 5 | 24, n as u8]
    } else {
        vec![major << 5 | 25, (n >> 8) as u8, n as u8]
    }
}

fn bytes(content: &[u8]) -> Vec<u8> {
    let mut v = head(2, content.len());
    v.extend_from_slice(content);
    v
}

fn uint(n: u64) -> Vec<u8> {
    if n < 24 {
        vec![n as u8]
    } else {
        let mut v = vec![0x1b];
        v.extend(n.to_be_bytes());
        v
    }
}

/// A block of the Shelley family (`era_tag` 2 Shelley, 3 Allegra, 4 Mary) with one transaction
/// and `leaf` as the metadatum of that transaction's auxiliary data.
fn block(era_tag: u8, leaf: Vec<u8>) -> Vec<u8> {
    let cert = |out: u8, proof: u8| {
        let mut c = vec![0x82];
        c.extend(bytes(&[out; 64]));
        c.extend(bytes(&[proof; 80]));
        c
    };
    let mut hb = vec![0x8f];
    hb.extend(uint(1)); // block number
    hb.extend(uint(10)); // slot
    hb.push(0xf6); // prev hash: genesis
    hb.extend(bytes(&[0x21; 32])); // issuer vkey
    hb.extend(bytes(&[0x22; 32])); // vrf vkey
    hb.extend(cert(0x23, 0x24)); // nonce vrf
    hb.extend(cert(0x25, 0x26)); // leader vrf
    hb.extend(uint(100)); // body size
    hb.extend(bytes(&[0x27; 32])); // body hash
    hb.extend(bytes(&[0x28; 32])); // opcert hot vkey
    hb.extend(uint(0));
    hb.extend(uint(0));
    hb.extend(bytes(&[0x29; 64])); // opcert sigma
    hb.extend(uint(2)); // protocol major
    hb.extend(uint(0)); // protocol minor

    let mut addr = vec![0x61];
    addr.extend([0x11u8; 28]);
    // {0: [[txid, 0]], 1: [[addr, coin]], 2: fee, 3: ttl}
    let mut body = vec![0xa4, 0x00, 0x81, 0x82];
    body.extend(bytes(&[0x01; 32]));
    body.push(0x00);
    body.extend([0x01, 0x81, 0x82]);
    body.extend(bytes(&addr));
    body.extend(uint(3_000_000));
    body.push(0x02);
    body.extend(uint(200_000));
    body.push(0x03);
    body.extend(uint(1_000_000));

    let mut b = vec![0x84, 0x82];
    b.extend(hb);
    b.extend(bytes(&[0x2a; 448])); // KES signature
    b.push(0x81);
    b.extend(body);
    b.extend([0x81, 0xa0]); // one empty witness set
    b.extend([0xa1, 0x00, 0xa1, 0x00]); // aux data {0: {0: leaf}}
    b.extend(leaf);

    let mut env = vec![0x82, era_tag];
    env.extend(b);
    env
}

const SHELLEY: u8 = 2;
const ALLEGRA: u8 = 3;
const MARY: u8 = 4;

#[test]
fn the_fixture_block_decodes_in_each_era() {
    for (name, tag) in [("Shelley", SHELLEY), ("Allegra", ALLEGRA), ("Mary", MARY)] {
        decode_block(&block(tag, bytes(&[7u8; 8])))
            .unwrap_or_else(|e| panic!("{name}: fixture block: {e}"));
    }
}

#[test]
fn allegra_and_mary_blocks_refuse_a_65_byte_leaf_and_accept_64() {
    for (name, tag) in [("Allegra", ALLEGRA), ("Mary", MARY)] {
        decode_block(&block(tag, bytes(&[7u8; 64])))
            .unwrap_or_else(|e| panic!("{name}: a 64-byte leaf: {e}"));
        let err = decode_block(&block(tag, bytes(&[7u8; 65])))
            .expect_err(&format!("{name}: a 65-byte leaf must be refused"))
            .to_string();
        assert!(err.contains(".size (0..64)"), "{name}: {err}");
    }
}

#[test]
fn a_shelley_block_accepts_a_100_byte_leaf() {
    decode_block(&block(SHELLEY, bytes(&[7u8; 100]))).unwrap_or_else(|e| {
        panic!("Shelley: a 100-byte leaf is accepted (decoder version 2): {e}")
    });
}
