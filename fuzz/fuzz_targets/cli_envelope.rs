//! Fuzz the `dugite-cli` key-material parsers (issue #975).
//!
//! Until #935 a heuristic tested `byte & 0xe0` and so ate the first byte of any
//! raw key starting `0x40..=0x5f`: a 1-in-8 silent corruption of key material,
//! with no error and no diagnostic. The reader that replaced it takes one CBOR
//! byte string of the length that the envelope's type has, and nothing else.
//!
//! ## Input
//!
//! Byte 0 selects the envelope type. The rest is the payload: once as the bytes
//! behind `cborHex`, once as the text of a key file or of a `STRING` option.
//!
//! ## Properties
//!
//! - no parser panics on arbitrary bytes or arbitrary text
//! - **no silent truncation**: a key that is read is exactly the content of the
//!   byte string that the payload is, by a header decoder written here, and has a
//!   length that its type allows. The old heuristic returned the right LENGTH from
//!   the wrong OFFSET, so the length alone is not a sufficient check.
//! - an error does not repeat the payload, which may be a signing key
//! - a key or pool id given in hex is those bytes
//!
//! Run with: cargo +nightly fuzz run fuzz_cli_envelope -- -max_total_time=300

#![no_main]

use dugite_cli::fuzzing::{parse_key_file, parse_pool_id, parse_stake_key};
use libfuzzer_sys::fuzz_target;

/// One type for every length that `key_file.rs` knows. Index 3 is the one of the seeds.
const TYPES: [(&str, &[usize]); 6] = [
    ("VrfSigningKey_PraosVRF", &[32, 64]),
    ("ByronSigningKey", &[96]),
    ("ByronLegacySigningKey", &[128]),
    ("StakeVerificationKeyShelley_ed25519", &[32]),
    ("StakeExtendedVerificationKeyShelley_ed25519_bip32", &[64]),
    ("PaymentSigningKeyByron_ed25519_bip32", &[128]),
];

/// The content of `cbor` if it is one byte string of definite length and nothing more.
fn byte_string(cbor: &[u8]) -> Option<&[u8]> {
    let (&first, rest) = cbor.split_first()?;
    let (major, info) = (first >> 5, first & 0x1f);
    if major != 2 {
        return None;
    }
    let width = match info {
        0..=23 => 0,
        24..=27 => 1usize << (info - 24),
        _ => return None,
    };
    let (length, content) = rest.split_at_checked(width)?;
    let length = match width {
        0 => u64::from(info),
        _ => length.iter().fold(0, |n, b| (n << 8) | u64::from(*b)),
    };
    (content.len() as u64 == length).then_some(content)
}

fuzz_target!(|data: &[u8]| {
    let Some((&selector, payload)) = data.split_first() else {
        return;
    };
    let (kind, lengths) = TYPES[usize::from(selector) % TYPES.len()];
    let cbor_hex = hex::encode(payload);
    let file = format!(r#"{{"type":"{kind}","description":"","cborHex":"{cbor_hex}"}}"#);
    let expected = byte_string(payload).filter(|key| lengths.contains(&key.len()));

    match parse_key_file(&file, &[kind]) {
        Ok((found, key)) => {
            assert_eq!(found, kind);
            assert_eq!(Some(key.as_slice()), expected, "{kind}: {cbor_hex}");
        }
        Err(error) => {
            assert_eq!(expected, None, "{kind}: {cbor_hex} refused: {error:#}");
            if let Some(start) = cbor_hex.get(..16) {
                let said = format!("{error:#}");
                assert!(!said.contains(start), "the error repeats the key: {said}");
            }
        }
    }
    assert!(parse_key_file(&file, &["another type"]).is_err());

    if let Ok(text) = std::str::from_utf8(payload) {
        let _ = parse_key_file(text, &[kind]);
        let bytes = hex::decode(text).ok();
        let is = |key: &[u8]| bytes.as_deref().is_none_or(|bytes| bytes == key);
        if let Ok(key) = parse_stake_key(text) {
            assert!(is(&key));
        }
        if let Ok(id) = parse_pool_id(text) {
            assert_eq!(id.len(), 28);
            assert!(is(&id));
        }
    }
});
