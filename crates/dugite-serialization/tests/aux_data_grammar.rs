//! Auxiliary data decodes with exactly the grammar cardano-ledger applies to each era (#1169).
//!
//! Before this, an outer shape the decoder did not recognise (an indefinite array, an array of
//! the wrong length, a scalar, a Shelley `[metadata, scripts]`, a tag in Allegra or Mary) was
//! accepted without being decoded, so its contents were never checked. `9f a0 81 83 05 19 07d0 00 ff`
//! carries the Conway script `[5, 2000, 0]` (it fails `matchSize`) and decoded without error.
//!
//! The accept table, from cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5:
//!
//! | outer shape                         | Shelley | Allegra, Mary | Alonzo - Conway | Dijkstra |
//! |-------------------------------------|---------|---------------|-----------------|----------|
//! | map (definite or indefinite)        | yes     | yes           | yes             | yes      |
//! | `[metadata, scripts]`, definite     | no      | yes           | yes             | yes      |
//! | `[metadata, scripts]`, indefinite   | no      | no            | no              | yes      |
//! | any other array length              | no      | no            | no              | no       |
//! | `#6.259 {..}`                       | no      | no            | yes             | yes      |
//! | scalar, bytes, text, other tag      | no      | no            | no              | no       |
//!
//! (`Shelley/TxAuxData.hs:63-68`, `Allegra/TxAuxData.hs:185-210`, `Alonzo/TxAuxData.hs:210-313`;
//! the `RecD` / `decodeRecordNamed` split is `Coders.hs:482` against `Decoder.hs:700-720`.)

use dugite_serialization::decode_transaction;

const SHELLEY: u16 = 1;
const ALLEGRA: u16 = 2;
const MARY: u16 = 3;
const ALONZO: u16 = 4;
const BABBAGE: u16 = 5;
const CONWAY: u16 = 6;
const DIJKSTRA: u16 = 7;
const ALL: [u16; 7] = [SHELLEY, ALLEGRA, MARY, ALONZO, BABBAGE, CONWAY, DIJKSTRA];

fn name(era: u16) -> &'static str {
    [
        "", "Shelley", "Allegra", "Mary", "Alonzo", "Babbage", "Conway", "Dijkstra",
    ][era as usize]
}

fn h(s: &str) -> Vec<u8> {
    hex::decode(s.replace(' ', "")).expect("hex")
}

/// `{0: 1}`
const META: &str = "a1 00 01";
/// `[5, 2000]`: `InvalidHereafter 2000`.
const SCRIPT: &str = "82 05 19 07d0";
/// `[5, 2000, 0]`: the same constructor declared as an array of three.
const BAD_SCRIPT: &str = "83 05 19 07d0 00";

/// A standalone transaction carrying `aux`. `isValid` exists from Alonzo to Conway; Shelley,
/// Allegra and Mary (`ShelleyTx`) and Dijkstra (CIP-0167) have none.
fn tx(era: u16, aux: &[u8]) -> Vec<u8> {
    let has_is_valid = (4..=6).contains(&era);
    let mut v = vec![if has_is_valid { 0x84 } else { 0x83 }];
    v.extend_from_slice(&[0xa4, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x03, 0x00]);
    v.push(0xa0);
    if has_is_valid {
        v.push(0xf5);
    }
    v.extend_from_slice(aux);
    v
}

fn decodes(era: u16, aux: &str) -> bool {
    decode_transaction(era, &tx(era, &h(aux))).is_ok()
}

/// Assert `aux` is accepted by exactly the eras in `accepted`.
fn expect(label: &str, aux: &str, accepted: &[u16]) {
    for era in ALL {
        let want = accepted.contains(&era);
        let got = decodes(era, aux);
        assert_eq!(
            got,
            want,
            "{label}: {} should {} `{aux}`",
            name(era),
            if want { "accept" } else { "reject" }
        );
    }
}

const ALLEGRA_UP: [u16; 6] = [ALLEGRA, MARY, ALONZO, BABBAGE, CONWAY, DIJKSTRA];
const ALONZO_UP: [u16; 4] = [ALONZO, BABBAGE, CONWAY, DIJKSTRA];

// -- the issue's shapes --------------------------------------------------------------------

#[test]
fn indefinite_array_around_a_bad_script_is_rejected_in_every_era() {
    // `9f a0 81 83 05 19 07d0 00 ff`
    expect(
        "indefinite array, bad script",
        &format!("9f a0 81 {BAD_SCRIPT} ff"),
        &[],
    );
}

#[test]
fn array_of_three_around_a_bad_script_is_rejected_in_every_era() {
    // `83 a0 81 83 05 19 07d0 00 00`
    expect(
        "array(3), bad script",
        &format!("83 a0 81 {BAD_SCRIPT} 00"),
        &[],
    );
}

#[test]
fn bad_script_is_rejected_in_every_form_that_carries_scripts() {
    expect(
        "definite array, bad script",
        &format!("82 a0 81 {BAD_SCRIPT}"),
        &[],
    );
    expect(
        "tag 259, bad script",
        &format!("d9 0103 a1 01 81 {BAD_SCRIPT}"),
        &[],
    );
    // The control: the same forms with a correctly sized script.
    expect(
        "definite array, good script",
        &format!("82 a0 81 {SCRIPT}"),
        &ALLEGRA_UP,
    );
    expect(
        "tag 259, good script",
        &format!("d9 0103 a1 01 81 {SCRIPT}"),
        &ALONZO_UP,
    );
}

// -- outer shape ---------------------------------------------------------------------------

#[test]
fn bare_metadata_map_is_accepted_everywhere() {
    expect("map", META, &ALL);
    expect("indefinite map", "bf 00 01 ff", &ALL);
    expect("empty map", "a0", &ALL);
}

#[test]
fn definite_two_array_is_accepted_from_allegra() {
    expect("[meta, []]", &format!("82 {META} 80"), &ALLEGRA_UP);
    expect(
        "[meta, [script]]",
        &format!("82 {META} 81 {SCRIPT}"),
        &ALLEGRA_UP,
    );
    expect(
        "[meta, indefinite []]",
        &format!("82 {META} 9f ff"),
        &ALLEGRA_UP,
    );
}

#[test]
fn indefinite_two_array_is_accepted_only_from_decoder_version_12() {
    // `Coders.hs:482`: below 12 the `RecD` break check precedes the fields.
    expect("9f meta [] ff", &format!("9f {META} 80 ff"), &[DIJKSTRA]);
    expect(
        "9f meta [script] ff",
        &format!("9f {META} 81 {SCRIPT} ff"),
        &[DIJKSTRA],
    );
}

#[test]
fn the_recd_break_first_reading_is_reproduced() {
    // Below version 12 `decodeRecordNamed "RecD"` has an empty body: the break is read right
    // after the head and the fields are read after it. `9f ff <map> <list>` is therefore a
    // valid value of 4 items worth of bytes. Version 12 reads the fields first and then
    // finds the map where it wanted a break.
    expect(
        "9f ff meta []",
        &format!("9f ff {META} 80"),
        &[ALLEGRA, MARY, ALONZO, BABBAGE, CONWAY],
    );
}

#[test]
fn arrays_of_any_other_length_are_rejected() {
    for n in [0u8, 1, 3, 4] {
        let mut aux = format!("{:02x} {META} 80", 0x80 + n);
        if n == 3 {
            aux.push_str(" 00");
        }
        expect(&format!("array({n})"), &aux, &[]);
    }
    expect("array(1) of a map", &format!("81 {META}"), &[]);
    expect("array(0)", "80", &[]);
    expect(
        "indefinite array of three",
        &format!("9f {META} 80 00 ff"),
        &[],
    );
}

#[test]
fn array_with_swapped_or_wrong_typed_elements_is_rejected() {
    expect("[scripts, meta]", &format!("82 80 {META}"), &[]);
    expect("[meta, meta]", &format!("82 {META} {META}"), &[]);
    expect("[[], []]", "82 80 80", &[]);
    expect("[meta, null]", &format!("82 {META} f6"), &[]);
}

#[test]
fn tag_259_is_accepted_from_alonzo_only() {
    expect("tag 259 {}", "d9 0103 a0", &ALONZO_UP);
    expect(
        "tag 259 {0: meta}",
        &format!("d9 0103 a1 00 {META}"),
        &ALONZO_UP,
    );
    expect("tag 259 indefinite map", "d9 0103 bf ff", &ALONZO_UP);
    // The tag number may be written in a wider encoding.
    expect("tag 259 as 4 bytes", "da 00000103 a0", &ALONZO_UP);
}

#[test]
fn any_other_tag_or_scalar_is_rejected() {
    expect("tag 258", "d9 0102 a0", &[]);
    expect("tag 260", "d9 0104 a0", &[]);
    expect("tag 24", "d8 18 41 a0", &[]);
    expect("tag 259 over an array", "d9 0103 80", &[]);
    expect("tag 259 over null", "d9 0103 f6", &[]);
    expect("tag 259 over a scalar", "d9 0103 01", &[]);
    expect("nested tag", "d9 0103 d9 0103 a0", &[]);
    expect("uint", "01", &[]);
    expect("negative", "20", &[]);
    expect("bytes", "40", &[]);
    expect("text", "60", &[]);
    expect("true", "f5", &[]);
    expect("float", "f9 0000", &[]);
}

#[test]
fn null_aux_data_is_the_absence_of_aux_data() {
    for era in ALL {
        let t = decode_transaction(era, &tx(era, &[0xf6])).expect("null aux decodes");
        assert!(t.auxiliary_data.is_none(), "{}", name(era));
    }
}

// -- tag 259 keys --------------------------------------------------------------------------

#[test]
fn tag_259_keys_follow_guard_plutus() {
    let plutus = "81 43 010203";
    // 0 and 1: no guard. 2: PV 5, 3: PV 7, 4: PV 9, 5: PV 12.
    expect("key 0", &format!("d9 0103 a1 00 {META}"), &ALONZO_UP);
    expect("key 1", "d9 0103 a1 01 80", &ALONZO_UP);
    expect("key 2", &format!("d9 0103 a1 02 {plutus}"), &ALONZO_UP);
    expect(
        "key 3",
        &format!("d9 0103 a1 03 {plutus}"),
        &[BABBAGE, CONWAY, DIJKSTRA],
    );
    expect(
        "key 4",
        &format!("d9 0103 a1 04 {plutus}"),
        &[CONWAY, DIJKSTRA],
    );
    expect("key 5", &format!("d9 0103 a1 05 {plutus}"), &[DIJKSTRA]);
}

#[test]
fn tag_259_unknown_duplicate_and_mistyped_keys_are_rejected() {
    expect("key 6", "d9 0103 a1 06 80", &[]);
    expect("key 24", "d9 0103 a1 18 18 80", &[]);
    expect("text key", "d9 0103 a1 61 30 80", &[]);
    expect("negative key", "d9 0103 a1 20 80", &[]);
    expect(
        "duplicate key 0",
        &format!("d9 0103 a2 00 {META} 00 {META}"),
        &[],
    );
    expect(
        "duplicate key 1, indefinite map",
        "d9 0103 bf 01 80 01 80 ff",
        &[],
    );
    expect("key 0 not a map", "d9 0103 a1 00 80", &[]);
    expect("key 1 not a list", &format!("d9 0103 a1 01 {META}"), &[]);
    expect("key 2 not a list", "d9 0103 a1 02 43 010203", &[]);
    expect("plutus script not bytes", "d9 0103 a1 02 81 01", &[]);
}

#[test]
fn plutus_script_may_be_an_indefinite_byte_string_only_from_version_12() {
    expect(
        "indefinite plutus bytes",
        "d9 0103 a1 02 81 5f 42 0102 41 03 ff",
        &[DIJKSTRA],
    );
}

#[test]
fn tag_259_native_scripts_use_the_era_dialect() {
    // `[6, [0, h]]`: a Dijkstra-only tag.
    let guard = format!("82 06 82 00 58 1c {}", "33".repeat(28));
    expect(
        "tag 6 in tag 259",
        &format!("d9 0103 a1 01 81 {guard}"),
        &[DIJKSTRA],
    );
    expect(
        "tag 6 in the array form",
        &format!("82 a0 81 {guard}"),
        &[DIJKSTRA],
    );
}

// -- the metadata map ----------------------------------------------------------------------

#[test]
fn a_repeated_metadata_label_is_rejected_from_decoder_version_9() {
    let dup = "a2 00 01 00 02";
    expect("bare", dup, &[SHELLEY, ALLEGRA, MARY, ALONZO, BABBAGE]);
    expect(
        "in an array",
        &format!("82 {dup} 80"),
        &[ALLEGRA, MARY, ALONZO, BABBAGE],
    );
    expect(
        "in tag 259",
        &format!("d9 0103 a1 00 {dup}"),
        &[ALONZO, BABBAGE],
    );
}

#[test]
fn metadata_must_be_a_map() {
    expect("tag 259 key 0 an array", "d9 0103 a1 00 82 00 01", &[]);
    expect("array form with a list", "82 82 00 01 80", &[]);
}

// -- raw bytes -----------------------------------------------------------------------------

#[test]
fn aux_data_keeps_its_wire_bytes() {
    // The aux-data hash covers the bytes as received, indefinite forms and wide integers
    // included.
    for (era, aux) in [
        (SHELLEY, "bf 00 01 ff"),
        (MARY, "82 a1 1800 01 80"),
        (CONWAY, "d9 0103 bf 00 a1 00 01 01 80 ff"),
        (DIJKSTRA, "9f a0 80 ff"),
    ] {
        let t = decode_transaction(era, &tx(era, &h(aux))).expect("decodes");
        let raw = t.auxiliary_data.unwrap().raw_cbor.unwrap();
        assert_eq!(raw, h(aux), "{}", name(era));
    }
}
