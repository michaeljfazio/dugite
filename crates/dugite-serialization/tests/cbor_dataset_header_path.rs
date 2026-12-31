//! Header decode conformance against the pinned `cardano-cbor-dataset` (`header` and
//! `header_body` rules, Conway and Dijkstra), through the decoder the node uses for a header
//! it receives over ChainSync (`decode_wire_wrapped_block_header`, HFC index 6 or 7).
//!
//! The fixed-size crypto fields of a header are `decodeFixedSized` in Haskell
//! (`Decoder.hs:375-376`: `decodeBytes` then an exact length), so a header whose VRF proof,
//! keys, opcert sigma or KES signature has the wrong length is refused at decode. The VRF
//! OUTPUT is a plain `ByteString` (`DecCBOR.hs:564-565`) and is not length-checked.
//!
//! The dataset pins cardano-ledger `6176e413`, whose Praos `HeaderRaw` is a field-reading
//! `decodeRecordNamed` at every version. cardano-node 11.2.3 (cardano-protocol 0.2.0.2,
//! `Praos/BlockHeader.hs:226-233` @97ec473d) gates it: `RecD` below decoder version 12,
//! field-reading from it. Its verdicts therefore differ from the node's in one known place,
//! pinned below by name: the indefinite `9f <body> <sig> ff` samples of Conway's `header` that it
//! marks valid are invalid for 11.2.3 (#1224). `header_body` is field-reading in both, so all its
//! Conway samples decode.
//!
//! Its Dijkstra is not that of cardano-node 12.0.1 either, which has cardano-ledger-binary
//! 1.10.3.0 where `6176e413` has 1.10.0.0. For a header they differ in two places:
//!
//! - `decodeBytes` took an indefinite byte string from decoder version 12 on
//!   (`Decoder.hs:356-363` @6176e413). 1.10.2.0 took that back: "accept only definite-length
//!   encodings, including starting with protocol version 12" (its CHANGELOG;
//!   `Decoder.hs:354-362` of 1.10.3.0). `decodeFixedSized`, `PackedBytes` and so every hash, key
//!   and signature of the header go through it. The samples it marks valid that have one are
//!   invalid for 12.0.1.
//! - The version in the header was a `ProtVer`, whose major is at most `MaxVersion`, 13. In
//!   12.0.1 it is a `BlockHeaderVersionInfo`, two `Word32` that are not validated
//!   (cardano-ledger-core `Block.hs:173-192`). A sample that is invalid only for its major is
//!   valid for 12.0.1.
//!
//! Its headers have the 12 fields of 12.0.1, but the `auto-*` samples of `manual-invalid` are made
//! from a header body of ten, as Conway has it: they are refused for that before the field they
//! are about is read. What they are about is tested on headers of the preview network instead, in
//! `every_byte_string_of_a_real_dijkstra_header_is_definite_and_of_its_size`, which needs no
//! dataset.
//!
//! When the corpus is missing the others skip, unless `DUGITE_CBOR_DATASET_REQUIRE=1`.

use dugite_serialization::decode_wire_wrapped_block_header;
use minicbor::data::Type;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn dataset_root(era: &str) -> Option<PathBuf> {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.pop();
    p.push("target/node-diversity/corpora/cbor-dataset/dataset");
    p.push(era);
    if p.is_dir() {
        return Some(p);
    }
    assert!(
        std::env::var("DUGITE_CBOR_DATASET_REQUIRE").as_deref() != Ok("1"),
        "DUGITE_CBOR_DATASET_REQUIRE=1 but the cbor-dataset corpus is missing; \
         run `scripts/node-diversity/fetch-corpora.sh cbor`"
    );
    eprintln!("SKIP: cbor-dataset not fetched (run `just ndc-fetch`)");
    None
}

fn samples(rule_dir: &Path, class: &str) -> Vec<(String, Vec<u8>)> {
    let Ok(rd) = std::fs::read_dir(rule_dir.join(class)) else {
        return vec![];
    };
    let mut v: Vec<_> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".input.cbor"))
        })
        .map(|p| {
            (
                format!("{class}/{}", p.file_name().unwrap().to_string_lossy()),
                std::fs::read(&p).unwrap(),
            )
        })
        .collect();
    v.sort();
    v
}

const ACCEPT: &[&str] = &["valid", "manual-valid"];
const REJECT: &[&str] = &[
    "invalid-zap-0",
    "invalid-zap-1",
    "invalid-zap-2",
    "invalid-zap-3",
    "manual-invalid",
];

/// A `header_body` sample as a header: `[body, kes_signature]` with a well-sized signature,
/// so only the body decides the verdict.
fn as_header(body: &[u8]) -> Vec<u8> {
    let mut h = vec![0x82];
    h.extend_from_slice(body);
    h.extend([0x59, 0x01, 0xc0]);
    h.extend([0u8; 448]);
    h
}

/// The ChainSync envelope `[hfc_index, #6.24(bytes .cbor header)]`.
fn wrap(hfc: u8, header: &[u8]) -> Vec<u8> {
    let mut w = vec![0x82, hfc, 0xd8, 0x18, 0x5a];
    w.extend((header.len() as u32).to_be_bytes());
    w.extend_from_slice(header);
    w
}

fn decode(header: &[u8], hfc: u8) -> Result<(), String> {
    decode_wire_wrapped_block_header(&wrap(hfc, header))
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The verdict for one sample of `rule`: a `header_body` sample is decoded as a header.
fn decode_rule(rule: &str, bytes: &[u8], hfc: u8) -> Result<(), String> {
    if rule == "header_body" {
        decode(&as_header(bytes), hfc)
    } else {
        decode(bytes, hfc)
    }
}

/// Whether an indefinite byte string is anywhere in `cbor`, which is well-formed.
fn has_indefinite_bytes(cbor: &[u8]) -> bool {
    let mut at = 0;
    while let Some(&head) = cbor.get(at) {
        if head == 0x5f {
            return true;
        }
        let info = head & 0x1f;
        let width = if (24..28).contains(&info) {
            1 << (info - 24)
        } else {
            0
        };
        let argument = &cbor[at + 1..at + 1 + width];
        at += 1 + width;
        if matches!(head >> 5, 2 | 3) && info != 31 {
            at += match width {
                0 => usize::from(info),
                _ => argument.iter().fold(0, |n, b| n << 8 | usize::from(*b)),
            };
        }
    }
    false
}

/// The major version in a header or a header body, if there is one.
fn protocol_major(rule: &str, cbor: &[u8]) -> Option<u64> {
    let mut d = minicbor::Decoder::new(cbor);
    if rule == "header" {
        d.array().ok()?;
    }
    d.array().ok()?;
    for _ in 0..9 {
        d.skip().ok()?;
    }
    d.array().ok()?;
    d.u64().ok()
}

/// A KES signature of 449 bytes (`header`) and a VRF proof of 81 bytes (`header_body`): both
/// `decodeFixedSized` fields, so Haskell refuses both, in Conway and Dijkstra alike. The body of
/// Dijkstra's second sample has ten fields, for which it is refused first.
#[test]
fn the_fixed_size_manual_invalid_samples_are_refused() {
    let signature = "manual-invalid/auto-array-1-value-control-a-size-above-448-5901c1.input.cbor";
    let proof =
        "manual-invalid/auto-array-5-value-array-1-control-a-size-above-80-585100.input.cbor";
    for (era, hfc, rule, name, reason) in [
        ("conway", 6, "header", signature, "decodeFixedSized"),
        ("conway", 6, "header_body", proof, "decodeFixedSized"),
        ("dijkstra", 7, "header", signature, "decodeFixedSized"),
        (
            "dijkstra",
            7,
            "header_body",
            proof,
            "dijkstra header body: expected array(12), got array(10)",
        ),
    ] {
        let Some(root) = dataset_root(era) else {
            return;
        };
        let bytes = std::fs::read(root.join(rule).join(name)).unwrap();
        let r = decode_rule(rule, &bytes, hfc);
        assert!(
            matches!(&r, Err(e) if e.contains(reason)),
            "{era}/{rule}/{name}: {r:?}"
        );
    }
}

/// The samples of Dijkstra's `header_body` that are made from a body of ten fields: with ten, and
/// with one less and one more, two each. All are refused for their number of fields.
#[test]
fn the_dijkstra_samples_of_the_ten_field_layout_are_refused_for_it() {
    let Some(root) = dataset_root("dijkstra") else {
        return;
    };
    let mut refused = BTreeMap::<u64, usize>::new();
    for (name, bytes) in samples(&root.join("header_body"), "manual-invalid") {
        let fields = match minicbor::Decoder::new(&bytes).array() {
            Ok(Some(n)) if n < 12 => n,
            _ => continue,
        };
        let e = decode_rule("header_body", &bytes, 7).unwrap_err();
        let reason = format!("dijkstra header body: expected array(12), got array({fields})");
        assert!(e.contains(&reason), "{name}: {e}");
        *refused.entry(fields).or_default() += 1;
    }
    assert_eq!(refused, BTreeMap::from([(9, 2), (10, 10), (11, 2)]));
}

/// Why dugite may refuse a sample that the dataset marks valid.
fn refused_for_a_known_delta(era: &str, rule: &str, bytes: &[u8], error: &str) -> bool {
    match (era, rule) {
        // #1224 (the Conway header record is `RecD` below version 12)
        ("conway", "header") => error.contains("an indefinite RecD record must be 9f ff"),
        ("dijkstra", _) => {
            has_indefinite_bytes(bytes)
                && error.contains(
                    "an indefinite byte string where a definite one is expected (decodeBytes)",
                )
        }
        _ => false,
    }
}

/// Over every `header` and `header_body` sample: the verdict is that of the dataset, but for the
/// deltas in the head of this file, each of which applies to exactly the samples it describes.
#[test]
fn header_verdicts_differ_from_the_dataset_only_where_pinned() {
    // (era, rule), the samples marked valid, those marked invalid.
    for (era, hfc, rule, valid, invalid) in [
        ("conway", 6, "header", 102, 408),
        ("conway", 6, "header_body", 103, 417),
        ("dijkstra", 7, "header", 104, 308),
        ("dijkstra", 7, "header_body", 103, 320),
    ] {
        let Some(root) = dataset_root(era) else {
            return;
        };
        let dir = root.join(rule);
        let of = |classes: &[&str]| -> Vec<(String, Vec<u8>)> {
            classes.iter().flat_map(|c| samples(&dir, c)).collect()
        };
        let (accept, reject) = (of(ACCEPT), of(REJECT));
        assert_eq!(
            (accept.len(), reject.len()),
            (valid, invalid),
            "{era}/{rule}"
        );

        let mut under = 0;
        for (name, bytes) in &accept {
            match decode_rule(rule, bytes, hfc) {
                Ok(()) => assert!(
                    era != "dijkstra" || !has_indefinite_bytes(bytes),
                    "{era}/{rule}/{name}: an indefinite byte string decodes"
                ),
                Err(e) => {
                    assert!(
                        refused_for_a_known_delta(era, rule, bytes, &e),
                        "{era}/{rule}/{name}: refused outside the pinned deltas: {e}"
                    );
                    under += 1;
                }
            }
        }
        let mut over = 0;
        for (name, bytes) in &reject {
            if decode_rule(rule, bytes, hfc).is_ok() {
                assert!(
                    era == "dijkstra" && protocol_major(rule, bytes) > Some(13),
                    "{era}/{rule}/{name}: a sample Haskell refuses decodes"
                );
                over += 1;
            }
        }
        println!("{era}/{rule}: {under} of {valid} refused, {over} of {invalid} decoded");
        if era == "conway" {
            assert_eq!((under, over), (if rule == "header" { 25 } else { 0 }, 0));
        } else {
            // Of both kinds, those with indefinite byte strings and those without.
            assert!(0 < under && under < valid, "{era}/{rule}: {under}");
        }
    }
}

/// An item of a CBOR value: where its head and its content are, and whether it is an array.
struct Item {
    start: usize,
    content: usize,
    end: usize,
    array: bool,
}

/// The arrays and the byte strings of `cbor`, all of definite length.
fn arrays_and_bytes(cbor: &[u8]) -> Vec<Item> {
    fn walk(d: &mut minicbor::Decoder<'_>, out: &mut Vec<Item>) {
        let start = d.position();
        match d.datatype().unwrap() {
            Type::Array => {
                let n = d.array().unwrap().unwrap();
                let content = d.position();
                (0..n).for_each(|_| walk(d, out));
                let end = d.position();
                out.push(Item {
                    start,
                    content,
                    end,
                    array: true,
                });
            }
            Type::Bytes => {
                let content_len = d.bytes().unwrap().len();
                let end = d.position();
                let content = end - content_len;
                out.push(Item {
                    start,
                    content,
                    end,
                    array: false,
                });
            }
            _ => d.skip().unwrap(),
        }
    }
    let mut out = Vec::new();
    walk(&mut minicbor::Decoder::new(cbor), &mut out);
    out
}

/// The headers of five blocks of preview after its hard fork, and the first again with an
/// announcement in its last field: each of their byte strings has one size and only a definite
/// length, at any width of the length. Their arrays may be indefinite.
///
/// cardano-node 12.0.1: `Leios/BlockHeader.hs` (`DecCBOR (HeaderBodyRaw crypto)` and
/// `DecCBOR (Annotator (Header crypto))`), with cardano-ledger-binary 1.10.3.0
/// (`Decoder.hs:354-362`, `DecCBOR.hs:536-650`).
#[test]
fn every_byte_string_of_a_real_dijkstra_header_is_definite_and_of_its_size() {
    let mut headers: Vec<Vec<u8>> = [131760020, 131760054, 131770082, 131787516, 131787700]
        .iter()
        .map(|slot| {
            let path = format!(
                "{}/tests/fixtures/dijkstra/dijkstra_{slot}.cbor",
                env!("CARGO_MANIFEST_DIR")
            );
            let block = std::fs::read(path).unwrap();
            // [8, [header, body]]
            let mut d = minicbor::Decoder::new(&block);
            d.array().unwrap();
            d.skip().unwrap();
            d.array().unwrap();
            let start = d.position();
            d.skip().unwrap();
            block[start..d.position()].to_vec()
        })
        .collect();
    let mut announcing = headers[0].clone();
    let signature = announcing.len() - 451;
    assert_eq!(announcing[signature - 1], 0xf6, "no announcement");
    let mut announcement = vec![0x82, 0x58, 0x20];
    announcement.extend([0x09; 32]);
    announcement.push(0x01);
    announcing.splice(signature - 1..signature, announcement);
    headers.push(announcing);

    for (i, header) in headers.iter().enumerate() {
        assert_eq!(decode(header, 7), Ok(()), "{i}");
        let with = |item: &Item, new: &[u8]| {
            let changed = [&header[..item.start], new, &header[item.end..]].concat();
            decode(&changed, 7)
        };
        let bytes = |content: &[u8]| {
            minicbor::to_vec(minicbor::bytes::ByteVec::from(content.to_vec())).unwrap()
        };
        let items = arrays_and_bytes(header);
        // The previous hash, the issuer and VRF keys, the VRF output and proof, the body hash,
        // the KES key, the signature of the certificate and the KES signature.
        let announced = usize::from(i == 5);
        assert_eq!(items.iter().filter(|x| !x.array).count(), 9 + announced);
        // The header, its body, the VRF result, the operational certificate and the version.
        assert_eq!(items.iter().filter(|x| x.array).count(), 5 + announced);
        for item in &items {
            let at = format!("header {i}, byte {}", item.start);
            let whole = &header[item.start..item.end];
            let content = &header[item.content..item.end];
            if item.array {
                let indefinite = [&[0x9f], content, &[0xff]].concat();
                assert_eq!(with(item, &indefinite), Ok(()), "{at}: indefinite");
                continue;
            }
            for (what, new) in [
                ("one chunk", [&[0x5f], whole, &[0xff]].concat()),
                (
                    "two chunks",
                    [
                        &[0x5f][..],
                        &bytes(&content[..5]),
                        &bytes(&content[5..]),
                        &[0xff],
                    ]
                    .concat(),
                ),
            ] {
                let e = with(item, &new).unwrap_err();
                assert!(e.contains("(decodeBytes)"), "{at}: {what}: {e}");
            }
            let short = bytes(&content[1..]);
            let long = bytes(&[content, &[0]].concat());
            assert!(with(item, &short).is_err(), "{at}: a byte short");
            assert!(with(item, &long).is_err(), "{at}: a byte long");
            let length = u32::try_from(content.len()).unwrap().to_be_bytes();
            let wide = [&[0x5a], &length[..], content].concat();
            assert_eq!(with(item, &wide), Ok(()), "{at}: a wide length");
        }
    }
}
