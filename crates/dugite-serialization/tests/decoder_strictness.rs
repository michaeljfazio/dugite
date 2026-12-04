//! Fields the CDDL and the Haskell decoders bound, driven through `decode_transaction`:
//! witness key and signature sizes, the transaction index (`Word16`), the relay port (`Word16`),
//! `Url` / `DnsName` (text only, 128 bytes from decoder version 9 and 64 below it).
//!
//! Haskell (cardano-ledger `95b369053fd3`): `decodeFixedSized = rawDecodeFixedSized =<<
//! decodeBytes` (`Decoder.hs:365-366`) for `VKey` / `SignedDSIGN`; `TxIx` and `Port` are
//! `Word16` newtypes (`BaseTypes.hs:925-928`, `:700-702`) read with cborg's range-checked
//! `decodeWord16`; `Url` / `DnsName` are `textDecCBOR 128` from version 9 and `textDecCBOR 64`
//! below it (`BaseTypes.hs:679-697`), where `Text` is `decodeString`.

use dugite_serialization::decode_transaction;

const SHELLEY: u16 = 1;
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

fn text(content: &str) -> Vec<u8> {
    let mut v = head(3, content.len());
    v.extend_from_slice(content.as_bytes());
    v
}

fn uint(n: u64) -> Vec<u8> {
    if n < 24 {
        vec![n as u8]
    } else if n < 256 {
        vec![0x18, n as u8]
    } else if n < 65536 {
        vec![0x19, (n >> 8) as u8, n as u8]
    } else {
        let mut v = vec![0x1a];
        v.extend((n as u32).to_be_bytes());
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
        body.extend([0x81, 0x82]);
        body.extend(bytes(&addr));
        body.extend(uint(3_000_000));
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
        tx.push(0xf6);
        tx
    }

    fn decode(&self) -> Result<(), String> {
        decode_transaction(self.era, &self.cbor())
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

const ALL_ERAS: [u16; 7] = [SHELLEY, 2, 3, ALONZO, 5, CONWAY, DIJKSTRA];

#[test]
fn the_unmodified_case_decodes_in_every_era() {
    for era in ALL_ERAS {
        Case::new(era)
            .decode()
            .unwrap_or_else(|e| panic!("era {era}: {e}"));
    }
}

#[test]
fn a_witness_key_or_signature_of_the_wrong_size_is_refused_in_every_era() {
    for era in ALL_ERAS {
        for (what, size) in [
            ("vkey", 31usize),
            ("vkey", 33),
            ("signature", 63),
            ("signature", 65),
        ] {
            let mut c = Case::new(era);
            if what == "vkey" {
                c.vkey = vec![0x41; size];
            } else {
                c.signature = vec![0x42; size];
            }
            let err = c.decode().expect_err(&format!(
                "era {era}: {what} of {size} bytes must be refused"
            ));
            assert!(err.contains("decodeFixedSized"), "era {era} {what}: {err}");
        }
    }
}

#[test]
fn a_bootstrap_witness_key_or_signature_of_the_wrong_size_is_refused() {
    let good = || [vec![0x43; 32], vec![0x44; 64], vec![0x45; 32], vec![0xa0]];
    for era in ALL_ERAS {
        let mut c = Case::new(era);
        c.bootstrap = Some(good());
        c.decode()
            .unwrap_or_else(|e| panic!("era {era}: good bootstrap witness: {e}"));
        for slot in [0usize, 1] {
            let mut b = good();
            b[slot].pop();
            let mut c = Case::new(era);
            c.bootstrap = Some(b);
            let err = c
                .decode()
                .expect_err(&format!("era {era}: bootstrap field {slot} one byte short"));
            assert!(
                err.contains("decodeFixedSized"),
                "era {era} slot {slot}: {err}"
            );
        }
    }
}

/// `ChainCode` (`Keys/Bootstrap.hs:79-86`): any length below decoder version 12, 32 bytes from it.
#[test]
fn a_chain_code_must_be_32_bytes_only_from_decoder_version_12() {
    for era in [SHELLEY, ALONZO, CONWAY] {
        let mut c = Case::new(era);
        c.bootstrap = Some([vec![0x43; 32], vec![0x44; 64], vec![0x45; 31], vec![0xa0]]);
        c.decode()
            .unwrap_or_else(|e| panic!("era {era}: a short chain code is accepted below 12: {e}"));
    }
    let mut c = Case::new(DIJKSTRA);
    c.bootstrap = Some([vec![0x43; 32], vec![0x44; 64], vec![0x45; 31], vec![0xa0]]);
    let err = c
        .decode()
        .expect_err("Dijkstra refuses a 31-byte chain code");
    assert!(err.contains("ChainCode"), "{err}");
}

#[test]
fn a_transaction_index_above_word16_is_refused_never_truncated() {
    for era in ALL_ERAS {
        let mut c = Case::new(era);
        c.tx_index = 65535;
        c.decode()
            .unwrap_or_else(|e| panic!("era {era}: index 65535: {e}"));
        for bad in [65536u64, 65536 + 1, 0x1_0000_0000] {
            let mut c = Case::new(era);
            c.tx_index = bad;
            // 0x1_0000_0000 needs the 8-byte head
            let cbor = if bad > u64::from(u32::MAX) {
                let mut raw = c.cbor();
                // swap the index head: uint() above cannot express it, patch the bytes.
                let pos = raw.windows(2).position(|w| w == [0x1a, 0x00]).unwrap();
                raw.splice(pos..pos + 5, [0x1b, 0, 0, 0, 1, 0, 0, 0, 0]);
                raw
            } else {
                c.cbor()
            };
            let err = decode_transaction(era, &cbor).expect_err(&format!("era {era}: index {bad}"));
            assert!(err.to_string().contains("Word16"), "era {era} {bad}: {err}");
        }
    }
}

/// A stake-pool registration certificate with one relay.
fn pool_cert(relay: &[u8], metadata: &[u8]) -> Vec<u8> {
    let mut c = vec![0x81, 0x8a, 0x03];
    c.extend(bytes(&[0x55; 28]));
    c.extend(bytes(&[0x66; 32]));
    c.extend([0x00, 0x00]);
    c.extend([0xd8, 0x1e, 0x82, 0x01, 0x0a]);
    let mut reward = vec![0xe1];
    reward.extend([0x77u8; 28]);
    c.extend(bytes(&reward));
    c.push(0x81);
    c.extend(bytes(&[0x88; 28]));
    c.push(0x81);
    c.extend(relay);
    c.extend(metadata);
    c
}

fn host_name_relay(port: Option<u64>, dns: &str) -> Vec<u8> {
    let mut r = vec![0x83, 0x01];
    match port {
        Some(p) => r.extend(uint(p)),
        None => r.push(0xf6),
    }
    r.extend(text(dns));
    r
}

fn pool_metadata(url: Vec<u8>) -> Vec<u8> {
    let mut m = vec![0x82];
    m.extend(url);
    m.extend(bytes(&[0x99; 32]));
    m
}

fn with_cert(era: u16, cert: Vec<u8>) -> Case {
    let mut c = Case::new(era);
    c.certs = Some(cert);
    c
}

#[test]
fn a_relay_port_above_word16_is_refused_never_truncated() {
    let meta = || vec![0xf6];
    for era in [SHELLEY, ALONZO, CONWAY, DIJKSTRA] {
        with_cert(
            era,
            pool_cert(&host_name_relay(Some(65535), "a.example"), &meta()),
        )
        .decode()
        .unwrap_or_else(|e| panic!("era {era}: port 65535: {e}"));
        for bad in [65536u64, 0xffff_ffff] {
            let relay = host_name_relay(Some(bad), "a.example");
            let err = with_cert(era, pool_cert(&relay, &meta()))
                .decode()
                .expect_err(&format!("era {era}: port {bad}"));
            assert!(err.contains("Word16"), "era {era} {bad}: {err}");
        }
    }
}

#[test]
fn a_url_or_dns_name_is_text_with_a_length_bound() {
    // From decoder version 9 (Conway on): 128 bytes.
    for era in [CONWAY, DIJKSTRA] {
        let ok = "a".repeat(128);
        with_cert(era, pool_cert(&host_name_relay(None, &ok), &[0xf6]))
            .decode()
            .unwrap_or_else(|e| panic!("era {era}: a 128-byte dns name: {e}"));
        let long = "a".repeat(129);
        let err = with_cert(era, pool_cert(&host_name_relay(None, &long), &[0xf6]))
            .decode()
            .expect_err("129-byte dns name");
        assert!(err.contains("textSizeN"), "era {era}: {err}");
        // pool metadata url
        let err = with_cert(
            era,
            pool_cert(&host_name_relay(None, "a"), &pool_metadata(text(&long))),
        )
        .decode()
        .expect_err("129-byte pool metadata url");
        assert!(err.contains("textSizeN"), "era {era}: {err}");
        with_cert(
            era,
            pool_cert(&host_name_relay(None, "a"), &pool_metadata(text(&ok))),
        )
        .decode()
        .unwrap_or_else(|e| panic!("era {era}: a 128-byte url: {e}"));
        // a byte string is not a Url
        let err = with_cert(
            era,
            pool_cert(
                &host_name_relay(None, "a"),
                &pool_metadata(bytes(b"https://x")),
            ),
        )
        .decode()
        .expect_err("a byte-string url");
        assert!(err.contains("str"), "era {era}: {err}");
    }
    // Below version 9 the bound is 64: Shelley (2), Allegra (3), Mary (4), Alonzo (5) and Babbage
    // (7, the last version below the split) all decode below it.
    for era in [SHELLEY, 2, 3, ALONZO, 5] {
        let ok = "a".repeat(64);
        with_cert(era, pool_cert(&host_name_relay(None, &ok), &[0xf6]))
            .decode()
            .unwrap_or_else(|e| panic!("era {era}: a 64-byte dns name: {e}"));
        let long = "a".repeat(65);
        let err = with_cert(era, pool_cert(&host_name_relay(None, &long), &[0xf6]))
            .decode()
            .expect_err(&format!("era {era}: 65-byte dns name"));
        assert!(err.contains("textSizeN"), "era {era}: {err}");
    }
}

/// A DRep registration `[16, credential, deposit, anchor]` with the anchor's url as given.
fn drep_cert(url: Vec<u8>) -> Vec<u8> {
    let mut c = vec![0x81, 0x84, 0x10, 0x82, 0x00];
    c.extend(bytes(&[0x22; 28]));
    c.extend(uint(500_000_000));
    c.push(0x82);
    c.extend(url);
    c.extend(bytes(&[0x33; 32]));
    c
}

#[test]
fn an_anchor_url_is_text_with_the_128_byte_bound() {
    for era in [CONWAY, DIJKSTRA] {
        with_cert(era, drep_cert(text(&"a".repeat(128))))
            .decode()
            .unwrap_or_else(|e| panic!("era {era}: a 128-byte anchor url: {e}"));
        let err = with_cert(era, drep_cert(text(&"a".repeat(129))))
            .decode()
            .expect_err("129-byte anchor url");
        assert!(err.contains("textSizeN"), "era {era}: {err}");
        let err = with_cert(era, drep_cert(bytes(b"https://x")))
            .decode()
            .expect_err("byte-string anchor url");
        assert!(err.contains("str"), "era {era}: {err}");
    }
}
