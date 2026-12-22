//! The header ChainSync serves for a block is the block's exact original header bytes, in every
//! indefinite form the decoder accepts.
//!
//! A structural skip stops at the `9f ff` of a break-first `RecD` record, so serving the result
//! would hand a peer a truncated header (`8206d818429fff`) that does not decode. The header is
//! measured by the same version-aware logic as the decoder.

use dugite_network::protocol::chainsync::server::extract_header_for_chainsync;
use dugite_primitives::hash::blake2b_256;
use dugite_serialization::{block_header_span, decode_block, decode_wire_wrapped_block_header};

fn vector(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/../dugite-serialization/tests/test_vectors/{name}.hex",
        env!("CARGO_MANIFEST_DIR")
    );
    hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap()
}

/// Rewrite the header of `full` to indefinite form `form`, returning the new block and its
/// header bytes. Both bodies (TPraos 15 fields, Praos 10 fields) are field-reading: `9f <fields>
/// ff`. The TPraos header record is too (`9f <body> <sig> ff`); the Praos one is `RecD` below
/// decoder version 12 (`9f ff <body> <sig>`).
/// Form 0 rewrites the body, 1 the header record around a definite body, 2 both.
fn rewrite(full: &[u8], form: usize) -> (Vec<u8>, Vec<u8>) {
    let (hs, he) = block_header_span(full).expect("the fixture's header");
    let header = &full[hs..he];
    assert_eq!(header[0], 0x82);
    let body_len =
        dugite_serialization::haskell_snapshot::cbor_utils::skip_cbor_value(&header[1..]).unwrap();
    let body = &header[1..1 + body_len];
    let sig = &header[1 + body_len..];
    let tpraos = body[0] == 0x8f;
    assert!(tpraos || body[0] == 0x8a);
    let fields = &body[1..];
    let indef_body = [&[0x9f][..], fields, &[0xff]].concat();
    let (open, close): (&[u8], &[u8]) = if tpraos {
        (&[0x9f], &[0xff])
    } else {
        (&[0x9f, 0xff], &[])
    };
    let new_header = match form {
        0 => [&[0x82][..], &indef_body, sig].concat(),
        1 => [open, body, sig, close].concat(),
        _ => [open, &indef_body, sig, close].concat(),
    };
    ([&full[..hs], &new_header, &full[he..]].concat(), new_header)
}

/// The payload of `[hfc, #6.24(bstr)]`.
fn tag24_payload(served: &[u8]) -> Vec<u8> {
    let mut d = minicbor::Decoder::new(served);
    d.array().unwrap();
    d.u8().unwrap();
    d.tag().unwrap();
    d.bytes().unwrap().to_vec()
}

#[test]
fn the_served_header_is_the_original_header_in_every_form() {
    let mut served_forms = 0;
    for name in ["shelley", "mary", "alonzo", "babbage", "conway"] {
        let full = vector(name);
        let (_, original) = {
            let (hs, he) = block_header_span(&full).unwrap();
            (0, full[hs..he].to_vec())
        };
        let mut cases = vec![(full.clone(), original)];
        cases.extend((0..3).map(|f| rewrite(&full, f)));
        for (i, (block, header)) in cases.into_iter().enumerate() {
            let served =
                extract_header_for_chainsync(&block).unwrap_or_else(|e| panic!("{name}/{i}: {e}"));
            assert_eq!(tag24_payload(&served), header, "{name}/{i}: served bytes");
            let decoded = decode_wire_wrapped_block_header(&served)
                .unwrap_or_else(|e| panic!("{name}/{i}: the served header does not decode: {e}"));
            assert_eq!(decoded.header_hash, blake2b_256(&header), "{name}/{i}");
            let from_block = decode_block(&block).unwrap_or_else(|e| panic!("{name}/{i}: {e}"));
            assert_eq!(
                decoded.header_hash, from_block.header.header_hash,
                "{name}/{i}: same hash as the stored block"
            );
            served_forms += 1;
        }
    }
    assert_eq!(served_forms, 20);
}

/// Cuts the block size out of a Byron header `[0, [[0 | 1, size], #6.24(header)]]`.
fn without_byron_size(wire: &[u8]) -> (u64, Vec<u8>) {
    let mut d = minicbor::Decoder::new(wire);
    assert_eq!(d.array().unwrap(), Some(2));
    assert_eq!(d.u64().unwrap(), 0, "the HFC index of Byron");
    assert_eq!(d.array().unwrap(), Some(2));
    assert_eq!(d.array().unwrap(), Some(2));
    d.u64().unwrap(); // 0 boundary block, 1 main block
    let start = d.position();
    let size = d.u64().unwrap();
    let rest = [&wire[..start], &wire[d.position()..]].concat();
    (size, rest)
}

/// The header served for a block has cardano-node's bytes, in every era.
///
/// The size in a Byron header is "used only for the block fetch client"
/// (`byronHeaderBlockSizeHint`). A golden header comes from `getHeader`, which
/// estimates it: the block without its two bytes of `[0 | 1, block]`, plus 9. A
/// serving cardano-node reads it from the store instead: the length of the stored
/// block, with those two bytes (`ImmutableDB/Impl/Iterator.hs` `readNestedCtxt`).
#[test]
fn the_served_header_is_cardano_nodes_in_every_era() {
    let golden = include_str!("fixtures/cardano_node_headers.txt");
    let mut eras = Vec::new();
    for line in golden.lines().filter(|l| !l.starts_with('#')) {
        let [era, block, header] = line.split(' ').collect::<Vec<_>>()[..] else {
            panic!("three fields: {line}");
        };
        if block == "-" {
            continue;
        }
        let (block, header) = (hex::decode(block).unwrap(), hex::decode(header).unwrap());
        let served = extract_header_for_chainsync(&block).unwrap();
        if era.starts_with("Byron") {
            let (golden_size, golden) = without_byron_size(&header);
            assert_eq!(golden_size, block.len() as u64 - 2 + 9, "{era}");
            let (size, served) = without_byron_size(&served);
            assert_eq!(hex::encode(served), hex::encode(golden), "{era}");
            assert_eq!(size, block.len() as u64, "{era}");
        } else {
            assert_eq!(hex::encode(served), hex::encode(header), "{era}");
        }
        eras.push(era);
    }
    assert_eq!(
        eras,
        [
            "Byron_EBB",
            "Byron_regular",
            "Shelley",
            "Allegra",
            "Mary",
            "Alonzo",
            "Babbage",
            "Conway"
        ]
    );
}

/// The first header of preprod, a boundary block, as a public cardano-node relay
/// sent it (3.139.241.28:3001, 2026-05-23): byte for byte what we serve for the
/// stored block, its size included.
#[test]
fn the_first_header_of_preprod_is_the_one_a_relay_sent() {
    let sent = "82008282001853d818584c\
                85015820d4b8de7a11d929a323373cbab6c1a9bdc931beffff11db111cf9d57356ee\
                19375820afc0da64183bf2664f3d4eec7238d524ba607faeeab24fc100eb861dba69\
                971b8200810081a0";
    let era =
        include_str!("../../dugite-node/tests/fixtures/preprod_byron_era/preprod_byron_era.hex");
    let block = hex::decode(era.lines().next().unwrap()).unwrap();
    assert_eq!(
        hex::encode(extract_header_for_chainsync(&block).unwrap()),
        sent
    );
}
