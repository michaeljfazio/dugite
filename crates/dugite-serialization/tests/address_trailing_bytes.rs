//! Bytes after a Shelley-family address in a transaction output.
//!
//! cardano-ledger `95b369053fd3`, `Cardano/Ledger/Address.hs` `fromCborBothAddr` (L455-470):
//!
//! ```haskell
//! ifDecoderVersionAtLeast (natVersion @7)
//!   ( ifDecoderVersionAtLeast (natVersion @9)
//!       (fromCborRigorousBothAddr False)
//!       (fromCborRigorousBothAddr True) )
//!   fromCborBackwardsBothAddr
//! ```
//!
//! `fromCborRigorousBothAddr` is `decodeAddrStateLenientT isPtrLenient False`, which runs
//! `ensureBufIsConsumed "Addr"` ("Left over bytes", L672-692). `fromCborBackwardsBothAddr`
//! (L495-503) is `decodeAddrStateLenientT True True` and drops the garbage. Decoder version 7
//! is Babbage's `eraProtVerLow`, so Shelley through Alonzo (versions 2-5) are lenient and
//! Babbage, Conway and Dijkstra refuse.
//!
//! Every test goes through the production decoders: a standalone transaction (the
//! tx-submission path) and a whole block, never `Address::from_bytes` alone.

use dugite_primitives::address::Address;
use dugite_serialization::{decode_block, decode_block_minimal, decode_transaction};

fn load_vector(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/test_vectors/{}.hex",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap()
}

/// `(label, address bytes with `extra` junk bytes after it, the clean address)`.
fn addresses(extra: usize) -> Vec<(&'static str, Vec<u8>, Vec<u8>)> {
    let key = |h: u8| vec![h; 28];
    let mut base = vec![0x01];
    base.extend(key(0xaa));
    base.extend(key(0xbb));
    let mut enterprise = vec![0x61];
    enterprise.extend(key(0xaa));
    let mut reward = vec![0xe1];
    reward.extend(key(0xcc));
    // pointer: payment key, mainnet, slot 5, tx 1, cert 2
    let mut pointer = vec![0x41];
    pointer.extend(key(0xaa));
    pointer.extend([0x05, 0x01, 0x02]);
    [
        ("base", base),
        ("enterprise", enterprise),
        ("reward", reward),
        ("pointer", pointer),
    ]
    .into_iter()
    .map(|(l, clean)| {
        let mut dirty = clean.clone();
        dirty.extend(std::iter::repeat_n(0xff, extra));
        (l, dirty, clean)
    })
    .collect()
}

fn bstr(b: &[u8]) -> Vec<u8> {
    let mut v = vec![0x58, b.len() as u8];
    v.extend_from_slice(b);
    v
}

/// `[address, 1000000]`
fn legacy_output(addr: &[u8]) -> Vec<u8> {
    let mut o = vec![0x82];
    o.extend(bstr(addr));
    o.extend([0x1a, 0x00, 0x0f, 0x42, 0x40]);
    o
}

/// `{0: address, 1: 1000000}`
fn map_output(addr: &[u8]) -> Vec<u8> {
    let mut o = vec![0xa2, 0x00];
    o.extend(bstr(addr));
    o.extend([0x01, 0x1a, 0x00, 0x0f, 0x42, 0x40]);
    o
}

/// `{0: [], 1: [output], 2: 0, 3: 0}`
fn body(output: &[u8]) -> Vec<u8> {
    let mut b = vec![0xa4, 0x00, 0x80, 0x01, 0x81];
    b.extend_from_slice(output);
    b.extend([0x02, 0x00, 0x03, 0x00]);
    b
}

/// A standalone transaction at HFC era id `era_id` (1 Shelley .. 7 Dijkstra).
fn standalone(era_id: u16, body: &[u8]) -> Vec<u8> {
    let (head, tail): (u8, &[u8]) = match era_id {
        1..=3 => (0x83, &[0xa0, 0xf6]),
        4..=6 => (0x84, &[0xa0, 0xf5, 0xf6]),
        7 => (0x83, &[0xa0, 0xf6]),
        _ => unreachable!(),
    };
    let mut t = vec![head];
    t.extend_from_slice(body);
    t.extend_from_slice(tail);
    t
}

/// A one-transaction block of the era `vector` holds, with the vector's own header.
fn block(vector: &str, body: &[u8]) -> Vec<u8> {
    let full = load_vector(vector);
    let mut d = minicbor::Decoder::new(&full);
    d.array().unwrap();
    let era = d.u64().unwrap();
    let n = d.array().unwrap().unwrap();
    let hs = d.position();
    d.skip().unwrap();
    let mut blk = vec![0x82, era as u8, 0x80 + n as u8];
    blk.extend_from_slice(&full[hs..d.position()]);
    blk.push(0x81);
    blk.extend_from_slice(body);
    blk.extend([0x81, 0xa0, 0xa0]);
    if n == 5 {
        blk.push(0x80);
    }
    blk
}

/// (transaction era id, block vector, strict?)
const ERAS: &[(u16, &str, bool)] = &[
    (1, "shelley", false),
    (3, "mary", false),
    (4, "alonzo", false),
    (5, "babbage", true),
    (6, "conway", true),
];

#[test]
fn junk_after_an_address_is_tolerated_below_babbage_and_refused_from_babbage() {
    for (label, dirty, clean) in addresses(1) {
        let outputs: Vec<(&str, Vec<u8>)> = vec![
            ("legacy", legacy_output(&dirty)),
            ("map", map_output(&dirty)),
        ];
        for (form, out) in outputs {
            let b = body(&out);
            for &(era_id, vector, strict) in ERAS {
                // The map-form output is a Babbage invention; Haskell's pre-Babbage
                // decoders read an output as an array.
                if form == "map" && era_id < 5 {
                    continue;
                }
                let what = format!("{label} {form} era {era_id}");
                let tx = decode_transaction(era_id, &standalone(era_id, &b));
                let blk = block(vector, &b);
                let full = decode_block(&blk);
                let minimal = decode_block_minimal(&blk);
                if strict {
                    assert!(tx.is_err(), "{what}: tx submission must refuse junk");
                    assert!(full.is_err(), "{what}: decode_block must refuse junk");
                    assert!(minimal.is_err(), "{what}: decode_block_minimal must refuse");
                } else {
                    let tx = tx.unwrap_or_else(|e| panic!("{what}: tx refused: {e}"));
                    assert_eq!(tx.body.outputs[0].address.to_bytes(), clean, "{what}");
                    let blk = full.unwrap_or_else(|e| panic!("{what}: block refused: {e}"));
                    // the junk is dropped, as `fromCborBackwardsBothAddr` crops it
                    assert_eq!(
                        blk.transactions[0].body.outputs[0].address.to_bytes(),
                        clean,
                        "{what}"
                    );
                    minimal.unwrap_or_else(|e| panic!("{what}: minimal refused: {e}"));
                }
            }
        }
    }
}

#[test]
fn an_address_with_nothing_after_it_decodes_in_every_era() {
    for (label, _, clean) in addresses(0) {
        for out in [legacy_output(&clean), map_output(&clean)] {
            let b = body(&out);
            for &(era_id, vector, _) in ERAS {
                if out[0] == 0xa2 && era_id < 5 {
                    continue;
                }
                let what = format!("{label} era {era_id}");
                decode_transaction(era_id, &standalone(era_id, &b))
                    .unwrap_or_else(|e| panic!("{what}: tx: {e}"));
                decode_block(&block(vector, &b)).unwrap_or_else(|e| panic!("{what}: block: {e}"));
            }
        }
    }
}

/// Many junk bytes, and junk after a pointer address's variable-length integers, are junk
/// too: the left-over count is measured from the END of the pointer.
#[test]
fn junk_after_a_pointer_and_longer_junk_are_refused_in_conway() {
    for extra in [1usize, 2, 7, 40] {
        for (label, dirty, _) in addresses(extra) {
            let b = body(&legacy_output(&dirty));
            assert!(
                decode_transaction(6, &standalone(6, &b)).is_err(),
                "{label} +{extra}: conway tx"
            );
            assert!(
                decode_transaction(7, &standalone(7, &b)).is_err(),
                "{label} +{extra}: dijkstra tx"
            );
            assert!(
                decode_block(&block("conway", &b)).is_err(),
                "{label} +{extra}: conway block"
            );
        }
    }
}

/// The collateral-return output (Babbage key 16) is a `TxOut` like any other.
#[test]
fn the_collateral_return_output_refuses_junk_too() {
    let (_, dirty, _) = addresses(1).remove(1);
    let out = map_output(&dirty);
    // {0: [], 1: [], 2: 0, 16: out}
    let mut b = vec![0xa4, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x10];
    b.extend_from_slice(&out);
    for era_id in [5u16, 6] {
        assert!(
            decode_transaction(era_id, &standalone(era_id, &b)).is_err(),
            "era {era_id}"
        );
    }
}

/// Re-decoding an output the ledger already accepted (a stored / resolved UTxO, the phase-2
/// input) stays lenient: an Alonzo-era output with junk, created before the rule, must still
/// load whatever era the reader is told.
#[test]
fn re_decoding_an_accepted_output_stays_lenient() {
    let (_, dirty, clean) = addresses(3).remove(0);
    for era_id in [2u16, 3, 4, 5, 6, 7] {
        let o = dugite_serialization::decode_transaction_output(era_id, &legacy_output(&dirty))
            .unwrap_or_else(|e| panic!("era {era_id}: {e}"));
        assert_eq!(o.address.to_bytes(), clean);
    }
}

/// `Address::from_bytes_rigorous` is exactly `from_bytes` plus the left-over check.
#[test]
fn rigorous_decoder_agrees_with_lenient_one_on_clean_input() {
    for (label, dirty, clean) in addresses(2) {
        assert_eq!(
            Address::from_bytes(&clean).unwrap(),
            Address::from_bytes_rigorous(&clean).unwrap(),
            "{label}"
        );
        assert_eq!(
            Address::from_bytes(&dirty).unwrap().to_bytes(),
            clean,
            "{label}"
        );
        assert!(Address::from_bytes_rigorous(&dirty).is_err(), "{label}");
    }
}
