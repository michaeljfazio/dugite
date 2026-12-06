//! Pointer addresses in transaction outputs, per decoder version.
//!
//! cardano-ledger `95b369053fd32422695a81fb7d5289d6dd35eee2`:
//!
//! * `Cardano/Ledger/Address.hs` `fromCborBothAddr` (L455-470): version >= 9 reads the pointer
//!   with `decodePtr` (strict), versions 7 and 8 with `decodePtrLenient`, and below 7 the backwards
//!   decoder (`decodeAddrStateLenientT True True`, lenient too).
//! * `decodePtr` (L773-777): `decodeVariableLengthWord32` for the slot, `decodeVariableLengthWord16`
//!   for the transaction and certificate indices (L832-870): at most 5 / 3 bytes, a continuation
//!   bit on the last byte fails ("too many bytes"), and a full-length encoding must start with
//!   `0b1000_xxxx` / `0b1000_00xx` ("More than 32bits / 16bits was supplied").
//! * `decodePtrLenient` (L783-789) reads three `Word64` varints (`decodeVariableLengthWord64`, the
//!   accumulator wraps), and `mkPtrNormalized` (`Credential.hs` L279-286) turns the whole pointer
//!   into `(0, 0, 0)` when the slot is above `Word32` or an index above `Word16`.
//!
//! So Shelley..Babbage never refuse a pointer for its size (mainnet carries such addresses);
//! they store the normalised pointer, and Conway and Dijkstra refuse out-of-range ones.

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

/// A mainnet pointer address (payment key hash `aa..`) with the three pointer fields spelled by
/// the given raw varint bytes.
fn pointer_addr(slot: &[u8], tx: &[u8], cert: &[u8]) -> Vec<u8> {
    let mut a = vec![0x41];
    a.extend([0xaa; 28]);
    a.extend_from_slice(slot);
    a.extend_from_slice(tx);
    a.extend_from_slice(cert);
    a
}

fn bstr(b: &[u8]) -> Vec<u8> {
    let mut v = vec![0x58, b.len() as u8];
    v.extend_from_slice(b);
    v
}

fn legacy_output(addr: &[u8]) -> Vec<u8> {
    let mut o = vec![0x82];
    o.extend(bstr(addr));
    o.extend([0x1a, 0x00, 0x0f, 0x42, 0x40]);
    o
}

fn body(output: &[u8]) -> Vec<u8> {
    let mut b = vec![0xa4, 0x00, 0x80, 0x01, 0x81];
    b.extend_from_slice(output);
    b.extend([0x02, 0x00, 0x03, 0x00]);
    b
}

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

/// (HFC tx era id, block vector, strict pointer?)
const ERAS: &[(u16, &str, bool)] = &[
    (1, "shelley", false),
    (3, "mary", false),
    (4, "alonzo", false),
    (5, "babbage", false),
    (6, "conway", true),
];

/// What every era must do with `addr`: `None` = refuse, `Some(p)` = accept with the stored
/// pointer `p`, per strictness.
fn check(
    label: &str,
    addr: &[u8],
    lenient: Option<(u64, u64, u64)>,
    strict: Option<(u64, u64, u64)>,
) {
    let b = body(&legacy_output(addr));
    for &(era_id, vector, is_strict) in ERAS {
        let expected = if is_strict { strict } else { lenient };
        let what = format!("{label}, era {era_id}");
        let tx = decode_transaction(era_id, &standalone(era_id, &b));
        let blk = block(vector, &b);
        let full = decode_block(&blk);
        let minimal = decode_block_minimal(&blk);
        match expected {
            None => {
                assert!(tx.is_err(), "{what}: tx submission must refuse");
                assert!(full.is_err(), "{what}: decode_block must refuse");
                assert!(minimal.is_err(), "{what}: decode_block_minimal must refuse");
            }
            Some((s, t, c)) => {
                let tx = tx.unwrap_or_else(|e| panic!("{what}: tx refused: {e}"));
                let blk = full.unwrap_or_else(|e| panic!("{what}: block refused: {e}"));
                minimal.unwrap_or_else(|e| panic!("{what}: minimal refused: {e}"));
                for a in [
                    &tx.body.outputs[0].address,
                    &blk.transactions[0].body.outputs[0].address,
                ] {
                    match a {
                        Address::Pointer(p) => assert_eq!(
                            (p.pointer.slot, p.pointer.tx_index, p.pointer.cert_index),
                            (s, t, c),
                            "{what}: stored pointer"
                        ),
                        other => panic!("{what}: not a pointer: {other:?}"),
                    }
                }
            }
        }
    }
}

#[test]
fn an_in_range_pointer_is_the_same_in_every_era() {
    check(
        "5/1/2",
        &pointer_addr(&[0x05], &[0x01], &[0x02]),
        Some((5, 1, 2)),
        Some((5, 1, 2)),
    );
    // u32::MAX slot (5 bytes, first byte 0x8F), u16::MAX indices (3 bytes, first byte 0x83)
    let max = pointer_addr(
        &[0x8f, 0xff, 0xff, 0xff, 0x7f],
        &[0x83, 0xff, 0x7f],
        &[0x83, 0xff, 0x7f],
    );
    check(
        "max in range",
        &max,
        Some((u64::from(u32::MAX), 65535, 65535)),
        Some((u64::from(u32::MAX), 65535, 65535)),
    );
    // leading 0x80 groups are legal, below the full length no first-byte check applies
    check(
        "padded 80 05",
        &pointer_addr(&[0x80, 0x05], &[0x80, 0x80, 0x01], &[0x00]),
        Some((5, 1, 0)),
        Some((5, 1, 0)),
    );
}

#[test]
fn an_out_of_range_pointer_is_normalised_below_conway_and_refused_from_conway() {
    let z = Some((0, 0, 0));
    // slot 2^32: five bytes, first byte 0x90 (above the 0b1000_xxxx window)
    check(
        "slot 2^32",
        &pointer_addr(&[0x90, 0x80, 0x80, 0x80, 0x00], &[0x01], &[0x02]),
        z,
        None,
    );
    // a six byte slot
    check(
        "six byte slot",
        &pointer_addr(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x05], &[0x01], &[0x02]),
        Some((5, 1, 2)),
        None,
    );
    // tx index 65536: three bytes, first byte 0x84
    check(
        "tx index 65536",
        &pointer_addr(&[0x05], &[0x84, 0x80, 0x00], &[0x02]),
        z,
        None,
    );
    // cert index four bytes
    check(
        "four byte cert index",
        &pointer_addr(&[0x05], &[0x01], &[0x80, 0x80, 0x80, 0x02]),
        Some((5, 1, 2)),
        None,
    );
    // a valid slot with an out-of-range index: the WHOLE pointer is zeroed
    check(
        "slot ok, cert index 70000",
        &pointer_addr(&[0x07], &[0x01], &[0x84, 0xa2, 0x70]),
        z,
        None,
    );
}

#[test]
fn a_pointer_cut_short_is_refused_in_every_era() {
    // the last varint never terminates
    check(
        "unterminated",
        &pointer_addr(&[0x05], &[0x01], &[0x82]),
        None,
        None,
    );
    check(
        "missing indices",
        &pointer_addr(&[0x05], &[], &[]),
        None,
        None,
    );
}

/// The stored address bytes are the re-encoding of the stored pointer, as Haskell's
/// `cAddrNormalized` (`compactAddr` of the normalised `Addr`, L465-469).
#[test]
fn the_stored_address_is_the_re_encoding_of_the_normalised_pointer() {
    let addr = pointer_addr(&[0x90, 0x80, 0x80, 0x80, 0x00], &[0x01], &[0x02]);
    let b = body(&legacy_output(&addr));
    let tx = decode_transaction(5, &standalone(5, &b)).unwrap();
    assert_eq!(
        tx.body.outputs[0].address.to_bytes(),
        pointer_addr(&[0x00], &[0x00], &[0x00])
    );
}

/// Eleven varint bytes for the slot: the leading group `1` is shifted out of the `Word64`
/// accumulator (`decodeVariableLengthWord64`, `shiftL` drops the high bits), leaving 5. Below
/// Conway that is the pointer `(5, 1, 2)`; Conway's `decodeVariableLengthWord32` refuses a
/// sixth byte.
#[test]
fn an_eleven_byte_slot_wraps_below_conway_and_is_refused_in_conway() {
    let mut slot = vec![0x81];
    slot.extend([0x80; 9]);
    slot.push(0x05);
    assert_eq!(slot.len(), 11);
    check(
        "11-byte slot wraps to 5",
        &pointer_addr(&slot, &[0x01], &[0x02]),
        Some((5, 1, 2)),
        None,
    );
}

/// Dijkstra (decoder version 12) reads the pointer strictly, like Conway.
#[test]
fn dijkstra_reads_the_pointer_strictly() {
    let ok = body(&legacy_output(&pointer_addr(&[0x05], &[0x01], &[0x02])));
    assert!(decode_transaction(7, &standalone(7, &ok)).is_ok());
    for (label, addr) in [
        (
            "slot 2^32",
            pointer_addr(&[0x90, 0x80, 0x80, 0x80, 0x00], &[0x01], &[0x02]),
        ),
        (
            "six byte slot",
            pointer_addr(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x05], &[0x01], &[0x02]),
        ),
        (
            "tx index 65536",
            pointer_addr(&[0x05], &[0x84, 0x80, 0x00], &[0x02]),
        ),
        (
            "four byte cert index",
            pointer_addr(&[0x05], &[0x01], &[0x80, 0x80, 0x80, 0x02]),
        ),
    ] {
        let b = body(&legacy_output(&addr));
        assert!(
            decode_transaction(7, &standalone(7, &b)).is_err(),
            "dijkstra: {label}"
        );
    }
}

/// The halt-capable path: a Conway or Dijkstra transaction SPENDS an output created before the
/// pointer rule (its `raw_cbor` is re-read when phase 2 resolves the UTxO). That re-decode must
/// not apply the strict pointer reader, or a mainnet UTxO holding an out-of-range pointer
/// would refuse the spending transaction. It reads leniently and normalises to `(0,0,0)`, with
/// or without junk after the address.
#[test]
fn re_decoding_a_stored_output_with_an_out_of_range_pointer_normalises_in_every_era() {
    let mut cases = vec![
        pointer_addr(&[0x90, 0x80, 0x80, 0x80, 0x00], &[0x01], &[0x02]),
        pointer_addr(&[0x07], &[0x84, 0x80, 0x00], &[0x02]),
        pointer_addr(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x05], &[0x01], &[0x02]),
    ];
    let with_junk: Vec<Vec<u8>> = cases
        .iter()
        .map(|a| {
            let mut a = a.clone();
            a.extend([0xff, 0xee]);
            a
        })
        .collect();
    cases.extend(with_junk);
    for (i, addr) in cases.iter().enumerate() {
        for era_id in [2u16, 3, 4, 5, 6, 7] {
            let o = dugite_serialization::decode_transaction_output(era_id, &legacy_output(addr))
                .unwrap_or_else(|e| panic!("case {i}, era {era_id}: {e}"));
            match &o.address {
                Address::Pointer(p) => {
                    let got = (p.pointer.slot, p.pointer.tx_index, p.pointer.cert_index);
                    // the six-byte slot below 2^32 keeps its value (5); the others normalise
                    let expected = if i % 3 == 2 { (5, 1, 2) } else { (0, 0, 0) };
                    assert_eq!(got, expected, "case {i}, era {era_id}");
                }
                other => panic!("case {i}, era {era_id}: {other:?}"),
            }
        }
    }
}
