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
//! field-reading from it. Its verdicts therefore differ from the node's in two known places,
//! both pinned below by name:
//!
//! * Conway `header`: the indefinite `9f <body> <sig> ff` samples it marks valid are invalid for
//!   11.2.3 (#1224); `header_body` is field-reading in both, so all its Conway samples decode;
//! * its Dijkstra headers carry the 12-field Leios header body, not the 10-field Praos
//!   `HeaderBody` that `ShelleyBlock (Praos c) DijkstraEra` uses at 11.2.3 (#1274).
//!
//! When the corpus is missing the tests skip, unless `DUGITE_CBOR_DATASET_REQUIRE=1`.

use dugite_serialization::decode_wire_wrapped_block_header;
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

/// `(refused although Haskell accepts, with the reason; decoded although Haskell refuses)`.
fn verdicts(era_dir: &Path, hfc: u8, rule: &str) -> (Vec<(String, String)>, Vec<String>) {
    let dir = era_dir.join(rule);
    let (mut under, mut over) = (Vec::new(), Vec::new());
    for class in ACCEPT {
        for (name, b) in samples(&dir, class) {
            if let Err(e) = decode_rule(rule, &b, hfc) {
                under.push((name, e));
            }
        }
    }
    for class in REJECT {
        for (name, b) in samples(&dir, class) {
            if decode_rule(rule, &b, hfc).is_ok() {
                over.push(name);
            }
        }
    }
    (under, over)
}

const ERAS: [(&str, u8); 2] = [("conway", 6), ("dijkstra", 7)];

/// A KES signature of 449 bytes (`header`) and a VRF proof of 81 bytes (`header_body`): both
/// `decodeFixedSized` fields, so Haskell refuses both, in Conway and Dijkstra alike.
#[test]
fn the_fixed_size_manual_invalid_samples_are_refused() {
    for (era, hfc) in ERAS {
        let Some(root) = dataset_root(era) else {
            return;
        };
        for (rule, name) in [
            (
                "header",
                "manual-invalid/auto-array-1-value-control-a-size-above-448-5901c1.input.cbor",
            ),
            (
                "header_body",
                "manual-invalid/auto-array-5-value-array-1-control-a-size-above-80-585100.input.cbor",
            ),
        ] {
            let bytes = std::fs::read(root.join(rule).join(name)).unwrap();
            let r = decode_rule(rule, &bytes, hfc);
            assert!(
                matches!(&r, Err(e) if e.contains("decodeFixedSized")),
                "{era}/{rule}/{name}: {r:?}"
            );
        }
    }
}

/// Over every `header` and `header_body` sample: nothing Haskell refuses decodes, and every
/// sample Haskell accepts that dugite refuses is one of the two pinned deltas above, never a
/// fixed-size field.
#[test]
fn header_verdicts_differ_from_the_dataset_only_where_pinned() {
    // (era, rule) -> samples the dataset marks valid that 11.2.3 refuses: the `RecD` header
    // record of Conway, and the 12-field Leios body of Dijkstra
    let expected_under = [
        (("conway", "header"), 25usize),
        (("conway", "header_body"), 0),
        (("dijkstra", "header"), 104),
        (("dijkstra", "header_body"), 103),
    ];
    for (era, hfc) in ERAS {
        let Some(root) = dataset_root(era) else {
            return;
        };
        for rule in ["header", "header_body"] {
            let (under, over) = verdicts(&root, hfc, rule);
            assert!(
                over.is_empty(),
                "{era}/{rule}: samples Haskell refuses decode: {over:#?}"
            );
            let mut reasons = std::collections::BTreeMap::<&str, usize>::new();
            for (name, e) in &under {
                assert!(
                    !e.contains("decodeFixedSized"),
                    "{era}/{rule}/{name}: a valid sample refused for a field size: {e}"
                );
                // #1224 (the Conway header record is `RecD` below version 12) or, for Dijkstra
                // only, #1274 (the 12-field Leios header body)
                let recd = era == "conway"
                    && rule == "header"
                    && e.contains("an indefinite RecD record must be 9f ff");
                let leios = era == "dijkstra"
                    && (e.contains("expected array(10), got array(12)")
                        || e.contains("\"Excess terms in array\""));
                assert!(
                    recd || leios,
                    "{era}/{rule}/{name}: refused outside the pinned deltas: {e}"
                );
                *reasons.entry(e.as_str()).or_default() += 1;
            }
            let want = expected_under
                .iter()
                .find(|((a, b), _)| *a == era && *b == rule)
                .unwrap()
                .1;
            println!("{era}/{rule}: {reasons:#?}");
            assert_eq!(under.len(), want, "{era}/{rule}: {reasons:#?}");
        }
    }
}
