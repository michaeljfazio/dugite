//! What the ChainSync client reads of a header, from real headers of every era.

use dugite_primitives::era::Era;
use dugite_primitives::hash::blake2b_256;

use super::wire_header::{byron_block_size, Unreadable, WireHeader};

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
    (7, Era::Dijkstra, "dijkstra"),
];

/// The bytes of the header of a stored block.
fn header_of(name: &str) -> Vec<u8> {
    let tests = concat!(env!("CARGO_MANIFEST_DIR"), "/../dugite-serialization/tests");
    let block = if name == "dijkstra" {
        std::fs::read(format!("{tests}/fixtures/dijkstra/dijkstra_131760020.cbor")).unwrap()
    } else {
        let path = format!("{tests}/test_vectors/{name}.hex");
        hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap()
    };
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
/// envelope (of the parts of them that Dijkstra hashes).
#[test]
fn a_header_of_each_era_is_read_whole() {
    for (index, era, name) in ERAS {
        let bytes = header_of(name);
        let read = WireHeader::read(&wrap(index, &bytes), 0).unwrap();
        let header = read.header.as_ref().expect("not Byron");
        assert_eq!(read.era, era, "{name}");
        if era == Era::Dijkstra {
            // The body and the raw signature: not the array head, nor that of the bytes.
            let body = bytes.len() - 448 - 3;
            let hashed = [&bytes[1..body], &bytes[body + 3..]].concat();
            assert_eq!(read.size, hashed.len() as u64);
            assert_eq!(read.facts.hash, *blake2b_256(&hashed).as_bytes());
        } else {
            assert_eq!(read.size, bytes.len() as u64, "{name}");
            assert_eq!(read.facts.hash, *blake2b_256(&bytes).as_bytes(), "{name}");
        }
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

/// The header of mainnet's last boundary block, of epoch 175.
pub(super) const MAINNET_LAST_EBB: &str = "851a2d964a09582098e8159d0037e2393b00c452a4a0c8485480\
    524b0309d86917d801f0095a4a51582038034e46ae0d2ba0ebee09286e5d5b298496dacb9e3f18ceccdc\
    273e6c0bba1c8218af811a0039a57e81a0";

/// `[0, [[kind, size], #6.24(header)]]`.
pub(super) fn wrap_byron(kind: u8, header: &[u8]) -> Vec<u8> {
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(2).unwrap().u8(0).unwrap().array(2).unwrap();
    e.array(2).unwrap().u8(kind).unwrap().u32(647).unwrap();
    e.tag(minicbor::data::Tag::new(24)).unwrap();
    e.bytes(header).unwrap();
    e.into_writer()
}

/// The size a Byron header travels with is its block's, a boundary block's too.
#[test]
fn a_byron_header_brings_the_size_of_its_block() {
    for kind in [0, 1] {
        assert_eq!(byron_block_size(&wrap_byron(kind, &[0x80])), Some(647));
    }
    assert_eq!(byron_block_size(&wrap_byron(2, &[0x80])), None, "no kind");
    assert_eq!(byron_block_size(&[0x82, 0x06, 0xd8, 0x18, 0x40]), None);
    assert_eq!(byron_block_size(&[]), None);
}

fn preprod_byron_blocks() -> Vec<Vec<u8>> {
    include_str!("../../tests/fixtures/preprod_byron_era/preprod_byron_era.hex")
        .split_whitespace()
        .map(|line| hex::decode(line).unwrap())
        .collect()
}

/// The kind and the header of a stored block, `[kind, [header, ..]]`.
fn byron_header_of(block: &[u8]) -> (u8, &[u8]) {
    let mut d = minicbor::Decoder::new(block);
    d.array().unwrap();
    let kind = d.u8().unwrap();
    d.array().unwrap();
    let start = d.position();
    d.skip().unwrap();
    (kind, &block[start..d.position()])
}

/// The header of preprod's last Byron block: epoch 3, slot 19442, number 45.
pub(super) fn preprod_main() -> Vec<u8> {
    let blocks = preprod_byron_blocks();
    let (kind, header) = byron_header_of(blocks.last().unwrap());
    assert_eq!(kind, 1);
    header.to_vec()
}

type Item = (std::ops::Range<usize>, minicbor::data::Type);

/// Every CBOR item of the header, the outermost first: where it is, and its type.
fn items(header: &[u8]) -> Vec<Item> {
    fn walk(d: &mut minicbor::Decoder<'_>, found: &mut Vec<Item>) {
        use minicbor::data::Type;
        let (start, at) = (d.position(), found.len());
        let ty = d.datatype().unwrap();
        found.push((start..start, ty));
        let inside = match ty {
            Type::Array => d.array().unwrap().unwrap(),
            Type::Map => 2 * d.map().unwrap().unwrap(),
            _ => {
                d.skip().unwrap();
                0
            }
        };
        (0..inside).for_each(|_| walk(d, found));
        found[at].0.end = d.position();
    }
    let (mut d, mut found) = (minicbor::Decoder::new(header), Vec::new());
    walk(&mut d, &mut found);
    assert_eq!(d.position(), header.len());
    found
}

fn is_uint(ty: minicbor::data::Type) -> bool {
    use minicbor::data::Type;
    matches!(ty, Type::U8 | Type::U16 | Type::U32 | Type::U64)
}

fn is_bytes(ty: minicbor::data::Type) -> bool {
    ty == minicbor::data::Type::Bytes
}

fn uint(n: u64) -> Vec<u8> {
    minicbor::to_vec(n).unwrap()
}

fn put(header: &[u8], at: &std::ops::Range<usize>, new: &[u8]) -> Vec<u8> {
    [&header[..at.start], new, &header[at.end..]].concat()
}

/// Which items of the type can be replaced so that the header is still read. They are
/// counted within their type, in the order of the bytes.
fn replaceable(
    kind: u8,
    header: &[u8],
    ty: fn(minicbor::data::Type) -> bool,
    new: impl Fn(&[u8]) -> Vec<u8>,
) -> Vec<usize> {
    let of_type: Vec<_> = items(header).into_iter().filter(|(_, t)| ty(*t)).collect();
    assert!(!of_type.is_empty());
    (0..of_type.len())
        .filter(|i| {
            let at = &of_type[*i].0;
            let wire = wrap_byron(kind, &put(header, at, &new(&header[at.clone()])));
            match WireHeader::read(&wire, 21_600) {
                Ok(_) => true,
                Err(Unreadable::Byron) => false,
                Err(e) => panic!("{e}"),
            }
        })
        .collect()
}

/// Every header of preprod's Byron era, 42 of mainnet's main blocks and mainnet's last
/// boundary block, each with the hash that the chain has for it.
#[test]
fn real_byron_headers_are_read() {
    let mut parent: Option<[u8; 32]> = None;
    for (i, block) in preprod_byron_blocks().iter().enumerate() {
        let (kind, header) = byron_header_of(block);
        let read = WireHeader::read(&wrap_byron(kind, header), 21_600).unwrap();
        assert_eq!(read.facts.block_no, i as u64);
        assert_eq!(read.facts.byron_ebb, i == 0);
        assert!(parent.is_none_or(|p| p == read.facts.prev_hash), "{i}");
        parent = Some(read.facts.hash);
    }
    assert_eq!(
        hex::encode(parent.unwrap()),
        "45899e8002b27df291e09188bfe3aeb5397ac03546a7d0ead93aa2500860f1af"
    );

    let mainnet = include_str!(
        "../../../dugite-serialization/tests/fixtures/byron_blocks/mainnet_tx_blocks.txt"
    );
    let mut read = 0;
    for line in mainnet.lines().filter(|l| !l.trim().is_empty()) {
        let (hash, block) = line.trim().split_once(' ').unwrap();
        let block = hex::decode(block).unwrap();
        let (kind, header) = byron_header_of(&block);
        let facts = WireHeader::read(&wrap_byron(kind, header), 0)
            .unwrap()
            .facts;
        assert_eq!(hex::encode(facts.hash), hash);
        read += 1;
    }
    assert_eq!(read, 42);

    let ebb = hex::decode(MAINNET_LAST_EBB).unwrap();
    let facts = WireHeader::read(&wrap_byron(0, &ebb), 0).unwrap().facts;
    assert_eq!((facts.slot, facts.block_no), (175 * 21_600, 3_777_918));
    assert_eq!(
        hex::encode(facts.hash),
        "a5bd93cca61f17f90d94746cacaef15c6073a335a4db4b34ac6a18e4dc781fd8"
    );
}

#[test]
fn the_slot_of_a_byron_block_counts_from_its_epoch() {
    let header = preprod_main();
    let slot = items(&header)
        .into_iter()
        .find(|(at, _)| header[at.clone()] == [0x82, 0x03, 0x19, 0x4b, 0xf2])
        .expect("[3, 19442]")
        .0;
    for (epoch_length, want) in [(0, 3 * 21_600 + 19_442), (200, 3 * 200 + 19_442)] {
        let read = WireHeader::read(&wrap_byron(1, &header), epoch_length).unwrap();
        assert_eq!((read.facts.slot, read.facts.block_no), (want, 45));
        assert!(read.facts.byron && !read.facts.byron_ebb);
    }
    // A slot past the last number is none.
    let far = put(
        &header,
        &slot,
        &[&[0x82][..], &uint(u64::MAX), &[0]].concat(),
    );
    assert!(matches!(
        WireHeader::read(&wrap_byron(1, &far), 0),
        Err(Unreadable::Byron)
    ));
}

/// The envelope takes the two kinds, a size of 32 bits and nothing after the header,
/// neither in the byte string nor behind it.
#[test]
fn a_byron_envelope_with_anything_else_in_it_is_refused() {
    let (main, ebb) = (preprod_main(), hex::decode(MAINNET_LAST_EBB).unwrap());
    for (kind, header) in [(0, &ebb), (1, &main)] {
        let good = wrap_byron(kind, header);
        // 82 00 82 82 kind 19 0287 d8 18 ..
        assert_eq!(good[..8], [0x82, 0, 0x82, 0x82, kind, 0x19, 0x02, 0x87]);
        assert!(WireHeader::read(&good, 0).is_ok(), "control: {kind}");
        let with_size = |size: &[u8]| put(&good, &(5..8), size);
        // The largest one, and one written wider than it needs.
        for size in [
            &uint(u64::from(u32::MAX))[..],
            &[0x1b, 0, 0, 0, 0, 0, 0, 0, 1],
        ] {
            assert!(WireHeader::read(&with_size(size), 0).is_ok(), "{size:x?}");
        }
        let edited = |edit: &dyn Fn(&mut Vec<u8>)| {
            let mut wire = good.clone();
            edit(&mut wire);
            wire
        };
        for (what, wire) in [
            ("a size of 33 bits", with_size(&uint(1 << 32))),
            ("a size of 64 bits", with_size(&uint(u64::MAX))),
            ("a negative size", with_size(&[0x20])),
            ("no size", {
                let mut wire = with_size(&[]);
                wire[3] = 0x81;
                wire
            }),
            ("the other kind", edited(&|w| w[4] ^= 1)),
            ("a third kind", edited(&|w| w[4] = 2)),
            ("a byte after it", edited(&|w| w.push(0))),
            ("another tag", edited(&|w| w[9] = 25)),
            ("no tag", edited(&|w| drop(w.drain(8..10)))),
            ("three elements", {
                edited(&|w| {
                    w[2] = 0x83;
                    w.push(0);
                })
            }),
            ("a byte after the header", {
                wrap_byron(kind, &[&header[..], &[0]].concat())
            }),
            ("two headers", wrap_byron(kind, &header.repeat(2))),
            (
                "a header cut short",
                wrap_byron(kind, &header[..header.len() - 1]),
            ),
            ("no header", wrap_byron(kind, &[])),
        ] {
            let read = WireHeader::read(&wire, 0);
            assert!(matches!(read, Err(Unreadable::Byron)), "{kind}: {what}");
        }
    }
}

/// No field may have another type, and no list another length.
#[test]
fn a_byron_header_with_a_field_of_another_type_is_refused() {
    let (main, ebb) = (preprod_main(), hex::decode(MAINNET_LAST_EBB).unwrap());
    for (kind, header) in [(0, &ebb), (1, &main)] {
        for new in [
            &[0xf6][..],
            &[0x20],
            &[0x60],
            &[0x40],
            &[0x80],
            &[0x9f, 0xff],
        ] {
            // 0x20 is a magic in a boundary block's header, whose is signed, and 0x40 one
            // of the byte strings that may have any length.
            let taken = replaceable(kind, header, |_| true, |_| new.to_vec());
            let taken: Vec<_> = taken
                .into_iter()
                .map(|i| header[items(header)[i].0.clone()].to_vec())
                .collect();
            let want = match (new[0], kind) {
                (0x20, 0) => 1,
                (0x40, 0) => 1,
                (0x40, _) => 2,
                (0x60, 1) => 1, // the name of the software
                _ => 0,
            };
            assert_eq!(taken.len(), want, "kind {kind}, {new:x?}: {taken:x?}");
        }
        let lists = |ty: minicbor::data::Type| ty == minicbor::data::Type::Array;
        let longer = |list: &[u8]| [&[list[0] + 1][..], &list[1..], &[0]].concat();
        assert!(replaceable(kind, header, lists, longer).is_empty());
        let open = |list: &[u8]| [&[0x9f][..], &list[1..], &[0xff]].concat();
        assert!(replaceable(kind, header, lists, open).is_empty());
    }
}

/// Each number has the width that cardano-node reads, and each byte string the length.
///
/// The numbers of a main block's header, in order: magic, count of transactions, kind of
/// the SSC proof, epoch, slot, difficulty, kind of the signature, epoch of the
/// certificate, the three parts of the protocol version, software version.
///
/// The byte strings: parent, root and witnesses of the transactions, SSC, delegation,
/// update, the three keys (6, 7, 8), the two signatures, extra data.
#[test]
fn the_fields_of_a_byron_header_have_their_widths() {
    let (main, ebb) = (preprod_main(), hex::decode(MAINNET_LAST_EBB).unwrap());
    let numbers = |kind, header: &[u8], n: u64| replaceable(kind, header, is_uint, |_| uint(n));
    for (n, want) in [
        (256, &[0, 1, 3, 4, 5, 7, 8, 9, 11][..]),
        (1 << 16, &[0, 1, 3, 4, 5, 7, 11]),
        (u64::from(u32::MAX), &[0, 1, 3, 4, 5, 7, 11]),
        (1 << 32, &[3, 4, 5, 7]),
    ] {
        assert_eq!(numbers(1, &main, n), want, "{n}");
    }
    // Magic, epoch, difficulty. The magic is an Int32 here.
    assert_eq!(numbers(0, &ebb, (1 << 31) - 1), [0, 1, 2]);
    assert_eq!(numbers(0, &ebb, 1 << 31), [1, 2]);

    let bytes = |kind, header: &[u8], new: fn(&[u8]) -> Vec<u8>| {
        replaceable(kind, header, is_bytes, |old| new(&old[2..]))
    };
    let shorter = |b: &[u8]| [&[0x58, b.len() as u8 - 1][..], &b[1..]].concat();
    assert_eq!(bytes(1, &main, shorter), [3, 11]);
    assert_eq!(bytes(0, &ebb, shorter), [1]);
    // A length written wider than it needs, which only a key refuses.
    let wider = |b: &[u8]| [&[0x59, 0, b.len() as u8][..], b].concat();
    assert_eq!(bytes(1, &main, wider), [0, 1, 2, 3, 4, 5, 9, 10, 11]);
    assert_eq!(bytes(0, &ebb, wider), [0, 1]);
    let in_chunks = |b: &[u8]| [&[0x5f, 0x58, b.len() as u8][..], b, &[0xff]].concat();
    assert!(bytes(1, &main, in_chunks).is_empty());
    assert!(bytes(0, &ebb, in_chunks).is_empty());
}

/// The attributes of a main block's header must be empty. Those of a boundary block's are
/// a map with keys in order (one of them marks the genesis of a test network).
#[test]
fn the_attributes_of_a_byron_header() {
    let (main, ebb) = (preprod_main(), hex::decode(MAINNET_LAST_EBB).unwrap());
    let maps = |ty: minicbor::data::Type| ty == minicbor::data::Type::Map;
    for (attributes, in_boundary) in [
        (&b"\xa0"[..], true),
        (b"\xa1\x18\xff\x47Genesis", true),
        (b"\xa2\x01\x40\x02\x40", true),
        (b"\xa2\x02\x40\x01\x40", false),
        (b"\xa2\x01\x40\x01\x40", false),
        (b"\xa1\x19\x01\x00\x40", false),
        (b"\xa1\x01\x00", false),
        (b"\xbf\xff", false),
    ] {
        let new = |_: &[u8]| attributes.to_vec();
        let taken = replaceable(0, &ebb, maps, new);
        assert_eq!(!taken.is_empty(), in_boundary, "{attributes:x?}");
        let taken = replaceable(1, &main, maps, new);
        assert_eq!(!taken.is_empty(), attributes == b"\xa0", "{attributes:x?}");
    }
}

/// The SSC proof has two hashes, or one if it is of certificates. preprod's all are.
#[test]
fn the_kinds_of_an_ssc_proof() {
    let main = preprod_main();
    let ssc = items(&main)
        .into_iter()
        .find(|(at, _)| main[at.clone()].starts_with(&[0x82, 0x03, 0x58, 0x20]))
        .expect("[3, hash]")
        .0;
    for (kind, hashes, good) in [
        (0, 2, true),
        (1, 2, true),
        (2, 2, true),
        (3, 1, true),
        (0, 1, false),
        (3, 2, false),
        (4, 1, false),
        (4, 2, false),
    ] {
        let mut proof = vec![0x81 + hashes, kind];
        (0..hashes).for_each(|_| proof.extend([0x41, 0]));
        let read = WireHeader::read(&wrap_byron(1, &put(&main, &ssc, &proof)), 0);
        assert_eq!(read.is_ok(), good, "[{kind}, {hashes} hashes]");
    }
}

/// Every Byron header of a real chain is read, with the parent and the number that follow
/// from the one before it. To run it, on a mainnet or preprod database, which is only read:
///
/// ```text
/// DUGITE_BYRON_DB=<dir with immutable/> cargo nextest run --release -p dugite-node \
///   --run-ignored only --no-capture -E 'test(every_byron_header_of_a_real_chain)'
/// ```
#[test]
#[ignore = "needs an ImmutableDB from genesis: set DUGITE_BYRON_DB"]
fn every_byron_header_of_a_real_chain_is_read() {
    let dir = std::env::var_os("DUGITE_BYRON_DB").expect("NOT RUN: set DUGITE_BYRON_DB");
    let immutable = std::path::Path::new(&dir).join("immutable");
    let (mut main, mut boundary, mut later) = (0u64, 0u64, false);
    let mut parent: Option<[u8; 32]> = None;
    let end = crate::mithril::replay_from_chunk_files(&immutable, 0, 21_600, |block| {
        if block[1] > 1 {
            later = true;
            anyhow::bail!("the Byron era is over");
        }
        let (kind, header) = byron_header_of(block);
        let facts = WireHeader::read(&wrap_byron(kind, header), 21_600)
            .unwrap_or_else(|e| panic!("after {main} main blocks: {e}: {}", hex::encode(header)))
            .facts;
        assert!(
            parent.is_none_or(|p| p == facts.prev_hash),
            "a gap at {main}"
        );
        parent = Some(facts.hash);
        if kind == 0 {
            boundary += 1;
        } else {
            main += 1;
        }
        assert_eq!(facts.block_no, main);
        Ok(())
    });
    assert!(later, "the chain ends inside the Byron era: {end:?}");
    assert!(main > 0 && boundary > 0);
    println!("{main} main and {boundary} boundary headers read");
}
