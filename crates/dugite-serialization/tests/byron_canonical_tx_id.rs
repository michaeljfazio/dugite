//! The Byron UTxO tx id is the hash of the CANONICAL re-encoding of the decoded
//! `Tx`, not of the bytes the block carries.
//!
//! cardano-ledger rev 95b369053fd3, `eras/byron/ledger/impl/src/Cardano/Chain/`:
//! `UTxO/UTxO.hs` L176-188 (`txOutputUTxO`: `txId = serializeCborHash`), and
//! `Block/Validation.hs`/`UTxO/Validation.hs` L360-404 (`updateUTxOTx` unions
//! `txOutputUTxO tx`); `eras/byron/crypto/.../Hashing.hs` L212-213, L264-265
//! (`serializeCborHash = abstractHash`, `serialize byronProtVer`). The
//! encoders are `UTxO/Tx.hs` L102-108, L164-169, L204-206.
//!
//! What still hashes the ORIGINAL bytes (and so stays on `raw_body_cbor`):
//! `recoverSigData = hashDecoded atx` (`TxWitness.hs` L136-140), the body
//! proof's Merkle leaves (`TxProof.hs` L99-104), the fee size, and the
//! consensus layer's `byronIdTx = hashDecoded . aTaTx`.
//!
//! Positive control: every real mainnet transaction of the corpus (provenance in
//! the README beside it) has an id equal to the hash of its own bytes, which
//! is what makes the canonical re-encoding safe to hash. Negative tests write
//! one canonical transaction several non-canonical ways that Haskell's decoders
//! accept (`decodeListLen`, `decodeWord*`, `decodeBytes` take any head width),
//! and require the id Haskell computes.

use dugite_primitives::hash::blake2b_256;
use dugite_serialization::{decode_block, decode_transaction};

const MAINNET: &str =
    "82d818582183581cba970ad36654d8dd8f74274b733452ddeab9a62a397746be3c42ccdda0001a9026da5b";
const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/byron_blocks");

fn bstr(b: &[u8]) -> Vec<u8> {
    let mut out = if b.len() < 24 {
        vec![0x40 | b.len() as u8]
    } else {
        vec![0x58, b.len() as u8]
    };
    out.extend_from_slice(b);
    out
}

/// The pieces of one transaction, each overridable with a non-canonical form.
struct Parts {
    tx_head: Vec<u8>,
    txin_head: Vec<u8>,
    inner_head: Vec<u8>,
    txid: Vec<u8>,
    ix: Vec<u8>,
    address: Vec<u8>,
    lovelace: Vec<u8>,
    attributes: Vec<u8>,
}

impl Parts {
    fn canonical() -> Self {
        Parts {
            tx_head: vec![0x83],
            txin_head: vec![0x82],
            inner_head: vec![0x82],
            txid: bstr(&[0x11; 32]),
            ix: vec![0x00],
            address: hex::decode(MAINNET).unwrap(),
            lovelace: vec![0x1a, 0x00, 0x0f, 0x42, 0x40],
            attributes: vec![0xa0],
        }
    }

    /// `Tx` bytes: indefinite input and output lists, empty attributes.
    fn tx(&self) -> Vec<u8> {
        let mut inner = self.inner_head.clone();
        inner.extend(&self.txid);
        inner.extend(&self.ix);
        let mut tx = self.tx_head.clone();
        tx.push(0x9f);
        tx.extend(&self.txin_head);
        tx.extend([0x00, 0xd8, 0x18]);
        tx.extend(bstr(&inner));
        tx.extend([0xff, 0x9f, 0x82]);
        tx.extend(&self.address);
        tx.extend(&self.lovelace);
        tx.push(0xff);
        tx.extend(&self.attributes);
        tx
    }
}

/// `tag(30, bstr([tx, []]))`, the standalone form the tx-submission path decodes.
fn standalone(tx: &[u8]) -> Vec<u8> {
    let mut payload = vec![0x82];
    payload.extend_from_slice(tx);
    payload.push(0x80);
    let mut out = vec![0xd8, 0x1e];
    out.extend(bstr(&payload));
    out
}

fn id_of(tx: &[u8]) -> [u8; 32] {
    let decoded = decode_transaction(0, &standalone(tx)).expect("decodes");
    assert_eq!(
        decoded.raw_body_cbor.as_deref(),
        Some(tx),
        "the original bytes stay on the transaction (signing data, proof, size)"
    );
    *decoded.hash.as_bytes()
}

#[test]
fn a_canonical_transaction_has_the_hash_of_its_bytes() {
    let tx = Parts::canonical().tx();
    assert_eq!(id_of(&tx), *blake2b_256(&tx).as_bytes());
}

#[test]
fn a_non_canonical_transaction_has_the_canonical_ones_id() {
    let canonical = Parts::canonical().tx();
    let expected = *blake2b_256(&canonical).as_bytes();
    type Edit = fn(&mut Parts);
    let cases: [(&str, Edit); 7] = [
        ("Tx head 98 03", |p| p.tx_head = vec![0x98, 0x03]),
        ("lovelace 1b 00..", |p| {
            p.lovelace = vec![0x1b, 0, 0, 0, 0, 0x00, 0x0f, 0x42, 0x40]
        }),
        ("TxIn array head 98 02", |p| p.txin_head = vec![0x98, 0x02]),
        ("TxIn inner array head 98 02", |p| {
            p.inner_head = vec![0x98, 0x02]
        }),
        ("ix as 19 00 00", |p| p.ix = vec![0x19, 0x00, 0x00]),
        ("txid byte-string head 59 00 20", |p| {
            let mut t = vec![0x59, 0x00, 0x20];
            t.extend([0x11; 32]);
            p.txid = t;
        }),
        ("wide address head and wide lovelace together", |p| {
            p.address.splice(0..1, [0x98, 0x02]);
            p.lovelace = vec![0x1b, 0, 0, 0, 0, 0x00, 0x0f, 0x42, 0x40];
        }),
    ];
    for (name, edit) in cases {
        let mut parts = Parts::canonical();
        edit(&mut parts);
        let tx = parts.tx();
        assert_ne!(tx, canonical, "{name}: really non-canonical");
        assert_eq!(id_of(&tx), expected, "{name}");
        assert_ne!(
            id_of(&tx),
            *blake2b_256(&tx).as_bytes(),
            "{name}: and not the hash of the bytes"
        );
    }
}

#[test]
fn every_real_mainnet_tx_id_is_the_hash_of_its_own_bytes() {
    let mut files = vec![];
    let text = std::fs::read_to_string(format!("{FIXTURES}/mainnet_tx_blocks.txt")).unwrap();
    for line in text.lines() {
        files.push(hex::decode(line.split_once(' ').unwrap().1).unwrap());
    }
    for n in [2, 4, 5, 6] {
        let t = std::fs::read_to_string(format!("{FIXTURES}/pallas_byron{n}.hex")).unwrap();
        files.push(hex::decode(t.trim()).unwrap());
    }
    let mut txs = 0;
    for wire in files {
        let block = decode_block(&wire).unwrap();
        for tx in &block.transactions {
            let raw = tx.raw_body_cbor.as_ref().unwrap();
            assert_eq!(tx.hash, blake2b_256(raw), "{}", tx.hash.to_hex());
            txs += 1;
        }
    }
    assert!(txs >= 140, "{txs} transactions");
}

/// `decodeMapSkel`: keys strictly increasing, so a repeated or descending key is
/// a decode failure, and a non-empty attribute map is part of the id.
#[test]
fn transaction_attributes_are_a_strictly_increasing_definite_map() {
    let mut parts = Parts::canonical();
    parts.attributes = vec![0xa1, 0x01, 0x41, 0xaa];
    let tx = parts.tx();
    assert_eq!(id_of(&tx), *blake2b_256(&tx).as_bytes());
    // The same attributes with wide heads (`b8 01` map, `18 01` key, `58 01` bytes).
    let mut wide = Parts::canonical();
    wide.attributes = vec![0xb8, 0x01, 0x18, 0x01, 0x58, 0x01, 0xaa];
    assert_eq!(id_of(&wide.tx()), *blake2b_256(&tx).as_bytes());
    for bad in [
        vec![0xa2, 0x01, 0x41, 0xaa, 0x01, 0x41, 0xbb], // repeated key
        vec![0xa2, 0x02, 0x41, 0xaa, 0x01, 0x41, 0xbb], // descending
        vec![0xbf, 0x01, 0x41, 0xaa, 0xff],             // indefinite map
        vec![0xa1, 0x01, 0x5f, 0x41, 0xaa, 0xff],       // chunked byte-string value
    ] {
        let mut parts = Parts::canonical();
        parts.attributes = bad.clone();
        assert!(
            decode_transaction(0, &standalone(&parts.tx())).is_err(),
            "{bad:02x?}"
        );
    }
}
