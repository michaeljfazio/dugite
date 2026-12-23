//! What the ChainSync client reads of a header, from real headers of every era.

use dugite_primitives::era::Era;
use dugite_primitives::hash::blake2b_256;

use super::wire_header::{Unreadable, WireHeader};

/// The genesis boundary block's header, as a cardano-node on preprod sends it.
const PREPROD_GENESIS_EBB: &str = "82008282001853d818584c\
    85015820d4b8de7a11d929a323373cbab6c1a9bdc931beffff11db111cf9d57356ee\
    19375820afc0da64183bf2664f3d4eec7238d524ba607faeeab24fc100eb861dba69\
    971b8200810081a0";

/// The index in ChainSync's envelope, the era and a block of it. The repository has no
/// Allegra block; its header has Mary's form.
const ERAS: [(u8, Era, &str); 7] = [
    (1, Era::Shelley, "shelley"),
    (2, Era::Allegra, "mary"),
    (3, Era::Mary, "mary"),
    (4, Era::Alonzo, "alonzo"),
    (5, Era::Babbage, "babbage"),
    (6, Era::Conway, "conway"),
    (7, Era::Dijkstra, "conway"),
];

/// The bytes of the header of a stored block.
fn header_of(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/../dugite-serialization/tests/test_vectors/{name}.hex",
        env!("CARGO_MANIFEST_DIR")
    );
    let block = hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap();
    let mut d = minicbor::Decoder::new(&block);
    d.array().unwrap();
    d.u64().unwrap();
    d.array().unwrap();
    let start = d.position();
    d.skip().unwrap();
    block[start..d.position()].to_vec()
}

fn wrap(index: u8, header: &[u8]) -> Vec<u8> {
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(2).unwrap().u8(index).unwrap();
    e.tag(minicbor::data::Tag::new(24)).unwrap();
    e.bytes(header).unwrap();
    e.into_writer()
}

/// Everything read is of the one header, and its hash is that of the bytes inside the
/// envelope.
#[test]
fn a_header_of_each_era_is_read_whole() {
    for (index, era, name) in ERAS {
        let bytes = header_of(name);
        let read = WireHeader::read(&wrap(index, &bytes), 0).unwrap();
        let header = read.header.as_ref().expect("not Byron");
        assert_eq!(read.era, era, "{name}");
        assert_eq!(read.size, bytes.len() as u64, "{name}");
        assert_eq!(read.facts.hash, *blake2b_256(&bytes).as_bytes(), "{name}");
        assert_eq!(read.facts.hash, *header.header_hash.as_bytes(), "{name}");
        assert_eq!(read.body_size(), Some(header.body_size), "{name}");
        assert!(!read.facts.byron && !read.facts.byron_ebb, "{name}");

        // Number, slot and parent are the first fields of the header's body.
        let mut d = minicbor::Decoder::new(&bytes);
        d.array().unwrap();
        d.array().unwrap();
        assert_eq!(read.facts.block_no, d.u64().unwrap(), "{name}");
        assert_eq!(read.facts.slot, d.u64().unwrap(), "{name}");
        // The Alonzo block is the first of its chain: its parent is null, which is read
        // as 32 zero bytes. A parent written as such bytes does not decode.
        let first = d.datatype().unwrap() == minicbor::data::Type::Null;
        assert_eq!(first, name == "alonzo", "{name}");
        if first {
            assert_eq!(read.facts.prev_hash, [0; 32], "{name}");
            let at = d.position();
            let zeros = [&[0x58, 32][..], &[0; 32]].concat();
            let written = put(&bytes, &(at..at + 1), &zeros);
            assert!(WireHeader::read(&wrap(index, &written), 0).is_err());
        } else {
            assert_eq!(read.facts.prev_hash, d.bytes().unwrap(), "{name}");
        }
    }
}

/// An envelope that is not exactly `[era, #6.24(header)]` with one whole header in it is
/// no header, in every era. One reader that is laxer than another would let a peer send
/// two headers in one.
#[test]
fn an_envelope_with_anything_else_in_it_is_refused() {
    for (index, _, name) in ERAS {
        let header = header_of(name);
        let good = wrap(index, &header);
        assert!(WireHeader::read(&good, 0).is_ok(), "control: {name}");
        let edited = |edit: &dyn Fn(&mut Vec<u8>)| {
            let mut wire = good.clone();
            edit(&mut wire);
            wire
        };
        let junk_inside = wrap(index, &[&header[..], &[0xf6]].concat());
        let two = wrap(index, &header.repeat(2));
        let cut = wrap(index, &header[..header.len() - 1]);
        // `[era, #6.24((_ header))]`: the bytes in chunks.
        let mut e = minicbor::Encoder::new(Vec::new());
        e.array(2).unwrap().u8(index).unwrap();
        e.tag(minicbor::data::Tag::new(24)).unwrap();
        e.begin_bytes().unwrap().bytes(&header).unwrap();
        e.end().unwrap();
        for (what, wire) in [
            ("a byte after it", edited(&|w| w.push(0))),
            ("three elements", {
                edited(&|w| {
                    w[0] = 0x83;
                    w.push(0);
                })
            }),
            ("one element", edited(&|w| w[0] = 0x81)),
            ("an open list", {
                edited(&|w| {
                    w[0] = 0x9f;
                    w.push(0xff);
                })
            }),
            ("another tag", edited(&|w| w[3] = 25)),
            ("no tag", edited(&|w| drop(w.drain(2..4)))),
            ("a negative era", edited(&|w| w[1] = 0x20)),
            ("a byte after the header", junk_inside),
            ("two headers", two),
            ("a header cut short", cut),
            ("bytes in chunks", e.into_writer()),
            ("no envelope", header.clone()),
            ("nothing", vec![]),
        ] {
            assert!(WireHeader::read(&wire, 0).is_err(), "{name}: {what}");
        }
    }
    let unknown = WireHeader::read(&wrap(8, &header_of("conway")), 0);
    assert!(matches!(unknown, Err(Unreadable::Era(8))), "{unknown:?}");
}

/// Byron's hash is of `[kind, header]`, not of the header alone or of the envelope.
#[test]
fn the_genesis_boundary_block_of_preprod_is_read() {
    let wire = hex::decode(PREPROD_GENESIS_EBB).unwrap();
    for epoch_length in [0, 21_600] {
        let read = WireHeader::read(&wire, epoch_length).unwrap();
        assert_eq!(read.era, Era::Byron);
        assert_eq!((read.facts.slot, read.facts.block_no), (0, 0));
        assert!(read.facts.byron && read.facts.byron_ebb);
        assert_eq!(
            hex::encode(read.facts.hash),
            "9ad7ff320c9cf74e0f5ee78d22a85ce42bb0a487d0506bf60cfb5a91ea4497d2"
        );
        assert_eq!(
            hex::encode(read.facts.prev_hash),
            "d4b8de7a11d929a323373cbab6c1a9bdc931beffff11db111cf9d57356ee1937"
        );
        assert_eq!(read.body_size(), None);
        assert!(read.header.is_none());
    }
}

/// `[0, [[kind, size], #6.24(header)]]` with a main block's header.
fn byron_main(kind: u8, epoch: u64, slot: u64) -> Vec<u8> {
    let mut h = minicbor::Encoder::new(Vec::new());
    // [magic, parent, body proof, [[epoch, slot], issuer, [difficulty], signature], extra]
    h.array(5).unwrap().u64(764_824_073).unwrap();
    h.bytes(&[1; 32]).unwrap().bytes(&[0; 32]).unwrap();
    h.array(4).unwrap();
    h.array(2).unwrap().u64(epoch).unwrap().u64(slot).unwrap();
    h.bytes(&[0; 64]).unwrap();
    h.array(1).unwrap().u64(9).unwrap();
    h.bytes(&[0; 64]).unwrap().map(0).unwrap();
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(2).unwrap().u8(0).unwrap().array(2).unwrap();
    e.array(2).unwrap().u8(kind).unwrap().u32(0).unwrap();
    e.tag(minicbor::data::Tag::new(24)).unwrap();
    e.bytes(&h.into_writer()).unwrap();
    e.into_writer()
}

#[test]
fn the_slot_of_a_byron_block_counts_from_its_epoch() {
    for (epoch_length, slot) in [(0, 7 * 21_600 + 123), (200, 7 * 200 + 123)] {
        let read = WireHeader::read(&byron_main(1, 7, 123), epoch_length).unwrap();
        assert_eq!((read.facts.slot, read.facts.block_no), (slot, 9));
        assert_eq!(read.facts.prev_hash, [1; 32]);
        assert!(read.facts.byron && !read.facts.byron_ebb);
    }
    // The other kind has another header, there is no third one, and a slot past the
    // last number is none.
    assert!(matches!(
        WireHeader::read(&byron_main(0, 7, 123), 0),
        Err(Unreadable::Byron)
    ));
    assert!(WireHeader::read(&byron_main(2, 7, 123), 0).is_err());
    assert!(WireHeader::read(&byron_main(1, u64::MAX, 0), 0).is_err());
}
