//! A header carried as CBOR-in-CBOR must be consumed entirely.
//!
//! Haskell unwraps the N2N header with `unwrapCBORinCBOR` (`Shelley/Node/Serialisation.hs:167`)
//! and decodes it with `decodeFullAnnotator`; any byte left over is "trailing bytes in
//! CBOR-in-CBOR" and fails the decode. Each era tag has its own header decoder, so each one
//! is driven here with a real fixture header followed by one stray item.

use dugite_primitives::hash::blake2b_256;
use dugite_serialization::decode_wire_wrapped_block_header;

fn vector(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/test_vectors/{name}.hex",
        env!("CARGO_MANIFEST_DIR")
    );
    hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap()
}

/// The header bytes of a fixture block.
fn header_of(full: &[u8]) -> Vec<u8> {
    let mut d = minicbor::Decoder::new(full);
    d.array().unwrap();
    d.u64().unwrap();
    d.array().unwrap();
    let s = d.position();
    d.skip().unwrap();
    full[s..d.position()].to_vec()
}

/// `[hfc_index, #6.24(bstr(header))]`
fn wrap(hfc_index: u8, header: &[u8]) -> Vec<u8> {
    let mut v = vec![0x82, hfc_index, 0xd8, 0x18, 0x59];
    v.extend((header.len() as u16).to_be_bytes());
    v.extend_from_slice(header);
    v
}

/// One case per era tag: (fixture, wire HFC index of the era its header decoder serves).
/// Shelley takes the Shelley decoder, Allegra to Alonzo the Alonzo-family one, Babbage the
/// Praos one, and Conway and Dijkstra the Conway-family one.
const ERAS: [(&str, u8); 7] = [
    ("shelley", 1),
    ("mary", 2),
    ("mary", 3),
    ("alonzo", 4),
    ("babbage", 5),
    ("conway", 6),
    ("conway", 7),
];

#[test]
fn a_header_with_trailing_bytes_is_refused_in_every_era() {
    for (name, hfc) in ERAS {
        let header = header_of(&vector(name));
        let exact = decode_wire_wrapped_block_header(&wrap(hfc, &header))
            .unwrap_or_else(|e| panic!("{name} hfc {hfc}: the exact header: {e}"));
        assert_eq!(exact.header_hash, blake2b_256(&header), "{name} hfc {hfc}");
        for trailing in [&[0x00][..], &[0xff], &[0xf6], &[0x80, 0x80]] {
            let mut h = header.clone();
            h.extend_from_slice(trailing);
            assert!(
                decode_wire_wrapped_block_header(&wrap(hfc, &h)).is_err(),
                "{name} hfc {hfc}: trailing {trailing:02x?} must be refused"
            );
        }
    }
}
