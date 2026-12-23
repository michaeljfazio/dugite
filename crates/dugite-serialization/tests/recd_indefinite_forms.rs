//! The `RecD` record form `9f ff <fields>` is valid in Haskell wherever a type is decoded with
//! `RecD`, and dugite must accept exactly what Haskell accepts.
//!
//! `Coders.hs:482` (cardano-ledger `f649f975`):
//!
//! ```haskell
//! decodeCount (RecD cn) n = decodeRecordNamed "RecD" (const n) (pure (n, cn))
//! ```
//!
//! The inner decoder is `pure`, so `decodeListLikeT` (`Decoder.hs:700-708`) reads the break right
//! after the head and the fields are decoded afterwards as siblings: `9f ff f1 f2` decodes and
//! `9f f1 f2 ff` fails with "Excess terms in array". From decoder version 12 the types gated with
//! `ifDecoderVersionAtLeast (natVersion @12)` switch to a field-reading `decodeRecordNamed`, which
//! reverses both. Dijkstra decodes at version 12, every earlier era below it.
//!
//! The types covered here, with the form each one takes:
//!
//! * gated at 12: the Mary value pair, `ExUnits`, `Prices`, `GovActionId`, `VotingProcedure`,
//!   `ProposalProcedure`, `Constitution`, `Anchor`, the Praos `HeaderRaw` (cardano-protocol
//!   0.2.0.2, node 11.2.3), and the allegra/alonzo aux data record;
//! * not gated: the pre-Conway `Update` and `ShelleyTx`.
//!
//! The Praos `HeaderBody` is NOT `RecD`: it is field-reading at every version.
//!
//! The model-versus-decoder differential over every type lives in `recd_model_differential.rs`;
//! these tests pin the named cases the issue lists, each through the production entry points
//! (`decode_transaction`, `decode_block`, `decode_block_minimal`, `decode_wrapped_block_header`,
//! `decode_transaction_output`, `extract_block_body_components`).

use dugite_primitives::hash::blake2b_256;
use dugite_serialization::{
    compute_block_body_size_from_cbor, decode_block, decode_block_minimal, decode_transaction,
    decode_transaction_output, decode_wrapped_block_header, extract_block_body_cbor,
    extract_block_body_components,
};

const CONWAY: u16 = 6;
const DIJKSTRA: u16 = 7;

fn load_vector(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/test_vectors/{}.hex",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap()
}

/// `(era tag, the header's bytes)` of a fixture block.
fn fixture_header(name: &str) -> (u8, Vec<u8>) {
    let full = load_vector(name);
    let mut d = minicbor::Decoder::new(&full);
    d.array().unwrap();
    let era = d.u64().unwrap() as u8;
    d.array().unwrap();
    let hs = d.position();
    d.skip().unwrap();
    (era, full[hs..d.position()].to_vec())
}

fn bstr(b: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    if b.len() < 24 {
        v.push(0x40 + b.len() as u8);
    } else {
        v.extend([0x58, b.len() as u8]);
    }
    v.extend_from_slice(b);
    v
}

fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.iter().flat_map(|p| p.iter().copied()).collect()
}

/// A record of already-encoded fields in one of the three forms.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Form {
    /// `array(n) f1 .. fn`
    Definite,
    /// `9f f1 .. fn ff`: the field-reading indefinite form
    After,
    /// `9f ff f1 .. fn`: the `RecD` break-first form
    BreakFirst,
}

fn rec(form: Form, fields: &[Vec<u8>]) -> Vec<u8> {
    let mut v = match form {
        Form::Definite => {
            assert!(fields.len() < 24);
            vec![0x80 + fields.len() as u8]
        }
        Form::After => vec![0x9f],
        Form::BreakFirst => vec![0x9f, 0xff],
    };
    for f in fields {
        v.extend_from_slice(f);
    }
    if form == Form::After {
        v.push(0xff);
    }
    v
}

fn arr(items: &[Vec<u8>]) -> Vec<u8> {
    rec(Form::Definite, items)
}

fn addr() -> Vec<u8> {
    let mut a = vec![0x61];
    a.extend([0x11u8; 28]);
    bstr(&a)
}

fn reward_addr() -> Vec<u8> {
    let mut a = vec![0xe1];
    a.extend([0x11u8; 28]);
    bstr(&a)
}

fn anchor(form: Form) -> Vec<u8> {
    rec(form, &[vec![0x61, b'a'], bstr(&[0x44; 32])])
}

fn gov_action_id(form: Form) -> Vec<u8> {
    rec(form, &[bstr(&[0x55; 32]), vec![0x00]])
}

/// A tx body `{0: [], 1: [], 2: 0, <extra>}` (inputs and outputs empty, fee 0).
fn body(extra: &[(u8, Vec<u8>)]) -> Vec<u8> {
    // `3: 0` (ttl) is REQUIRED in a Shelley body (#1219), so it is always present.
    let mut b = vec![
        0xa4 + extra.len() as u8,
        0x00,
        0x80,
        0x01,
        0x80,
        0x02,
        0x00,
        0x03,
        0x00,
    ];
    for (k, v) in extra {
        b.push(*k);
        b.extend_from_slice(v);
    }
    b
}

/// A Conway standalone tx `[body, witnesses, true, null]`.
fn tx(body: &[u8], wits: &[u8]) -> Vec<u8> {
    cat(&[&[0x84], body, wits, &[0xf5, 0xf6]])
}

/// A Dijkstra standalone tx `[body, witnesses, null]` (CIP-0167).
fn dijkstra_tx(body: &[u8], wits: &[u8]) -> Vec<u8> {
    cat(&[&[0x83], body, wits, &[0xf6]])
}

/// A Conway-family block around the Conway fixture header, one tx.
fn block_at(era: u8, body: &[u8], wits: &[u8]) -> Vec<u8> {
    let (_, header) = fixture_header("conway");
    cat(&[
        &[0x82, era, 0x85],
        &header,
        &[0x81],
        body,
        &[0x81],
        wits,
        &[0xa0, 0x80],
    ])
}

/// One scenario: a record type in a transaction body or witness set, built in a given form.
struct Case {
    name: &'static str,
    /// `(body, witnesses)` with the record in the given form
    build: fn(Form) -> (Vec<u8>, Vec<u8>),
}

fn body_with_value(value: Vec<u8>) -> Vec<u8> {
    let out = cat(&[&[0xa2, 0x00], &addr(), &[0x01], &value]);
    let mut b = vec![0xa4, 0x00, 0x80, 0x01, 0x81];
    b.extend(out);
    b.extend([0x02, 0x00, 0x03, 0x00]);
    b
}

fn mary_value(form: Form) -> Vec<u8> {
    // [2_000_000, { policy(28) => { "A" => 1 } }]
    let ma = cat(&[&[0xa1], &bstr(&[0x22; 28]), &[0xa1, 0x41, 0x41, 0x01]]);
    rec(form, &[vec![0x1a, 0x00, 0x1e, 0x84, 0x80], ma])
}

fn proposal(action: Vec<u8>, anchor: Vec<u8>, form: Form) -> Vec<u8> {
    rec(
        form,
        &[
            vec![0x1a, 0x00, 0x0f, 0x42, 0x40],
            reward_addr(),
            action,
            anchor,
        ],
    )
}

fn body_with_proposal(p: Vec<u8>) -> Vec<u8> {
    body(&[(0x14, arr(&[p]))])
}

fn info_action() -> Vec<u8> {
    arr(&[vec![0x06]])
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "mary value pair",
            build: |f| (body_with_value(mary_value(f)), vec![0xa0]),
        },
        Case {
            name: "ex_units in a list-form redeemer",
            build: |f| {
                let wits = cat(&[
                    &[0xa1, 0x05, 0x81, 0x84, 0x00, 0x00, 0x01],
                    &rec(f, &[vec![0x01], vec![0x01]]),
                ]);
                (body(&[]), wits)
            },
        },
        Case {
            name: "ex_units in a map-form redeemer",
            build: |f| {
                let wits = cat(&[
                    &[0xa1, 0x05, 0xa1, 0x82, 0x00, 0x00, 0x82, 0x01],
                    &rec(f, &[vec![0x01], vec![0x01]]),
                ]);
                (body(&[]), wits)
            },
        },
        Case {
            name: "ex_unit_prices and max_tx_ex_units in a parameter change",
            build: |f| {
                let r = |n: u8, d: u8| cat(&[&[0xd8, 0x1e], &arr(&[vec![n], vec![d]])]);
                let ppu = cat(&[
                    &[0xa2, 0x13],
                    &rec(f, &[r(1, 2), r(3, 4)]),
                    &[0x14],
                    &rec(f, &[vec![0x01], vec![0x02]]),
                ]);
                let action = arr(&[vec![0x00], vec![0xf6], ppu, vec![0xf6]]);
                (
                    body_with_proposal(proposal(action, anchor(Form::Definite), Form::Definite)),
                    vec![0xa0],
                )
            },
        },
        Case {
            name: "gov_action_id",
            build: |f| {
                let voter = arr(&[vec![0x00], bstr(&[0x66; 28])]);
                let vp = arr(&[vec![0x00], vec![0xf6]]);
                (
                    body(&[(
                        0x13,
                        cat(&[&[0xa1], &voter, &[0xa1], &gov_action_id(f), &vp]),
                    )]),
                    vec![0xa0],
                )
            },
        },
        Case {
            name: "voting_procedure",
            build: |f| {
                let voter = arr(&[vec![0x00], bstr(&[0x66; 28])]);
                let vp = rec(f, &[vec![0x00], vec![0xf6]]);
                (
                    body(&[(
                        0x13,
                        cat(&[
                            &[0xa1],
                            &voter,
                            &[0xa1],
                            &gov_action_id(Form::Definite),
                            &vp,
                        ]),
                    )]),
                    vec![0xa0],
                )
            },
        },
        Case {
            name: "proposal_procedure",
            build: |f| {
                (
                    body_with_proposal(proposal(info_action(), anchor(Form::Definite), f)),
                    vec![0xa0],
                )
            },
        },
        Case {
            name: "anchor",
            build: |f| {
                (
                    body_with_proposal(proposal(info_action(), anchor(f), Form::Definite)),
                    vec![0xa0],
                )
            },
        },
        Case {
            name: "constitution",
            build: |f| {
                let constitution = rec(f, &[anchor(Form::Definite), vec![0xf6]]);
                let action = arr(&[vec![0x05], vec![0xf6], constitution]);
                (
                    body_with_proposal(proposal(action, anchor(Form::Definite), Form::Definite)),
                    vec![0xa0],
                )
            },
        },
    ]
}

fn ok_tx(era_id: u16, b: &[u8], w: &[u8]) -> Result<(), String> {
    let bytes = if era_id == DIJKSTRA {
        dijkstra_tx(b, w)
    } else {
        tx(b, w)
    };
    decode_transaction(era_id, &bytes)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn ok_block(era: u8, minimal: bool, b: &[u8], w: &[u8]) -> Result<(), String> {
    let bytes = block_at(era, b, w);
    if minimal {
        decode_block_minimal(&bytes)
            .map(|_| ())
            .map_err(|e| e.to_string())
    } else {
        decode_block(&bytes).map(|_| ()).map_err(|e| e.to_string())
    }
}

/// Below decoder version 12 (Conway): `9f ff <fields>` decodes, `9f <fields> ff` does not, in a
/// transaction, a full block and a minimal block.
#[test]
fn conway_accepts_the_break_first_form_and_refuses_the_field_reading_one() {
    for c in cases() {
        let name = c.name;
        let (db, dw) = (c.build)(Form::Definite);
        let (bb, bw) = (c.build)(Form::BreakFirst);
        let (ab, aw) = (c.build)(Form::After);
        ok_tx(CONWAY, &db, &dw).unwrap_or_else(|e| panic!("{name}: definite tx: {e}"));
        ok_block(7, false, &db, &dw).unwrap_or_else(|e| panic!("{name}: definite block: {e}"));

        ok_tx(CONWAY, &bb, &bw).unwrap_or_else(|e| panic!("{name}: `9f ff` tx: {e}"));
        ok_block(7, false, &bb, &bw).unwrap_or_else(|e| panic!("{name}: `9f ff` block: {e}"));
        ok_block(7, true, &bb, &bw)
            .unwrap_or_else(|e| panic!("{name}: `9f ff` minimal block: {e}"));

        assert!(ok_tx(CONWAY, &ab, &aw).is_err(), "{name}: `9f .. ff` tx");
        assert!(
            ok_block(7, false, &ab, &aw).is_err(),
            "{name}: `9f .. ff` block"
        );
        assert!(
            ok_block(7, true, &ab, &aw).is_err(),
            "{name}: `9f .. ff` minimal block"
        );
    }
}

/// From decoder version 12 (Dijkstra) the gated types read their fields inside the record:
/// `9f <fields> ff` decodes and `9f ff <fields>` does not.
#[test]
fn dijkstra_accepts_the_field_reading_form_and_refuses_the_break_first_one() {
    for c in cases() {
        let name = c.name;
        // Dijkstra takes the map-form redeemers only
        if name.contains("list-form") {
            continue;
        }
        let (db, dw) = (c.build)(Form::Definite);
        let (bb, bw) = (c.build)(Form::BreakFirst);
        let (ab, aw) = (c.build)(Form::After);
        ok_tx(DIJKSTRA, &db, &dw).unwrap_or_else(|e| panic!("{name}: definite tx: {e}"));
        ok_tx(DIJKSTRA, &ab, &aw).unwrap_or_else(|e| panic!("{name}: `9f .. ff` tx: {e}"));
        ok_block(8, false, &ab, &aw).unwrap_or_else(|e| panic!("{name}: `9f .. ff` block: {e}"));
        ok_block(8, true, &ab, &aw)
            .unwrap_or_else(|e| panic!("{name}: `9f .. ff` minimal block: {e}"));
        assert!(ok_tx(DIJKSTRA, &bb, &bw).is_err(), "{name}: `9f ff` tx");
        assert!(
            ok_block(8, false, &bb, &bw).is_err(),
            "{name}: `9f ff` block"
        );
        assert!(
            ok_block(8, true, &bb, &bw).is_err(),
            "{name}: `9f ff` minimal block"
        );
    }
}

/// The Mary value pair reaches the standalone output decoder in every post-Alonzo era.
#[test]
fn mary_value_pair_break_first_form_through_the_output_decoder() {
    let out = |form| cat(&[&[0xa2, 0x00], &addr(), &[0x01], &mary_value(form)]);
    for era in [5u16, 6] {
        assert!(
            decode_transaction_output(era, &out(Form::BreakFirst)).is_ok(),
            "era {era}"
        );
        assert!(
            decode_transaction_output(era, &out(Form::After)).is_err(),
            "era {era}"
        );
    }
    assert!(decode_transaction_output(7, &out(Form::After)).is_ok());
    assert!(decode_transaction_output(7, &out(Form::BreakFirst)).is_err());
    // the legacy `[address, value]` output of Alonzo
    let legacy = |form| arr(&[addr(), mary_value(form)]);
    assert!(decode_transaction_output(4, &legacy(Form::BreakFirst)).is_ok());
    assert!(decode_transaction_output(4, &legacy(Form::After)).is_err());
}

// ---------------------------------------------------------------------------
// The block envelope: aux data `9f ff a0 80`
// ---------------------------------------------------------------------------

/// A block of the fixture's era carrying one tx whose aux data is `9f ff a0 80`, the RecD form
/// of `[metadata = {}, scripts = []]`. Returns the block, and the aux hash the tx body names.
fn aux_block(name: &str) -> (Vec<u8>, [u8; 32]) {
    let aux = [0x9f, 0xff, 0xa0, 0x80];
    let hash = *blake2b_256(&aux).as_bytes();
    let (era, header) = fixture_header(name);
    let has_invalid = name != "mary";
    let tx_body = cat(&[
        &[0xa4, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x07],
        &bstr(&hash),
        &[],
    ]);
    let aux_map = cat(&[&[0xa1, 0x00], &aux]);
    let mut b = vec![0x82, era, if has_invalid { 0x85 } else { 0x84 }];
    b.extend_from_slice(&header);
    b.push(0x81);
    b.extend_from_slice(&tx_body);
    b.extend_from_slice(&[0x81, 0xa0]);
    b.extend_from_slice(&aux_map);
    if has_invalid {
        b.push(0x80);
    }
    (b, hash)
}

#[test]
fn a_block_with_break_first_aux_data_decodes_in_every_era() {
    for name in ["mary", "alonzo", "babbage", "conway"] {
        let (block, hash) = aux_block(name);
        for minimal in [false, true] {
            let b = if minimal {
                decode_block_minimal(&block)
            } else {
                decode_block(&block)
            }
            .unwrap_or_else(|e| panic!("{name} minimal={minimal}: {e}"));
            assert_eq!(b.transactions.len(), 1, "{name}: the block was truncated");
            let tx = &b.transactions[0];
            let aux = tx.auxiliary_data.as_ref().expect("aux data");
            // the aux-data hash preimage is all four bytes Haskell consumed
            assert_eq!(
                aux.raw_cbor.as_deref(),
                Some(&[0x9f, 0xff, 0xa0, 0x80][..]),
                "{name}: aux preimage"
            );
            assert_eq!(
                blake2b_256(aux.raw_cbor.as_deref().unwrap()).as_bytes(),
                &hash,
                "{name}: aux hash"
            );
            assert_eq!(tx.body.auxiliary_data_hash.unwrap().as_bytes(), &hash);
        }
    }
}

/// The body-hash spans (`bbHash` over the original bytes of each segment) cover every byte of
/// the aux-data entry: the walker that measures them is not fooled by `9f ff`.
#[test]
fn body_hash_spans_cover_break_first_aux_data() {
    for name in ["mary", "alonzo", "babbage", "conway"] {
        let (block, _) = aux_block(name);
        let comps = extract_block_body_components(&block)
            .unwrap_or_else(|| panic!("{name}: the components were not found"));
        let expected = if name == "mary" { 3 } else { 4 };
        assert_eq!(comps.len(), expected, "{name}: component count");
        // components: bodies, witnesses, aux map, (invalid)
        assert_eq!(
            comps[2],
            &[0xa1, 0x00, 0x9f, 0xff, 0xa0, 0x80][..],
            "{name}: the aux-data map must run to its last byte"
        );
        let body = extract_block_body_cbor(&block).expect("body");
        let total: usize = comps.iter().map(|c| c.len()).sum();
        assert_eq!(body.len(), total, "{name}: the body is the components");
        assert_eq!(
            compute_block_body_size_from_cbor(&block),
            Some(total as u64),
            "{name}: body size"
        );
        assert!(
            block.ends_with(comps[expected - 1]),
            "{name}: last component ends the block"
        );
    }
}

/// A `RecD` deep inside a body or witness set must not move the segment boundaries either:
/// every record in the differential's Conway body, in its break-first form.
#[test]
fn body_hash_spans_cover_break_first_records_in_bodies_and_witnesses() {
    for c in cases() {
        let name = c.name;
        if name.contains("list-form") {
            continue;
        }
        let (b, w) = (c.build)(Form::BreakFirst);
        let block = block_at(7, &b, &w);
        let comps = extract_block_body_components(&block)
            .unwrap_or_else(|| panic!("{name}: the components were not found"));
        assert_eq!(comps.len(), 4, "{name}");
        assert_eq!(comps[0], &cat(&[&[0x81], &b])[..], "{name}: bodies span");
        assert_eq!(comps[1], &cat(&[&[0x81], &w])[..], "{name}: witnesses span");
        assert_eq!(comps[2], &[0xa0][..], "{name}: aux span");
        assert_eq!(comps[3], &[0x80][..], "{name}: invalid span");
    }
}

// ---------------------------------------------------------------------------
// The Praos header and the TPraos header (both field-reading `decodeRecordNamed`)
// ---------------------------------------------------------------------------

fn split_header(header: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut hd = minicbor::Decoder::new(header);
    hd.array().unwrap();
    let bs = hd.position();
    hd.skip().unwrap();
    let be = hd.position();
    (header[bs..be].to_vec(), header[be..].to_vec())
}

fn wrap_header(era: u8, header: &[u8]) -> Vec<u8> {
    let mut inner = vec![0xd8, 0x18, 0x59];
    inner.extend((header.len() as u16).to_be_bytes());
    inner.extend_from_slice(header);
    cat(&[&[0x82, era], &inner])
}

/// cardano-protocol 0.2.0.2, the package of cardano-node 11.2.3 (`Praos/BlockHeader.hs:204-233`
/// @97ec473d): `HeaderBody` is `decodeRecordNamed "HeaderBody" (const 10)` at every version, and
/// `HeaderRaw` is `RecD` below decoder version 12 and `decodeRecordNamed "HeaderRaw" (const 2)`
/// from it. So below 12 the header takes `9f ff <body> <sig>` and refuses `9f <body> <sig> ff`;
/// from 12 (Dijkstra) the reverse; and the body takes `9f <10 fields> ff` in both.
#[test]
fn praos_header_is_recd_below_v12_and_its_body_is_field_reading_at_every_version() {
    let (_, header) = fixture_header("conway");
    let (body, sig) = split_header(&header);
    assert_eq!(body[0], 0x8a);
    let body_fields = &body[1..];
    let after_body = cat(&[&[0x9f], body_fields, &[0xff]]);
    let break_first_body = cat(&[&[0x9f, 0xff], body_fields]);
    let h_def = cat(&[&[0x82], &body, &sig]);
    let h_after_body = cat(&[&[0x82], &after_body, &sig]);
    // header record in the field-reading form (`9f B S ff`) and in the break-first form
    let h_after_header = cat(&[&[0x9f], &body, &sig, &[0xff]]);
    let h_bf_header = cat(&[&[0x9f, 0xff], &body, &sig]);
    let h_after_both = cat(&[&[0x9f], &after_body, &sig, &[0xff]]);
    let h_bf_after_body = cat(&[&[0x9f, 0xff], &after_body, &sig]);
    let h_bf_body = cat(&[&[0x82], &break_first_body, &sig]);
    let h_bf_both = cat(&[&[0x9f, 0xff], &break_first_body, &sig]);
    // a body of nine fields and of eleven (`matchSize` / "Excess terms in array")
    let nine = cat(&[&[0x9f], &body_fields[..body_fields.len() - 3], &[0xff]]);
    let eleven = cat(&[&[0x9f], body_fields, &[0x00, 0xff]]);
    let h_nine = cat(&[&[0x82], &nine, &sig]);
    let h_eleven = cat(&[&[0x82], &eleven, &sig]);
    // a field-reading indefinite header with a third element, and one without its break
    let h_extra = cat(&[&[0x9f], &body, &sig, &[0x00, 0xff]]);
    let h_no_break = cat(&[&[0x9f], &body, &sig]);

    // wire index: Conway 6 (decoder version < 12), Dijkstra 7 (12); the storage tags are one higher
    for (wire, v12) in [(6u8, false), (7u8, true)] {
        let ok = |h: &[u8]| decode_wrapped_block_header(&wrap_header(wire + 1, h));
        ok(&h_def).unwrap();
        ok(&h_after_body).expect("`9f .. ff` header body");
        // the header record: RecD below 12, field-reading from 12
        for (what, bytes, accepted) in [
            ("`9f B S ff` header", &h_after_header, v12),
            (
                "`9f B S ff` header with a `9f .. ff` body",
                &h_after_both,
                v12,
            ),
            ("`9f ff B S` header", &h_bf_header, !v12),
            (
                "`9f ff B S` header with a `9f .. ff` body",
                &h_bf_after_body,
                !v12,
            ),
        ] {
            assert_eq!(
                ok(bytes).is_ok(),
                accepted,
                "wire {wire}: {what} (decoder version >= 12: {v12})"
            );
        }
        // never accepted: a break-first body, wrong field counts, a bad indefinite record
        for (what, bytes) in [
            ("`9f ff` header body", &h_bf_body),
            ("`9f ff` header body in a `9f ff` header", &h_bf_both),
            ("nine-field indefinite body", &h_nine),
            ("eleven-field indefinite body", &h_eleven),
            ("indefinite header with a third element", &h_extra),
            ("indefinite header without its break", &h_no_break),
        ] {
            assert!(ok(bytes).is_err(), "wire {wire}: {what} must be refused");
        }
    }

    // The KES signature covers the CANONICAL re-encoding of the body (`serialize'`), never
    // the wire bytes, so every accepted form decodes to the same header and the same KES message.
    // Conway (wire 6, storage tag 7) accepts the break-first header; Dijkstra the other.
    for (tag, forms) in [
        (7u8, [&h_after_body, &h_bf_header, &h_bf_after_body]),
        (8u8, [&h_after_body, &h_after_header, &h_after_both]),
    ] {
        let canonical = decode_wrapped_block_header(&wrap_header(tag, &h_def)).unwrap();
        for h in forms {
            let odd = decode_wrapped_block_header(&wrap_header(tag, h)).unwrap();
            assert_eq!(
                dugite_serialization::encode_header_body_for_kes(&canonical),
                dugite_serialization::encode_header_body_for_kes(&odd),
            );
            assert_eq!(canonical.slot, odd.slot);
            assert_eq!(canonical.body_hash, odd.body_hash);
            assert_eq!(canonical.operational_cert, odd.operational_cert);
            // the block hash covers the wire bytes the header really had, not a re-encoding
            assert_eq!(odd.header_hash, blake2b_256(h));
        }
    }

    // inside a whole block, both modes (Conway: break-first header; Dijkstra: field-reading)
    let mk = |era: u8, h: &[u8]| {
        cat(&[
            &[0x82, era, 0x85],
            h,
            &[0x81],
            &body_of(&[]),
            &[0x81, 0xa0, 0xa0, 0x80],
        ])
    };
    for h in [&h_after_body, &h_bf_header, &h_bf_after_body] {
        decode_block(&mk(7, h)).expect("Conway block with an indefinite header");
        decode_block_minimal(&mk(7, h)).expect("minimal Conway block with an indefinite header");
    }
    for h in [&h_after_body, &h_after_header, &h_after_both] {
        decode_block(&mk(8, h)).expect("Dijkstra block with an indefinite header");
        decode_block_minimal(&mk(8, h)).expect("minimal Dijkstra block with an indefinite header");
    }
    assert!(decode_block(&mk(7, &h_after_header)).is_err());
    assert!(decode_block_minimal(&mk(7, &h_bf_body)).is_err());
    assert!(decode_block(&mk(8, &h_bf_header)).is_err());
}

fn body_of(extra: &[(u8, Vec<u8>)]) -> Vec<u8> {
    body(extra)
}

/// The TPraos header is field-reading: `9f <fields> ff` decodes (header and header body), and
/// `9f ff <fields>` does not.
#[test]
fn tpraos_header_accepts_the_field_reading_form_only() {
    for (name, hfc) in [("shelley", 1u8), ("alonzo", 4)] {
        let (era, header) = fixture_header(name);
        let (body, sig) = split_header(&header);
        assert_eq!(body[0], 0x8f, "{name}: array(15) body");
        let fields = &body[1..];
        let after_body = cat(&[&[0x9f], fields, &[0xff]]);
        let break_first_body = cat(&[&[0x9f, 0xff], fields]);
        let h_after_body = cat(&[&[0x82], &after_body, &sig]);
        let h_after_both = cat(&[&[0x9f], &after_body, &sig, &[0xff]]);
        let h_bf_body = cat(&[&[0x82], &break_first_body, &sig]);
        let h_bf_header = cat(&[&[0x9f, 0xff], &body, &sig]);
        let ok =
            |h: &[u8]| dugite_serialization::decode_wire_wrapped_block_header(&wrap_header(hfc, h));
        ok(&header).unwrap();
        let d = ok(&h_after_body).unwrap_or_else(|e| panic!("{name}: `9f .. ff` body: {e}"));
        ok(&h_after_both).unwrap_or_else(|e| panic!("{name}: `9f .. ff` header: {e}"));
        assert_eq!(
            dugite_serialization::encode_header_body_for_kes(&d),
            body,
            "{name}: an indefinite body re-encodes to the canonical one"
        );
        assert!(ok(&h_bf_body).is_err(), "{name}: `9f ff` body");
        assert!(ok(&h_bf_header).is_err(), "{name}: `9f ff` header");
        let _ = era;
    }
}

// ---------------------------------------------------------------------------
// Pre-Conway: ShelleyTx, Update, certificates, MIR
// ---------------------------------------------------------------------------

/// `ShelleyTx` is `RecD` at every version (`Shelley/Tx.hs:188`).
#[test]
fn shelley_tx_envelope_takes_the_break_first_form() {
    let b = body(&[]);
    for era_id in [1u16, 2, 3] {
        let definite = cat(&[&[0x83], &b, &[0xa0, 0xf6]]);
        let break_first = cat(&[&[0x9f, 0xff], &b, &[0xa0, 0xf6]]);
        let after = cat(&[&[0x9f], &b, &[0xa0, 0xf6, 0xff]]);
        decode_transaction(era_id, &definite).unwrap_or_else(|e| panic!("era {era_id}: {e}"));
        decode_transaction(era_id, &break_first)
            .unwrap_or_else(|e| panic!("era {era_id} `9f ff`: {e}"));
        assert!(
            decode_transaction(era_id, &after).is_err(),
            "era {era_id} `9f .. ff`"
        );
    }
}

/// `AlonzoTx` is `decodeRecordNamed "AlonzoTx" fst` (`Alonzo/Tx.hs:541`): field-reading, the
/// `isValid` flag optional.
#[test]
fn alonzo_family_tx_envelope_is_field_reading() {
    let b = body(&[]);
    for era_id in [4u16, 5, 6] {
        for (flag, size) in [(&[][..], 3), (&[0xf5][..], 4)] {
            let after = cat(&[&[0x9f], &b, &[0xa0], flag, &[0xf6, 0xff]]);
            let break_first = cat(&[&[0x9f, 0xff], &b, &[0xa0], flag, &[0xf6]]);
            let definite = cat(&[&[0x80 + size as u8], &b, &[0xa0], flag, &[0xf6]]);
            decode_transaction(era_id, &definite)
                .unwrap_or_else(|e| panic!("{era_id}/{size}: {e}"));
            decode_transaction(era_id, &after)
                .unwrap_or_else(|e| panic!("era {era_id} size {size} `9f .. ff`: {e}"));
            assert!(
                decode_transaction(era_id, &break_first).is_err(),
                "era {era_id} size {size} `9f ff`"
            );
        }
    }
}

/// `Update` is `RecD Update <! From <! From`, ungated (`Shelley/PParams.hs:267`).
#[test]
fn pre_conway_update_takes_the_break_first_form() {
    let ppu = vec![0xa1, 0x00, 0x18, 0x2c];
    let proposals = cat(&[&[0xa1], &bstr(&[0x70; 28]), &ppu]);
    for (era_id, name) in [(1u16, "shelley"), (4, "alonzo"), (5, "babbage")] {
        let update = |form: Form| rec(form, &[proposals.clone(), vec![0x05]]);
        let tx_with = |form: Form| {
            let b = body(&[(0x06, update(form))]);
            cat(&[&[0x83], &b, &[0xa0, 0xf6]])
        };
        let b = |era_id: u16, form: Form| decode_transaction(era_id, &tx_with(form));
        // Shelley takes the envelope as an array(3) here: any era routes through the same body
        b(era_id, Form::Definite).unwrap_or_else(|e| panic!("{name}: definite: {e}"));
        b(era_id, Form::BreakFirst).unwrap_or_else(|e| panic!("{name}: `9f ff`: {e}"));
        assert!(b(era_id, Form::After).is_err(), "{name}: `9f .. ff`");
    }
}

/// Shelley-family certificates are `decodeRecordSum "ShelleyTxCert"`, credentials
/// `decodeRecordSum "Credential"`, MIR `decodeRecordNamed "MIRCert"`: field-reading.
#[test]
fn pre_conway_certificates_credentials_and_mir_accept_indefinite_arrays() {
    let cred = |form: Form| rec(form, &[vec![0x00], bstr(&[0x33; 28])]);
    let mir = |form: Form| {
        rec(
            form,
            &[vec![0x00], cat(&[&[0xa1], &cred(Form::Definite), &[0x05]])],
        )
    };
    for era_id in [1u16, 2, 3, 4, 5] {
        for (cert_form, cred_form, mir_form) in [
            (Form::After, Form::Definite, Form::Definite),
            (Form::Definite, Form::After, Form::Definite),
        ] {
            let c = cat(&[&rec(cert_form, &[vec![0x00], cred(cred_form)])[..]]);
            let b = body(&[(0x04, arr(&[c]))]);
            let t = cat(&[&[0x83], &b, &[0xa0, 0xf6]]);
            decode_transaction(era_id, &t)
                .unwrap_or_else(|e| panic!("era {era_id} {cert_form:?}/{cred_form:?}: {e}"));
            let _ = mir_form;
        }
        // MIR: `[6, [pot, {cred => delta}]]` with an indefinite MIRCert record
        let c = rec(Form::Definite, &[vec![0x06], mir(Form::After)]);
        let b = body(&[(0x04, arr(&[c]))]);
        let t = cat(&[&[0x83], &b, &[0xa0, 0xf6]]);
        decode_transaction(era_id, &t).unwrap_or_else(|e| panic!("era {era_id} MIR: {e}"));
        // a break-first `RecD` form is NOT valid for a `decodeRecordNamed` record
        let c = rec(Form::Definite, &[vec![0x00], cred(Form::BreakFirst)]);
        let b = body(&[(0x04, arr(&[c]))]);
        let t = cat(&[&[0x83], &b, &[0xa0, 0xf6]]);
        assert!(
            decode_transaction(era_id, &t).is_err(),
            "era {era_id}: `9f ff` credential"
        );
        // a certificate array that declares the wrong size is refused
        let bad = rec(
            Form::Definite,
            &[vec![0x00], cred(Form::Definite), vec![0x00]],
        );
        let b = body(&[(0x04, arr(&[bad]))]);
        let t = cat(&[&[0x83], &b, &[0xa0, 0xf6]]);
        assert!(
            decode_transaction(era_id, &t).is_err(),
            "era {era_id}: oversized certificate"
        );
    }
}

/// `TxIn`, `WitVKey` and `BootstrapWitness` are `decodeRecordNamed` in every era.
#[test]
fn tx_inputs_and_witnesses_accept_indefinite_arrays_in_every_era() {
    for (era_id, era) in [(1u16, 2u8), (3, 4), (4, 5), (5, 6), (6, 7)] {
        let txin = rec(Form::After, &[bstr(&[0xaa; 32]), vec![0x00]]);
        let b = cat(&[
            &[0xa4, 0x00, 0x81],
            &txin,
            &[0x01, 0x80, 0x02, 0x00, 0x03, 0x00],
        ]);
        let wit = rec(Form::After, &[bstr(&[0x01; 32]), bstr(&[0x02; 64])]);
        let w = cat(&[&[0xa1, 0x00, 0x81], &wit]);
        let envelope = if era_id <= 3 {
            cat(&[&[0x83], &b, &w, &[0xf6]])
        } else {
            cat(&[&[0x84], &b, &w, &[0xf5, 0xf6]])
        };
        decode_transaction(era_id, &envelope).unwrap_or_else(|e| panic!("era {era_id}: {e}"));
        let _ = era;
    }
}

/// A whole block is `decodeRecordNamed "Block"`: `9f <components> ff` decodes in every era.
#[test]
fn indefinite_block_arrays_decode_in_every_era() {
    for (name, has_invalid) in [
        ("shelley", false),
        ("mary", false),
        ("alonzo", true),
        ("babbage", true),
        ("conway", true),
    ] {
        let full = load_vector(name);
        // `82 <era> <array head> <components...>` -> `82 <era> 9f <components...> ff`
        let mut d = minicbor::Decoder::new(&full);
        d.array().unwrap();
        d.u64().unwrap();
        let head_pos = d.position();
        let n = d.array().unwrap().unwrap();
        assert_eq!(n, if has_invalid { 5 } else { 4 });
        let comps_start = d.position();
        let indef = cat(&[&full[..head_pos], &[0x9f], &full[comps_start..], &[0xff]]);
        decode_block(&full).unwrap_or_else(|e| panic!("{name}: definite: {e}"));
        decode_block(&indef).unwrap_or_else(|e| panic!("{name}: indefinite block: {e}"));
        decode_block_minimal(&indef).unwrap_or_else(|e| panic!("{name}: minimal: {e}"));
    }
}

/// `prevNonce` is not in the pinned Praos `HeaderBody` (ten fields, `Praos/BlockHeader.hs:85-106,
/// 203-216`), which Dijkstra also uses: neither the break-first form nor a definite `array(11)`
/// takes an 11th element, in any era.
#[test]
fn break_first_header_body_does_not_take_a_prev_nonce() {
    let (_, header) = fixture_header("conway");
    let (body, sig) = split_header(&header);
    let fields = &body[1..];
    for nonce in [vec![0xf6], bstr(&[0x77; 32])] {
        let eleven_break_first = cat(&[&[0x9f, 0xff], fields, &nonce]);
        let h = cat(&[&[0x82], &eleven_break_first, &sig]);
        let h_both = cat(&[&[0x9f, 0xff], &eleven_break_first, &sig]);
        for storage_tag in [7u8, 8] {
            for h in [&h, &h_both] {
                assert!(
                    decode_wrapped_block_header(&wrap_header(storage_tag, h)).is_err(),
                    "tag {storage_tag}: an 11th element after `9f ff <10 fields>`"
                );
            }
        }
    }
    // the definite eleven-element body, under either tag
    for nonce in [vec![0xf6], bstr(&[0x77; 32])] {
        let definite_eleven = cat(&[&[0x8b], fields, &nonce]);
        let h = cat(&[&[0x82], &definite_eleven, &sig]);
        assert!(decode_wrapped_block_header(&wrap_header(8, &h)).is_err());
        assert!(decode_wrapped_block_header(&wrap_header(7, &h)).is_err());
    }
}

// ---------------------------------------------------------------------------
// Decoder-version-12 arrays: the `(a, b)` tuple and `CertifiedVRF`
// ---------------------------------------------------------------------------

/// A tx body whose output is an indefinite-length map `bf 00 <addr> 01 <coin> ff` and whose
/// certificate list is an indefinite array: the whole body is `bf .. ff`.
fn indefinite_body() -> Vec<u8> {
    let output = cat(&[
        &[0xbf, 0x00],
        &addr(),
        &[0x01, 0x1a, 0x00, 0x0f, 0x42, 0x40, 0xff],
    ]);
    // key 4: certificates `9f [7, stake_credential, coin] ff` (a registration with a deposit)
    let cred = cat(&[&[0x9f, 0x00], &bstr(&[0x22; 28]), &[0xff]]);
    let cert = cat(&[&[0x9f, 0x07], &cred, &[0x1a, 0x00, 0x1e, 0x84, 0x80, 0xff]]);
    cat(&[
        &[0xbf, 0x00, 0x9f, 0xff, 0x01, 0x9f],
        &output,
        &[0xff, 0x02, 0x1a, 0x00, 0x02, 0x00, 0x00, 0x04, 0x9f],
        &cert,
        &[0xff, 0xff],
    ])
}

/// An indefinite-length output map and certificate array are accepted by the transaction
/// decoder, and the transaction id is the hash of the ORIGINAL body bytes: re-encoding the
/// decoded body would give the definite form and a different id.
#[test]
fn an_indefinite_form_body_is_hashed_over_its_original_bytes() {
    let b = indefinite_body();
    for era in [CONWAY, DIJKSTRA] {
        let bytes = if era == DIJKSTRA {
            dijkstra_tx(&b, &[0xa0])
        } else {
            tx(&b, &[0xa0])
        };
        let t = decode_transaction(era, &bytes).unwrap_or_else(|e| panic!("era {era}: {e}"));
        assert_eq!(t.body.outputs.len(), 1, "era {era}");
        assert_eq!(t.body.certificates.len(), 1, "era {era}");
        assert_eq!(t.hash, blake2b_256(&b), "era {era}: tx id");
        assert_eq!(t.raw_body_cbor.as_deref(), Some(&b[..]), "era {era}");
    }
}

/// The redeemers map `{[0, 0] => value}` with `value` as given.
fn redeemers_with_value(value: &[u8]) -> Vec<u8> {
    cat(&[&[0xa1, 0x05, 0xa1, 0x82, 0x00, 0x00], value])
}

/// `decCBOR @(Data, ExUnits)` is `decodeTuple 2`: a definite `array(2)` below decoder version 12
/// (Conway), and from 12 (Dijkstra) a record that also takes `9f <2 fields> ff`
/// (`DecCBOR.hs:297-303` @95b369053fd3). The break-first `9f ff <fields>` is no tuple form in
/// either, and a tuple with the wrong number of elements is refused.
#[test]
fn the_redeemer_value_tuple_is_indefinite_only_from_decoder_version_12() {
    let ex_units = arr(&[vec![0x01], vec![0x01]]);
    let definite = cat(&[&[0x82, 0x01], &ex_units]);
    let after = cat(&[&[0x9f, 0x01], &ex_units, &[0xff]]);
    let break_first = cat(&[&[0x9f, 0xff, 0x01], &ex_units]);
    let one = cat(&[&[0x9f, 0x01, 0xff]]);
    let three = cat(&[&[0x9f, 0x01], &ex_units, &[0x00, 0xff]]);
    let no_break = cat(&[&[0x9f, 0x01], &ex_units]);

    for (era, indefinite_ok) in [(CONWAY, false), (DIJKSTRA, true)] {
        let ok = |v: &[u8]| ok_tx(era, &body(&[]), &redeemers_with_value(v));
        ok(&definite).unwrap_or_else(|e| panic!("era {era}: definite: {e}"));
        assert_eq!(ok(&after).is_ok(), indefinite_ok, "era {era}: `9f .. ff`");
        for (what, v) in [
            ("break-first", &break_first),
            ("one element", &one),
            ("three elements", &three),
            ("no break", &no_break),
        ] {
            assert!(ok(v).is_err(), "era {era}: {what}");
        }
    }

    // Through the block decoders (the real consumers), both modes.
    for (block_era, indefinite_ok) in [(7u8, false), (8u8, true)] {
        let w = redeemers_with_value(&after);
        assert_eq!(
            ok_block(block_era, false, &body(&[]), &w).is_ok(),
            indefinite_ok,
            "block era {block_era}"
        );
        assert_eq!(
            ok_block(block_era, true, &body(&[]), &w).is_ok(),
            indefinite_ok,
            "minimal block era {block_era}"
        );
    }

    // The witness set keeps its original bytes (they are what the script-data hash and the
    // block body hash cover), not a definite re-encoding of the redeemers.
    let w = redeemers_with_value(&after);
    let wits = cat(&[&w[..1], &w[1..]]);
    let t = decode_transaction(DIJKSTRA, &dijkstra_tx(&body(&[]), &wits)).unwrap();
    assert_eq!(t.raw_witness_cbor.as_deref(), Some(&wits[..]));
    assert_eq!(
        t.witness_set.raw_redeemers_cbor.as_deref(),
        Some(&w[2..]),
        "redeemers keep their original bytes"
    );
}

/// The Conway redeemers forms with an indefinite array or map in them, against cardano-node
/// 11.2.4's cardano-cli (11.7.0.0, git rev 206291115d).
///
/// Measured with `cardano-cli conway transaction txid --tx-file`, offline, on the transaction
/// `84 <MEASURED_BODY> a1 05 <redeemers> f5 f6`. Those accepted all have the id
/// `db32ba3d229ec0f7af5e381379eaaefdd05585ed760fec9627c9603ca3da3f5e`. The refusals, all
/// `DecoderErrorDeserialiseFailure "Shelley Tx" (DeserialiseFailure <offset> <message>)`:
///
/// - `a18200009f00820102ff`, at 57: `expected list len`
/// - `a182000082009f0102ff`, at 60, and `81840000009f0102ff`, at 59: `An error occured while
///   decoding RecD.\nError: Excess terms in array`
///
/// The blocks are not measured. The ledger has one decoder for both.
#[test]
fn conway_redeemers_forms_are_accepted_and_refused_as_by_cardano_cli() {
    const MEASURED_BODY: &str = "a300d901028182582011111111111111111111111111111111\
                                 11111111111111111111111111111111000180021a000f4240";
    let measured_body = hex::decode(MEASURED_BODY).unwrap();
    for (what, redeemers, accepted) in [
        ("map", "a18200008200820102", true),
        ("map, indefinite", "bf8200008200820102ff", true),
        ("map, key indefinite", "a19f0000ff8200820102", true),
        ("map, value indefinite", "a18200009f00820102ff", false),
        ("map, ex_units 9f .. ff", "a182000082009f0102ff", false),
        ("map, ex_units 9f ff ..", "a182000082009fff0102", true),
        ("list", "8184000000820102", true),
        ("list, indefinite", "9f84000000820102ff", true),
        ("list, element indefinite", "819f000000820102ff", true),
        ("list, ex_units 9f .. ff", "81840000009f0102ff", false),
        ("list, ex_units 9f ff ..", "81840000009fff0102", true),
    ] {
        let wits = cat(&[&[0xa1, 0x05], &hex::decode(redeemers).unwrap()]);
        for (through, result) in [
            ("tx", ok_tx(CONWAY, &measured_body, &wits)),
            ("block", ok_block(7, false, &measured_body, &wits)),
            ("minimal block", ok_block(7, true, &measured_body, &wits)),
        ] {
            assert_eq!(result.is_ok(), accepted, "{what}, {through}: {result:?}");
        }
    }
}

/// The header with its VRF certificate (`CertifiedVRF`, body field 5) in the indefinite form
/// `9f <output> <proof> ff`. Returns `(era, header)`.
fn header_with_indefinite_vrf_cert() -> (u8, Vec<u8>) {
    let (era, header) = fixture_header("conway");
    let (body, sig) = split_header(&header);
    let mut d = minicbor::Decoder::new(&body);
    assert_eq!(d.array().unwrap(), Some(10));
    let mut spans = Vec::new();
    for _ in 0..10 {
        let s = d.position();
        d.skip().unwrap();
        spans.push((s, d.position()));
    }
    let (s, e) = spans[5];
    assert_eq!(body[s], 0x82, "the fixture's vrf cert is array(2)");
    let patched = cat(&[&body[..s], &[0x9f], &body[s + 1..e], &[0xff], &body[e..]]);
    (era, cat(&[&[0x82], &patched, &sig]))
}

/// `CertifiedVRF` is `enforceSize 2` (definite only) below decoder version 12 and a field-reading
/// `decodeRecordNamed` from 12 (`DecCBOR.hs:640-653` @95b369053fd3): the Dijkstra header takes an
/// indefinite certificate, the Conway header does not.
#[test]
fn the_vrf_certificate_is_indefinite_only_from_decoder_version_12() {
    let (_, header) = header_with_indefinite_vrf_cert();
    // wire index 6 = Conway, 7 = Dijkstra (the storage tags are one higher)
    let conway = decode_wrapped_block_header(&wrap_header(7, &header));
    assert!(conway.is_err(), "Conway: {conway:?}");
    let dijkstra = decode_wrapped_block_header(&wrap_header(8, &header))
        .unwrap_or_else(|e| panic!("Dijkstra: {e}"));
    assert_eq!(
        dijkstra.header_hash,
        blake2b_256(&header),
        "hash over the wire bytes"
    );
}
