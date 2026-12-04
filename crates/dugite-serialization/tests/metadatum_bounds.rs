//! The 64-byte leaf bound of transaction metadata, through `decode_transaction`.
//!
//! Haskell (cardano-ledger `95b369053fd3`), `Metadata.hs:154-185` `decodeMetadatum`: with
//! `checkSizes = dv > natVersion @2`, a `bytes` leaf over 64 bytes (the length after chunks are
//! concatenated) and a `text` leaf over 64 UTF-8 bytes are a decode error. Decoder version 2 is
//! Shelley; Allegra (3) and every later era check.

use dugite_serialization::decode_transaction;

const ALONZO: u16 = 4;
const CONWAY: u16 = 6;
const DIJKSTRA: u16 = 7;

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
    } else if n < 256 {
        vec![0x18, n as u8]
    } else if n < 65536 {
        vec![0x19, (n >> 8) as u8, n as u8]
    } else if n <= u64::from(u32::MAX) {
        let mut v = vec![0x1a];
        v.extend((n as u32).to_be_bytes());
        v
    } else {
        let mut v = vec![0x1b];
        v.extend(n.to_be_bytes());
        v
    }
}

/// What a case varies.
struct Case {
    era: u16,
    tx_index: u64,
    /// The raw CBOR of the certificate array (key 4), or none.
    certs: Option<Vec<u8>>,
    vkey: Vec<u8>,
    signature: Vec<u8>,
    bootstrap: Option<[Vec<u8>; 4]>,
    /// Extra body entries: (key, raw CBOR value).
    extra: Vec<(u8, Vec<u8>)>,
    /// Extra witness-set entries: (key, raw CBOR value).
    ws_extra: Vec<(u8, Vec<u8>)>,
    /// A replacement for the single output (`[address, coin]`), raw CBOR.
    output: Option<Vec<u8>>,
    /// The auxiliary data (the transaction's last element), raw CBOR.
    aux: Option<Vec<u8>>,
}

impl Case {
    fn new(era: u16) -> Self {
        Case {
            era,
            tx_index: 0,
            certs: None,
            vkey: vec![0x41; 32],
            signature: vec![0x42; 64],
            bootstrap: None,
            extra: Vec::new(),
            ws_extra: Vec::new(),
            output: None,
            aux: None,
        }
    }

    fn cbor(&self) -> Vec<u8> {
        let mut body = vec![0u8];
        let mut entries = 0u8;
        // 0: inputs [[txid, index]]
        body.extend([0x00, 0x81, 0x82]);
        body.extend(bytes(&[0x01; 32]));
        body.extend(uint(self.tx_index));
        entries += 1;
        // 1: outputs [[address, coin]]
        let mut addr = vec![0x61];
        addr.extend([0x11u8; 28]);
        body.push(0x01);
        if let Some(o) = &self.output {
            body.push(0x81);
            body.extend(o);
        } else {
            body.extend([0x81, 0x82]);
            body.extend(bytes(&addr));
            body.extend(uint(3_000_000));
        }
        entries += 1;
        // 2: fee
        body.push(0x02);
        body.extend(uint(200_000));
        entries += 1;
        if self.era <= 3 {
            body.push(0x03);
            body.extend(uint(1_000_000));
            entries += 1;
        }
        if let Some(c) = &self.certs {
            body.push(0x04);
            body.extend(c);
            entries += 1;
        }
        for (k, v) in &self.extra {
            body.extend(uint(u64::from(*k)));
            body.extend(v);
            entries += 1;
        }
        body[0] = 0xa0 | entries;

        let mut ws = vec![0xa1, 0x00, 0x81, 0x82];
        ws.extend(bytes(&self.vkey));
        ws.extend(bytes(&self.signature));
        if let Some([vk, sig, cc, attrs]) = &self.bootstrap {
            ws[0] = 0xa2;
            ws.extend([0x02, 0x81, 0x84]);
            ws.extend(bytes(vk));
            ws.extend(bytes(sig));
            ws.extend(bytes(cc));
            ws.extend(bytes(attrs));
        }

        for (k, v) in &self.ws_extra {
            ws[0] += 1;
            ws.extend(uint(u64::from(*k)));
            ws.extend(v);
        }

        let mut tx = Vec::new();
        if self.era == DIJKSTRA {
            tx.push(0x83);
            tx.extend(body);
            tx.extend(ws);
        } else if self.era >= ALONZO {
            tx.push(0x84);
            tx.extend(body);
            tx.extend(ws);
            tx.push(0xf5);
        } else {
            tx.push(0x83);
            tx.extend(body);
            tx.extend(ws);
        }
        match &self.aux {
            Some(a) => tx.extend(a),
            None => tx.push(0xf6),
        }
        tx
    }

    fn decode(&self) -> Result<(), String> {
        decode_transaction(self.era, &self.cbor())
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

const SHELLEY: u16 = 1;
const ALLEGRA: u16 = 2;

fn text(content: &str) -> Vec<u8> {
    let mut v = head(3, content.len());
    v.extend_from_slice(content.as_bytes());
    v
}

/// `{0: leaf}` as the transaction's auxiliary data (a plain metadata map).
fn metadata(leaf: Vec<u8>) -> Vec<u8> {
    let mut m = vec![0xa1, 0x00];
    m.extend(leaf);
    m
}

/// A leaf inside a list inside a map inside a list.
fn nested(leaf: Vec<u8>) -> Vec<u8> {
    let mut v = vec![0x81, 0xa1, 0x01, 0x81];
    v.extend(leaf);
    v
}

fn chunked_bytes(parts: &[&[u8]]) -> Vec<u8> {
    let mut v = vec![0x5f];
    for p in parts {
        v.extend(bytes(p));
    }
    v.push(0xff);
    v
}

fn case(era: u16, leaf: Vec<u8>) -> Case {
    let mut c = Case::new(era);
    c.aux = Some(metadata(leaf));
    c
}

/// Allegra, Mary, Alonzo, Babbage, Conway, Dijkstra.
const CHECKED: [u16; 6] = [ALLEGRA, 3, ALONZO, 5, CONWAY, DIJKSTRA];

#[test]
fn a_metadatum_leaf_of_64_bytes_is_accepted_and_65_is_refused_from_allegra() {
    for era in CHECKED {
        case(era, bytes(&[7u8; 64]))
            .decode()
            .unwrap_or_else(|e| panic!("era {era}: 64 bytes: {e}"));
        case(era, text(&"a".repeat(64)))
            .decode()
            .unwrap_or_else(|e| panic!("era {era}: 64-byte text: {e}"));
        for (what, leaf) in [
            ("bytes", bytes(&[7u8; 65])),
            ("text", text(&"a".repeat(65))),
            // the length of the concatenation, not per chunk
            ("chunked bytes", chunked_bytes(&[&[1u8; 40], &[2u8; 25]])),
            ("nested bytes", nested(bytes(&[7u8; 65]))),
            ("nested text", nested(text(&"a".repeat(65)))),
            // lengthWord8: 33 two-byte characters are 66 bytes
            ("multibyte text", text(&"\u{e9}".repeat(33))),
        ] {
            let err = case(era, leaf).decode().expect_err(&format!(
                "era {era}: a {what} leaf over 64 bytes must be refused"
            ));
            assert!(err.contains(".size (0..64)"), "era {era} {what}: {err}");
        }
    }
}

/// Decoder version 2 (Shelley) does not check.
#[test]
fn shelley_accepts_oversized_metadata_leaves() {
    for leaf in [
        bytes(&[7u8; 100]),
        text(&"a".repeat(100)),
        nested(bytes(&[7u8; 65])),
    ] {
        case(SHELLEY, leaf)
            .decode()
            .unwrap_or_else(|e| panic!("Shelley: an oversized leaf is accepted: {e}"));
    }
}
