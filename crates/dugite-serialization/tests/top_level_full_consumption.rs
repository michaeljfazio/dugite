//! A top-level block, header or transaction must be consumed entirely.
//!
//! Haskell decodes each of them from an exact byte string and fails when bytes remain:
//! - `cardano-ledger-binary` `decodeFullDecoder` (`Cardano/Ledger/Binary/Decoding.hs`,
//!   cardano-ledger 95b369053fd3) returns `DecoderErrorLeftover` unless the leftover is null;
//! - ouroboros-network `fromSerialised` (`Ouroboros/Network/Block.hs`, the decoder behind
//!   `unwrapCBORinCBOR`) fails with "trailing bytes in CBOR-in-CBOR". Consensus decodes a
//!   BlockFetch block (`decodeDiskHfcBlock`), a ChainSync header and a GenTx through it;
//! - ouroboros-consensus ImmutableDB/VolatileDB `parseBlock` throws `TrailingDataError` when a
//!   block read from its exact index slice leaves bytes over.
//!
//! Every entry point is driven with a real fixture followed by a stray byte, a stray break, a
//! stray null and a complete trailing CBOR item, and each must fail with
//! `SerializationError::Leftover`.

use dugite_serialization::{
    decode_block, decode_block_minimal, decode_transaction, decode_transaction_for_era,
    decode_wire_wrapped_block_header, decode_wrapped_block_header, SerializationError,
};

fn hex_file(rel: &str) -> Vec<u8> {
    let path = format!("{}/tests/{rel}", env!("CARGO_MANIFEST_DIR"));
    hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap()
}

/// A Shelley-family fixture block by name; "allegra" is the Mary block re-tagged as Allegra.
fn vector(name: &str) -> Vec<u8> {
    if name == "allegra" {
        let mut b = hex_file("test_vectors/mary.hex");
        assert_eq!(&b[..2], &[0x82, 0x04], "the Mary fixture's storage era tag");
        b[1] = 0x03;
        return b;
    }
    hex_file(&format!("test_vectors/{name}.hex"))
}

/// A stray uint, a stray break, a stray null and a complete trailing item.
const TRAILING: [&[u8]; 4] = [&[0x00], &[0xff], &[0xf6], &[0x82, 0x00, 0x00]];

/// (fixture, wire HFC era index of the block's transactions). "allegra" is the Mary
/// fixture with its storage era tag set to 3: the repository has no real Allegra block, and
/// this one's transactions carry no multi-asset value, so it decodes as Allegra.
const SHELLEY_FAMILY: [(&str, u16); 6] = [
    ("shelley", 1),
    ("allegra", 2),
    ("mary", 3),
    ("alonzo", 4),
    ("babbage", 5),
    ("conway", 6),
];

fn assert_leftover<T: std::fmt::Debug>(r: Result<T, SerializationError>, what: &str) {
    match r {
        Err(e) if e.is_leftover() => {}
        other => panic!("{what}: expected a Leftover error, got {other:?}"),
    }
}

fn block_fixtures() -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<(String, Vec<u8>)> = SHELLEY_FAMILY
        .iter()
        .map(|(n, _)| (n.to_string(), vector(n)))
        .collect();
    for i in 1..=8 {
        let name = format!("pallas_byron{i}");
        v.push((
            name.clone(),
            hex_file(&format!("fixtures/byron_blocks/{name}.hex")),
        ));
    }
    v
}

#[test]
fn a_block_with_trailing_bytes_is_refused_in_every_era() {
    for (name, block) in block_fixtures() {
        let full = decode_block(&block).unwrap_or_else(|e| panic!("{name}: exact block: {e}"));
        assert_eq!(full.raw_cbor.as_deref(), Some(&block[..]), "{name}");
        decode_block_minimal(&block).unwrap_or_else(|e| panic!("{name}: exact minimal: {e}"));
        for t in TRAILING {
            let mut v = block.clone();
            v.extend_from_slice(t);
            assert_leftover(decode_block(&v), &format!("{name} + {t:02x?} (full)"));
            assert_leftover(
                decode_block_minimal(&v),
                &format!("{name} + {t:02x?} (minimal)"),
            );
        }
    }
}

#[test]
fn a_transaction_with_trailing_bytes_is_refused_in_every_era() {
    let mut checked = 0;
    for (name, era_id) in SHELLEY_FAMILY {
        let block = decode_block(&vector(name)).unwrap();
        for (i, tx) in block.transactions.iter().enumerate() {
            let raw = tx.raw_cbor.as_deref().expect("a block tx keeps its bytes");
            let exact = decode_transaction(era_id, raw)
                .unwrap_or_else(|e| panic!("{name} tx {i}: exact tx: {e}"));
            assert_eq!(exact.hash, tx.hash, "{name} tx {i}");
            decode_transaction_for_era(block.era, raw)
                .unwrap_or_else(|e| panic!("{name} tx {i}: exact tx (for_era): {e}"));
            for t in TRAILING {
                let mut v = raw.to_vec();
                v.extend_from_slice(t);
                assert_leftover(
                    decode_transaction(era_id, &v),
                    &format!("{name} tx {i} + {t:02x?}"),
                );
                assert_leftover(
                    decode_transaction_for_era(block.era, &v),
                    &format!("{name} tx {i} + {t:02x?} (for_era)"),
                );
            }
            checked += 1;
        }
    }
    assert!(checked > 0, "the fixtures carry transactions");
}

/// The header bytes of a Shelley-family fixture block.
fn header_of(full: &[u8]) -> Vec<u8> {
    let mut d = minicbor::Decoder::new(full);
    d.array().unwrap();
    d.u64().unwrap();
    d.array().unwrap();
    let s = d.position();
    d.skip().unwrap();
    full[s..d.position()].to_vec()
}

/// `[era, #6.24(bstr(header))]`
fn wrap(era: u8, header: &[u8]) -> Vec<u8> {
    let mut v = vec![0x82, era, 0xd8, 0x18, 0x59];
    v.extend((header.len() as u16).to_be_bytes());
    v.extend_from_slice(header);
    v
}

/// (fixture, storage era tag, wire HFC index)
const HEADERS: [(&str, u8, u8); 6] = [
    ("shelley", 2, 1),
    ("allegra", 3, 2),
    ("mary", 4, 3),
    ("alonzo", 5, 4),
    ("babbage", 6, 5),
    ("conway", 7, 6),
];

/// Bytes after the `[era, #6.24(bytes)]` wrapper (the check in `decode_wrapped_block_header`
/// and `decode_wire_wrapped_block_header` themselves, not the era decoder's).
#[test]
fn bytes_after_the_header_wrapper_are_refused() {
    for (name, storage, wire) in HEADERS {
        let header = header_of(&vector(name));
        decode_wrapped_block_header(&wrap(storage, &header))
            .unwrap_or_else(|e| panic!("{name}: exact storage-wrapped header: {e}"));
        decode_wire_wrapped_block_header(&wrap(wire, &header))
            .unwrap_or_else(|e| panic!("{name}: exact wire-wrapped header: {e}"));
        for t in TRAILING {
            let mut outer = wrap(storage, &header);
            outer.extend_from_slice(t);
            assert_leftover(
                decode_wrapped_block_header(&outer),
                &format!("{name} storage wrapper + {t:02x?}"),
            );
            let mut outer = wrap(wire, &header);
            outer.extend_from_slice(t);
            assert_leftover(
                decode_wire_wrapped_block_header(&outer),
                &format!("{name} wire wrapper + {t:02x?}"),
            );
        }
    }
}

/// Bytes after the header INSIDE the tag-24 payload (the era header decoder's check).
#[test]
fn a_header_payload_with_trailing_bytes_is_refused() {
    for (name, storage, wire) in HEADERS {
        let header = header_of(&vector(name));
        for t in TRAILING {
            let mut h = header.clone();
            h.extend_from_slice(t);
            assert_leftover(
                decode_wrapped_block_header(&wrap(storage, &h)),
                &format!("{name} storage payload + {t:02x?}"),
            );
            assert_leftover(
                decode_wire_wrapped_block_header(&wrap(wire, &h)),
                &format!("{name} wire payload + {t:02x?}"),
            );
        }
    }
}
