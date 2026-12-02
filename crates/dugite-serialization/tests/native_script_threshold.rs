//! #1163: the threshold of a native `n of k` script is a signed 64-bit `Int` in every era.
//!
//! cardano-ledger 95b369053fd3:
//!
//! ```haskell
//! -- eras/allegra/impl/src/Cardano/Ledger/Allegra/Scripts.hs:194-195, 246-258
//! | TimelockMOf !Int !(StrictSeq (Timelock era))
//!   -- Note that the Int may be negative in which case (TimelockMOf (-2) [..]) is always True
//! decRaw 3 = Ann (SumD TimelockMOf) <*! Ann From <*! D (sequence <$> decodeStrictSeq ..)
//!
//! -- eras/shelley/impl/src/Cardano/Ledger/Shelley/Scripts.hs:104, 271-285
//! MultiSigMOf !Int !(StrictSeq (MultiSig era))
//! 3 -> do { m <- decCBOR; multiSigs <- ..; pure (3, MultiSigMOf m <$> multiSigs) }
//! ```
//!
//! `decCBOR @Int` is `decodeInt`: every value of `[-2^63, 2^63 - 1]` decodes and anything
//! wider fails. dugite decoded the threshold with `read_uint() as u32` (refusing a negative
//! value and truncating one of `2^32` or more), then with a clamp into `[0, u32::MAX]`
//! that evaluated correctly but re-encoded to different bytes.

use dugite_primitives::era::Era;
use dugite_primitives::transaction::NativeScript;
use dugite_serialization::{
    decode_native_script_cbor_for_era, decode_transaction, encode_native_script,
};
use minicbor::Encoder;

/// `[3, <threshold bytes>, [[0, h'00..00']]]`, the threshold written verbatim.
fn script_with_threshold_bytes(threshold: &[u8]) -> Vec<u8> {
    let mut v = vec![0x83, 0x03];
    v.extend_from_slice(threshold);
    v.push(0x81);
    v.extend_from_slice(&[0x82, 0x00, 0x58, 0x1c]);
    v.extend_from_slice(&[0x11; 28]);
    v
}

fn script_with_threshold(threshold: i64) -> Vec<u8> {
    let mut buf = Vec::new();
    Encoder::new(&mut buf).i64(threshold).unwrap();
    script_with_threshold_bytes(&buf)
}

const ERAS: [Era; 7] = [
    Era::Shelley,
    Era::Allegra,
    Era::Mary,
    Era::Alonzo,
    Era::Babbage,
    Era::Conway,
    Era::Dijkstra,
];

/// The thresholds the issue names: negative, zero, `2^32` and `2^63 - 1`, with their
/// neighbours and the `Int` bounds.
const THRESHOLDS: [i64; 11] = [
    i64::MIN,
    -3_013_431_063_116_489_852,
    -1,
    0,
    1,
    u32::MAX as i64,
    1 << 32,
    (1 << 32) + 1,
    8_238_789_030_731_736_234,
    i64::MAX - 1,
    i64::MAX,
];

#[test]
fn every_era_decodes_and_re_encodes_every_int_threshold() {
    for era in ERAS {
        for threshold in THRESHOLDS {
            let wire = script_with_threshold(threshold);
            let decoded = decode_native_script_cbor_for_era(&wire, era)
                .unwrap_or_else(|e| panic!("{era:?} threshold {threshold}: {e}"));
            let NativeScript::ScriptNOfK(n, children) = &decoded else {
                panic!("{era:?} threshold {threshold}: not an n-of-k script: {decoded:?}");
            };
            assert_eq!(*n, threshold, "{era:?}: the decoded threshold");
            assert_eq!(children.len(), 1);
            assert_eq!(
                encode_native_script(&decoded),
                wire,
                "{era:?} threshold {threshold}: re-encoded bytes"
            );
        }
    }
}

/// `decodeInt` refuses what does not fit a machine `Int`: `2^63` and `-2^63 - 1`, as
/// major types 0 and 1 with a 64-bit argument, and a bignum.
#[test]
fn every_era_refuses_a_threshold_outside_int64() {
    let beyond: [(&str, &[u8]); 6] = [
        // tag 2 / tag 3 bignums: `decodeInt` takes major types 0 and 1 only.
        ("tag 2 bignum 1", &[0xc2, 0x41, 0x01]),
        ("tag 3 bignum 0", &[0xc3, 0x41, 0x00]),
        ("2^63", &[0x1b, 0x80, 0, 0, 0, 0, 0, 0, 0]),
        (
            "2^64 - 1",
            &[0x1b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
        ),
        ("-2^63 - 1", &[0x3b, 0x80, 0, 0, 0, 0, 0, 0, 0]),
        (
            "-2^64",
            &[0x3b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
        ),
    ];
    for era in ERAS {
        for (label, bytes) in beyond {
            let wire = script_with_threshold_bytes(bytes);
            assert!(
                decode_native_script_cbor_for_era(&wire, era).is_err(),
                "{era:?}: threshold {label} must be refused"
            );
        }
    }
}

/// The same scripts in the witness set of a transaction, the consumer the block decoder
/// shares: each era must decode the script to the wire threshold.
#[test]
fn a_witness_set_script_keeps_its_threshold_in_every_era() {
    for (era_id, era) in [
        (1u16, Era::Shelley),
        (2, Era::Allegra),
        (3, Era::Mary),
        (4, Era::Alonzo),
        (5, Era::Babbage),
        (6, Era::Conway),
        (7, Era::Dijkstra),
    ] {
        for threshold in [-1i64, 0, 1 << 32, i64::MAX] {
            let script = script_with_threshold(threshold);
            let mut tx = Vec::new();
            // Alonzo through Conway carry the `isValid` flag; the others do not.
            let has_is_valid = matches!(era_id, 4..=6);
            tx.push(if has_is_valid { 0x84 } else { 0x83 });
            // body: {0: [], 1: [], 2: 0}, plus {3: 0} in Shelley, whose body
            // requires a ttl (key 3).
            if era_id == 1 {
                tx.extend_from_slice(&[0xa4, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x03, 0x00]);
            } else {
                tx.extend_from_slice(&[0xa3, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00]);
            }
            // witness set: {1: [script]}
            tx.extend_from_slice(&[0xa1, 0x01, 0x81]);
            tx.extend_from_slice(&script);
            if has_is_valid {
                tx.push(0xf5);
            }
            tx.push(0xf6);
            let decoded = decode_transaction(era_id, &tx)
                .unwrap_or_else(|e| panic!("{era:?} threshold {threshold}: {e}"));
            let scripts = &decoded.witness_set.native_scripts;
            assert_eq!(scripts.len(), 1, "{era:?} threshold {threshold}");
            assert!(
                matches!(&scripts[0], NativeScript::ScriptNOfK(n, _) if *n == threshold),
                "{era:?} threshold {threshold}: {:?}",
                scripts[0]
            );
        }
    }
}
