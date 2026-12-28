//! Chunked (indefinite-length) byte and text strings in a transaction.
//!
//! Haskell's `decodeBytes`, `decodeByteArray` and `decodeString` take a definite string and
//! nothing else, at every version (cardano-ledger 12.0.1,
//! `Cardano/Ledger/Binary/Decoding/Decoder.hs:354-359, 1380-1384, 1551-1556`). Every hash, `Url`,
//! `DnsName` and IP address decoder goes through them, and so does the `#6.24` payload of a
//! script reference or an inline datum. These tests drive the public transaction decoder, the
//! consumer the block path uses, with ONE site at a time written chunked.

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

/// The one site to write chunked, or an empty name.
struct Spec(&'static str);

impl Spec {
    fn bytes(&self, site: &str, content: &[u8]) -> Vec<u8> {
        string(2, content, self.0 == site)
    }
    fn text(&self, site: &str, content: &str) -> Vec<u8> {
        string(3, content.as_bytes(), self.0 == site)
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

fn decode(era: u16, spec: &Spec) -> Result<(), String> {
    decode_transaction(era, &tx_for(era, &body(spec, era != BABBAGE)))
        .map(drop)
        .map_err(|e| e.to_string())
}

fn sites_for(era: u16) -> Vec<&'static str> {
    SITES
        .into_iter()
        .filter(|s| era != BABBAGE || in_babbage(s))
        .collect()
}

/// One site at a time, so a reader that takes chunks cannot hide behind an earlier site that
/// fails first.
#[test]
fn every_chunked_site_is_refused_in_every_era() {
    for era in [DIJKSTRA, CONWAY, BABBAGE] {
        decode(era, &Spec("")).expect("the definite twin decodes");
        for site in sites_for(era) {
            let err = decode(era, &Spec(site))
                .err()
                .unwrap_or_else(|| panic!("era {era}: chunked {site} was accepted"));
            assert!(err.contains("indefinite"), "era {era} {site}: {err}");
        }
    }
}
