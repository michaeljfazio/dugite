//! Chunked (indefinite-length) byte and text strings in a transaction.
//!
//! Haskell's `decodeBytes` and `decodeString` accept `0x5f <chunk>* 0xff` / `0x7f <chunk>* 0xff`
//! from decoder version 12, concatenating the chunks, and refuse them below it
//! (`Cardano.Ledger.Binary.Decoding.Decoder`: `ifDecoderVersionAtLeast (natVersion @12)
//! decodeBytesDefOrIndef decodeBytesDefinite`, the same shape for `decodeString`). Every hash,
//! `Url`, `DnsName` and IP address decoder goes through them, and so does the `#6.24` payload of
//! a script reference or an inline datum. These tests drive the public transaction decoder, the
//! consumer the block path uses, with ONE site at a time written chunked.

use dugite_primitives::hash::blake2b_256;
use dugite_primitives::transaction::{Certificate, OutputDatum, Relay, ScriptRef, Transaction};
use dugite_serialization::decode_transaction;

const DIJKSTRA: u16 = 7;
const CONWAY: u16 = 6;
const BABBAGE: u16 = 5;

/// Every site a string is read at, named. `chunk == site` writes that one site chunked.
const SITES: [&str; 17] = [
    "txid",
    "aux_hash",
    "mint_policy",
    "multiasset_policy",
    "operator",
    "vrf",
    "relay_dns",
    "ipv4",
    "ipv6",
    "pool_md_url",
    "pool_md_hash",
    "datum_payload",
    "scriptref_payload",
    "scriptref_keyhash",
    "drep_keyhash",
    "anchor_url",
    "anchor_hash",
];

/// Sites that exist in a Babbage transaction (no DRep certificate, no anchor).
fn in_babbage(site: &str) -> bool {
    !matches!(site, "drep_keyhash" | "anchor_url" | "anchor_hash")
}

fn head(major: u8, n: usize) -> Vec<u8> {
    if n < 24 {
        vec![major << 5 | n as u8]
    } else {
        vec![major << 5 | 24, n as u8]
    }
}

/// A definite string, or the content split into 3-byte chunks inside an indefinite one.
fn string(major: u8, content: &[u8], chunked: bool) -> Vec<u8> {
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

/// What to write: which site is chunked, and sites replaced by exact wire bytes.
#[derive(Default, Clone)]
struct Spec {
    chunk: &'static str,
    over: Vec<(&'static str, Vec<u8>)>,
}

impl Spec {
    fn chunked(site: &'static str) -> Self {
        Spec {
            chunk: site,
            over: vec![],
        }
    }
    fn with(site: &'static str, wire: Vec<u8>) -> Self {
        Spec {
            chunk: "",
            over: vec![(site, wire)],
        }
    }
    fn bytes(&self, site: &str, content: &[u8]) -> Vec<u8> {
        match self.over.iter().find(|(s, _)| *s == site) {
            Some((_, wire)) => wire.clone(),
            None => string(2, content, self.chunk == site),
        }
    }
    fn text(&self, site: &str, content: &str) -> Vec<u8> {
        match self.over.iter().find(|(s, _)| *s == site) {
            Some((_, wire)) => wire.clone(),
            None => string(3, content.as_bytes(), self.chunk == site),
        }
    }
}

/// `[0, [0, keyhash]]` pieces of the native script of the script reference.
fn native_script(spec: &Spec) -> Vec<u8> {
    let mut n = vec![0x82, 0x00];
    n.extend(spec.bytes("scriptref_keyhash", &[0x44; 28]));
    n
}

/// The body. `with_gov` adds the Conway-only DRep certificate (key hash, anchor url, anchor hash).
fn body(spec: &Spec, with_gov: bool) -> Vec<u8> {
    let mut b = vec![0xa6]; // inputs, outputs, fee, certificates, aux hash, mint
                            // 0: inputs
    b.extend([0x00, 0x81, 0x82]);
    b.extend(spec.bytes("txid", &[0x01; 32]));
    b.push(0x00);
    // 1: outputs [{0: addr, 1: [3 ADA, {policy: {"a": 1}}], 2: [1, #6.24 datum], 3: #6.24 script}]
    let mut out = vec![0xa4, 0x00, 0x58, 29, 0x61];
    out.extend([0x11u8; 28]);
    out.extend([0x01, 0x82, 0x1a, 0x00, 0x2d, 0xc6, 0xc0, 0xa1]);
    out.extend(spec.bytes("multiasset_policy", &[0x12; 28]));
    out.extend([0xa1, 0x41, 0x61, 0x01]);
    out.extend([0x02, 0x82, 0x01, 0xd8, 0x18]);
    out.extend(spec.bytes("datum_payload", &[0x01]));
    let mut script = vec![0x82, 0x00];
    script.extend(native_script(spec));
    out.extend([0x03, 0xd8, 0x18]);
    out.extend(spec.bytes("scriptref_payload", &script));
    b.extend([0x01, 0x81]);
    b.extend(out);
    // 2: fee
    b.extend([0x02, 0x1a, 0x00, 0x03, 0x0d, 0x40]);
    // 4: certificates
    b.extend([0x04, if with_gov { 0x82 } else { 0x81 }]);
    if with_gov {
        b.extend([0x84, 0x10, 0x82, 0x00]);
        b.extend(spec.bytes("drep_keyhash", &[0x22; 28]));
        b.extend([0x1a, 0x00, 0x07, 0xa1, 0x20, 0x82]);
        b.extend(spec.text("anchor_url", "https://example.org/drep.json"));
        b.extend(spec.bytes("anchor_hash", &[0x33; 32]));
    }
    // [3, operator, vrf, pledge, cost, margin, reward account, owners, relays, metadata]
    b.extend([0x8a, 0x03]);
    b.extend(spec.bytes("operator", &[0x55; 28]));
    b.extend(spec.bytes("vrf", &[0x66; 32]));
    b.extend([
        0x00, 0x1a, 0x00, 0x0a, 0x2c, 0x2a, 0xd8, 0x1e, 0x82, 0x01, 0x0a,
    ]);
    let mut reward = vec![0xe1];
    reward.extend([0x77u8; 28]);
    b.extend(string(2, &reward, false));
    b.push(0x81);
    b.extend(string(2, &[0x88; 28], false));
    // relays: [[2, dns], [0, 3001, ipv4, ipv6]]
    b.extend([0x82, 0x82, 0x02]);
    b.extend(spec.text("relay_dns", "relay.example.org"));
    b.extend([0x84, 0x00, 0x19, 0x0b, 0xb9]);
    b.extend(spec.bytes("ipv4", &[10, 0, 0, 1]));
    b.extend(spec.bytes(
        "ipv6",
        &[0x20, 0x01, 0xdb, 0x8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
    ));
    // metadata: [url, hash]
    b.push(0x82);
    b.extend(spec.text("pool_md_url", "https://example.org/pool.json"));
    b.extend(spec.bytes("pool_md_hash", &[0x99; 32]));
    // 7: auxiliary data hash
    b.extend([0x07]);
    b.extend(spec.bytes("aux_hash", &[0xaa; 32]));
    // 9: mint {policy: {"b": 1}}
    b.extend([0x09, 0xa1]);
    b.extend(spec.bytes("mint_policy", &[0x13; 28]));
    b.extend([0xa1, 0x41, 0x62, 0x01]);
    b
}

fn tx_for(era: u16, body: &[u8]) -> Vec<u8> {
    let mut tx = match era {
        DIJKSTRA => vec![0x83],
        _ => vec![0x84],
    };
    tx.extend_from_slice(body);
    tx.extend([0xa0]);
    if era != DIJKSTRA {
        tx.push(0xf5);
    }
    tx.push(0xf6);
    tx
}

fn decode(era: u16, spec: &Spec) -> Result<(Transaction, Vec<u8>), String> {
    let body = body(spec, era != BABBAGE);
    decode_transaction(era, &tx_for(era, &body))
        .map(|t| (t, body))
        .map_err(|e| e.to_string())
}

fn sites_for(era: u16) -> Vec<&'static str> {
    SITES
        .into_iter()
        .filter(|s| era != BABBAGE || in_babbage(s))
        .collect()
}

#[test]
fn dijkstra_every_chunked_site_decodes_to_the_definite_value() {
    let (plain, plain_body) = decode(DIJKSTRA, &Spec::default()).expect("definite decodes");
    for site in sites_for(DIJKSTRA) {
        let (chunk, chunk_body) = decode(DIJKSTRA, &Spec::chunked(site))
            .unwrap_or_else(|e| panic!("{site}: chunked form refused at Dijkstra: {e}"));
        assert_ne!(chunk_body, plain_body, "{site}: the wire really differs");
        assert_eq!(plain.body.inputs, chunk.body.inputs, "{site}");
        assert_eq!(plain.body.certificates, chunk.body.certificates, "{site}");
        assert_eq!(plain.body.mint, chunk.body.mint, "{site}");
        assert_eq!(
            plain.body.auxiliary_data_hash, chunk.body.auxiliary_data_hash,
            "{site}"
        );
        assert_eq!(
            plain.body.outputs[0].value, chunk.body.outputs[0].value,
            "{site}"
        );
        assert_eq!(
            plain.body.outputs[0].address, chunk.body.outputs[0].address,
            "{site}"
        );
        // The transaction id is over the ORIGINAL body bytes, not a re-encode.
        assert_eq!(chunk.hash, blake2b_256(&chunk_body), "{site}");
        assert_eq!(plain.hash, blake2b_256(&plain_body), "{site}");
        assert_ne!(chunk.hash, plain.hash, "{site}");
    }
}

#[test]
fn dijkstra_chunked_values_are_the_concatenated_chunks() {
    let (tx, _) = decode(DIJKSTRA, &Spec::chunked("anchor_url")).unwrap();
    let Certificate::RegDRep { anchor, .. } = &tx.body.certificates[0] else {
        panic!("expected a DRep registration");
    };
    assert_eq!(
        anchor.as_ref().unwrap().url,
        "https://example.org/drep.json"
    );
    let (tx, _) = decode(DIJKSTRA, &Spec::chunked("relay_dns")).unwrap();
    let Certificate::PoolRegistration(pool) = &tx.body.certificates[1] else {
        panic!("expected a pool registration");
    };
    assert_eq!(
        pool.relays[0],
        Relay::MultiHostName {
            dns_name: "relay.example.org".into()
        }
    );
    let (tx, _) = decode(DIJKSTRA, &Spec::chunked("ipv4")).unwrap();
    let Certificate::PoolRegistration(pool) = &tx.body.certificates[1] else {
        panic!()
    };
    assert!(matches!(
        pool.relays[1],
        Relay::SingleHostAddr {
            ipv4: Some([10, 0, 0, 1]),
            ..
        }
    ));
    let (tx, _) = decode(DIJKSTRA, &Spec::chunked("pool_md_url")).unwrap();
    let Certificate::PoolRegistration(pool) = &tx.body.certificates[1] else {
        panic!()
    };
    assert_eq!(
        pool.pool_metadata.as_ref().unwrap().url,
        "https://example.org/pool.json"
    );
}

#[test]
fn dijkstra_chunked_datum_and_script_reference_payloads() {
    // Inline datum with a chunked `#6.24` payload: the datum is still `1`.
    let (tx, _) = decode(DIJKSTRA, &Spec::chunked("datum_payload")).unwrap();
    assert!(
        matches!(tx.body.outputs[0].datum, OutputDatum::InlineDatum { .. }),
        "{:?}",
        tx.body.outputs[0].datum
    );
    // The script reference keeps the ORIGINAL bytes of the native script: those are hashed.
    for site in ["scriptref_keyhash", "scriptref_payload"] {
        let spec = Spec::chunked(site);
        let (tx, _) = decode(DIJKSTRA, &spec).unwrap();
        let Some(ScriptRef::NativeScript { raw_cbor, .. }) = &tx.body.outputs[0].script_ref else {
            panic!("{site}: expected a native script reference");
        };
        // A chunked payload is concatenated first, so the script inside it is the definite one.
        let want = if site == "scriptref_keyhash" {
            native_script(&spec)
        } else {
            native_script(&Spec::default())
        };
        assert_eq!(raw_cbor.as_deref(), Some(want.as_slice()), "{site}");
    }
}

/// Below version 12 `decodeBytes` / `decodeString` are the plain definite-only cborg decoders:
/// a chunked string at ANY site is refused, in every pre-Dijkstra era, one site at a time (so a
/// reader that gained chunk support cannot hide behind an earlier site that fails first).
#[test]
fn before_dijkstra_every_chunked_site_is_refused() {
    for era in [CONWAY, BABBAGE] {
        decode(era, &Spec::default()).expect("the definite twin decodes");
        for site in sites_for(era) {
            let err = decode(era, &Spec::chunked(site))
                .err()
                .unwrap_or_else(|| panic!("era {era}: chunked {site} was accepted"));
            assert!(err.contains("indefinite"), "era {era} {site}: {err}");
        }
    }
}

fn err_of(spec: Spec) -> String {
    decode(DIJKSTRA, &spec).err().expect("must be refused")
}

#[test]
fn dijkstra_refuses_a_chunk_of_the_wrong_kind_by_name() {
    let thirty_two = [0x01u8; 32];
    let mut nested = vec![0x5f, 0x5f, 0x58, 0x20];
    nested.extend(thirty_two);
    nested.extend([0xff, 0xff]);
    let e = err_of(Spec::with("txid", nested));
    assert!(
        e.contains("read_indef_bytes") && e.contains("indefinite bytes"),
        "{e}"
    );

    // A text chunk inside a byte string, 32 bytes in total.
    let mut mixed = vec![0x5f, 0x78, 0x20];
    mixed.extend([b'a'; 32]);
    mixed.push(0xff);
    let e = err_of(Spec::with("txid", mixed));
    assert!(
        e.contains("read_indef_bytes") && e.contains("string"),
        "{e}"
    );

    // Text side: a nested indefinite text chunk, and a bytes chunk inside text.
    let e = err_of(Spec::with(
        "anchor_url",
        vec![0x7f, 0x7f, 0x61, b'x', 0xff, 0xff],
    ));
    assert!(
        e.contains("read_str_owned") && e.contains("indefinite string"),
        "{e}"
    );
    let e = err_of(Spec::with("anchor_url", vec![0x7f, 0x41, b'x', 0xff]));
    assert!(e.contains("read_str_owned") && e.contains("bytes"), "{e}");
}

#[test]
fn dijkstra_checks_lengths_after_concatenation_and_allows_empty_chunks() {
    // 27 bytes in chunks is not a 28-byte hash.
    let mut short = vec![0x5f, 0x41, 0x22, 0x58, 26];
    short.extend([0x22u8; 26]);
    short.push(0xff);
    let e = err_of(Spec::with("drep_keyhash", short));
    assert!(e.contains("28") && e.contains("27"), "{e}");
    // Wrong IPv4 total: 2 + 1 bytes.
    let e = err_of(Spec::with("ipv4", vec![0x5f, 0x42, 1, 2, 0x41, 3, 0xff]));
    assert!(e.contains("ipv4: expected 4 bytes, got 3"), "{e}");
    let e = err_of(Spec::with("ipv6", vec![0x5f, 0x42, 1, 2, 0x41, 3, 0xff]));
    assert!(e.contains("ipv6: expected 16 bytes, got 3"), "{e}");
    // `5f ff` is the empty string: a hash of length 0.
    let e = err_of(Spec::with("txid", vec![0x5f, 0xff]));
    assert!(
        e.contains("expected 32") || e.contains("InvalidLength"),
        "{e}"
    );

    // 28 bytes in uneven chunks, with an empty chunk in front, is a key hash.
    let mut ok = vec![0x5f, 0x40, 0x41, 0x22, 0x58, 27];
    ok.extend([0x22u8; 27]);
    ok.push(0xff);
    let (tx, _) = decode(DIJKSTRA, &Spec::with("drep_keyhash", ok)).unwrap();
    let (plain, _) = decode(DIJKSTRA, &Spec::default()).unwrap();
    assert_eq!(tx.body.certificates, plain.body.certificates);
    // An empty text chunk is allowed, and `7f ff` is the empty url.
    let (tx, _) = decode(
        DIJKSTRA,
        &Spec::with("anchor_url", vec![0x7f, 0x60, 0x61, b'x', 0xff]),
    )
    .unwrap();
    let Certificate::RegDRep { anchor, .. } = &tx.body.certificates[0] else {
        panic!()
    };
    assert_eq!(anchor.as_ref().unwrap().url, "x");
    let (tx, _) = decode(DIJKSTRA, &Spec::with("anchor_url", vec![0x7f, 0xff])).unwrap();
    let Certificate::RegDRep { anchor, .. } = &tx.body.certificates[0] else {
        panic!()
    };
    assert_eq!(anchor.as_ref().unwrap().url, "");
}
