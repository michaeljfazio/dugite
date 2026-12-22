//! Bounds and required parts of other decoders, driven through `decode_transaction` and
//! `decode_block`: `ExUnits` (each field at most `Int64`), cost-model values (`Int64`), the
//! redeemer index (`Word32`), the empty Plutus script set (refused from decoder version 9), the
//! mandatory value of a map-form output, and the block body's auxiliary-data and `IsValid`
//! index ranges.
//!
//! Haskell (cardano-ledger `95b369053fd3`): `Plutus/ExUnits.hs:208-228`; `DecCBOR Int64`
//! (cborg `decodeInt64`); `Alonzo/TxWits.hs:759-768` (`scriptDecoderV9`);
//! `Babbage/TxOut.hs:672-675` (`requiredFields`); `Shelley/BlockBody/Internal.hs:232-245`
//! (`auxDataSeqDecoder`) and `Alonzo/BlockBody/Internal.hs:241-247` (`all inRange isValIdxs`).

use dugite_primitives::hash::blake2b_256;
use dugite_primitives::transaction::Transaction;
use dugite_serialization::{compute_block_body_hash, decode_block, decode_transaction};

const ALLEGRA: u16 = 2;
const MARY: u16 = 3;
const ALONZO: u16 = 4;
const BABBAGE: u16 = 5;
const CONWAY: u16 = 6;
const DIJKSTRA: u16 = 7;

fn head(major: u8, n: usize) -> Vec<u8> {
    if n < 24 {
        vec![major << 5 | n as u8]
    } else if n < 256 {
        vec![major << 5 | 24, n as u8]
    } else {
        vec![major << 5 | 25, (n >> 8) as u8, n as u8]
    }
}

fn bytes(content: &[u8]) -> Vec<u8> {
    let mut v = head(2, content.len());
    v.extend_from_slice(content);
    v
}

fn uint(n: u64) -> Vec<u8> {
    if n < 24 {
        vec![n as u8]
    } else if n < 256 {
        vec![0x18, n as u8]
    } else if n < 65536 {
        vec![0x19, (n >> 8) as u8, n as u8]
    } else if n <= u64::from(u32::MAX) {
        let mut v = vec![0x1a];
        v.extend((n as u32).to_be_bytes());
        v
    } else {
        let mut v = vec![0x1b];
        v.extend(n.to_be_bytes());
        v
    }
}

/// What a case varies.
struct Case {
    era: u16,
    tx_index: u64,
    /// The raw CBOR of the certificate array (key 4), or none.
    certs: Option<Vec<u8>>,
    vkey: Vec<u8>,
    signature: Vec<u8>,
    bootstrap: Option<[Vec<u8>; 4]>,
    /// Extra body entries: (key, raw CBOR value).
    extra: Vec<(u8, Vec<u8>)>,
    /// Extra witness-set entries: (key, raw CBOR value).
    ws_extra: Vec<(u8, Vec<u8>)>,
    /// A replacement for the single output (`[address, coin]`), raw CBOR.
    output: Option<Vec<u8>>,
    /// A replacement for the whole witness set, raw CBOR.
    ws: Option<Vec<u8>>,
}

impl Case {
    fn new(era: u16) -> Self {
        Case {
            era,
            tx_index: 0,
            certs: None,
            vkey: vec![0x41; 32],
            signature: vec![0x42; 64],
            bootstrap: None,
            extra: Vec::new(),
            ws_extra: Vec::new(),
            output: None,
            ws: None,
        }
    }

    fn cbor(&self) -> Vec<u8> {
        let mut body = vec![0u8];
        let mut entries = 0u8;
        // 0: inputs [[txid, index]]
        body.extend([0x00, 0x81, 0x82]);
        body.extend(bytes(&[0x01; 32]));
        body.extend(uint(self.tx_index));
        entries += 1;
        // 1: outputs [[address, coin]]
        let mut addr = vec![0x61];
        addr.extend([0x11u8; 28]);
        body.push(0x01);
        if let Some(o) = &self.output {
            body.push(0x81);
            body.extend(o);
        } else {
            body.extend([0x81, 0x82]);
            body.extend(bytes(&addr));
            body.extend(uint(3_000_000));
        }
        entries += 1;
        // 2: fee
        body.push(0x02);
        body.extend(uint(200_000));
        entries += 1;
        if self.era <= 3 {
            body.push(0x03);
            body.extend(uint(1_000_000));
            entries += 1;
        }
        if let Some(c) = &self.certs {
            body.push(0x04);
            body.extend(c);
            entries += 1;
        }
        for (k, v) in &self.extra {
            body.extend(uint(u64::from(*k)));
            body.extend(v);
            entries += 1;
        }
        body[0] = 0xa0 | entries;

        let mut ws = vec![0xa1, 0x00, 0x81, 0x82];
        ws.extend(bytes(&self.vkey));
        ws.extend(bytes(&self.signature));
        if let Some([vk, sig, cc, attrs]) = &self.bootstrap {
            ws[0] = 0xa2;
            ws.extend([0x02, 0x81, 0x84]);
            ws.extend(bytes(vk));
            ws.extend(bytes(sig));
            ws.extend(bytes(cc));
            ws.extend(bytes(attrs));
        }

        for (k, v) in &self.ws_extra {
            ws[0] += 1;
            ws.extend(uint(u64::from(*k)));
            ws.extend(v);
        }
        if let Some(raw) = &self.ws {
            ws = raw.clone();
        }

        let mut tx = Vec::new();
        if self.era == DIJKSTRA {
            tx.push(0x83);
            tx.extend(body);
            tx.extend(ws);
        } else if self.era >= ALONZO {
            tx.push(0x84);
            tx.extend(body);
            tx.extend(ws);
            tx.push(0xf5);
        } else {
            tx.push(0x83);
            tx.extend(body);
            tx.extend(ws);
        }
        tx.push(0xf6);
        tx
    }

    fn decode_tx(&self) -> Result<Transaction, String> {
        decode_transaction(self.era, &self.cbor()).map_err(|e| e.to_string())
    }

    fn decode(&self) -> Result<(), String> {
        self.decode_tx().map(|_| ())
    }
}

/// `Case` with a proposal procedure (body key 20) carrying `action`.
fn with_proposal(era: u16, action: Vec<u8>) -> Case {
    let mut reward = vec![0xe1];
    reward.extend([0x77u8; 28]);
    let mut p = vec![0x81, 0x84];
    p.extend(uint(500_000_000));
    p.extend(bytes(&reward));
    p.extend(action);
    p.extend([0x82, 0x61, b'u']);
    p.extend(bytes(&[0x99; 32]));
    let mut c = Case::new(era);
    c.extra.push((20, p));
    c
}

fn parameter_change(key: u8, value: Vec<u8>) -> Vec<u8> {
    let mut a = vec![0x84, 0x00, 0xf6, 0xa1];
    a.extend(uint(u64::from(key)));
    a.extend(value);
    a.push(0xf6);
    a
}

const I64_MAX: u64 = i64::MAX as u64;

#[test]
fn ex_units_above_int64_are_refused() {
    let ex = |mem: u64, steps: u64| {
        let mut v = vec![0x82];
        v.extend(uint(mem));
        v.extend(uint(steps));
        v
    };
    for era in [CONWAY, DIJKSTRA] {
        for key in [20u8, 21] {
            with_proposal(era, parameter_change(key, ex(I64_MAX, I64_MAX)))
                .decode()
                .unwrap_or_else(|e| panic!("era {era} key {key}: Int64 max: {e}"));
            for (m, s) in [(I64_MAX + 1, 0), (0, I64_MAX + 1), (u64::MAX, 1)] {
                let err = with_proposal(era, parameter_change(key, ex(m, s)))
                    .decode()
                    .expect_err(&format!("era {era} key {key}: {m}/{s}"));
                assert!(err.contains("Int64"), "era {era}: {err}");
            }
        }
    }
}

#[test]
fn a_cost_model_value_outside_int64_is_refused_never_wrapped() {
    let model = |v: Vec<u8>| {
        let mut m = vec![0xa1, 0x00, 0x81];
        m.extend(v);
        m
    };
    let max = vec![0x1b, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
    let min = vec![0x3b, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
    let over = vec![0x1b, 0x80, 0, 0, 0, 0, 0, 0, 0];
    let under = vec![0x3b, 0x80, 0, 0, 0, 0, 0, 0, 0];
    for era in [CONWAY, DIJKSTRA] {
        for ok in [&max, &min] {
            with_proposal(era, parameter_change(18, model(ok.clone())))
                .decode()
                .unwrap_or_else(|e| panic!("era {era}: {ok:?}: {e}"));
        }
        for bad in [&over, &under] {
            let err = with_proposal(era, parameter_change(18, model(bad.clone())))
                .decode()
                .expect_err(&format!("era {era}: {bad:?}"));
            assert!(err.contains("Int64"), "era {era}: {err}");
        }
    }
}

/// `{[tag, index]: [data, [mem, steps]]}`, the Conway redeemers map.
fn redeemers_with_index(index: u64) -> Vec<u8> {
    let mut r = vec![0xa1, 0x82, 0x00];
    r.extend(uint(index));
    r.extend([0x82, 0x01, 0x82, 0x01, 0x01]);
    r
}

#[test]
fn a_redeemer_index_above_word32_is_refused_never_truncated() {
    for era in [CONWAY, DIJKSTRA] {
        let mut ok = Case::new(era);
        ok.ws_extra
            .push((5, redeemers_with_index(u64::from(u32::MAX))));
        ok.decode()
            .unwrap_or_else(|e| panic!("era {era}: index 2^32-1: {e}"));
        let mut bad = Case::new(era);
        bad.ws_extra.push((5, redeemers_with_index(0x1_0000_0000)));
        let err = bad.decode().expect_err(&format!("era {era}: index 2^32"));
        assert!(err.contains("Word32"), "era {era}: {err}");
    }
}

/// `scriptDecoderV9`: from decoder version 9 an empty Plutus script set fails; below it the
/// plain list decoder takes an empty list.
#[test]
fn an_empty_plutus_script_set_is_refused_from_decoder_version_9() {
    let empty_set = vec![0xd9, 0x01, 0x02, 0x80];
    for (era, key) in [
        (CONWAY, 3u8),
        (CONWAY, 6),
        (CONWAY, 7),
        (DIJKSTRA, 3),
        (DIJKSTRA, 6),
        (DIJKSTRA, 7),
    ] {
        let mut c = Case::new(era);
        c.ws_extra.push((key, empty_set.clone()));
        let err = c.decode().expect_err(&format!("era {era} key {key}"));
        assert!(
            err.contains("Empty list of scripts"),
            "era {era} key {key}: {err}"
        );
    }
    for (era, key) in [(ALONZO, 3u8), (5, 3), (5, 6)] {
        let mut c = Case::new(era);
        c.ws_extra.push((key, vec![0x80]));
        c.decode().unwrap_or_else(|e| {
            panic!("era {era} key {key}: an empty list is accepted below 9: {e}")
        });
    }
}

/// Which rule a witness-set field follows at decoder versions 9 to 11.
#[derive(Clone, Copy, PartialEq)]
enum Repeats {
    /// `decodeNonEmptyList` then `Set.fromList` / `Map.fromList`: a repeat collapses.
    Collapse,
    /// `scriptDecoderV9`: a repeat fails.
    Fail,
}

/// Every set-like witness field: key, one element, first era that has it, first era that takes
/// an element, repeats at Conway. Keys 6 and 7 are fields of every Alonzo-family witness set
/// (`txWitnessField`, L691-692), but an element needs a script language of the era.
fn witness_fields() -> Vec<(u8, Vec<u8>, u16, u16, Repeats)> {
    let vkey = [vec![0x82], bytes(&[0x41; 32]), bytes(&[0x42; 64])].concat();
    let bootstrap = [
        vec![0x84],
        bytes(&[0x41; 32]),
        bytes(&[0x42; 64]),
        bytes(&[0x43; 32]),
        bytes(&[0xa0]),
    ]
    .concat();
    let native = [vec![0x82, 0x00], bytes(&[0x44; 28])].concat();
    let plutus = bytes(&[0x01, 0x00]);
    vec![
        (0, vkey, 1, 1, Repeats::Collapse),
        (1, native, 1, 1, Repeats::Collapse),
        (2, bootstrap, 1, 1, Repeats::Collapse),
        (3, plutus.clone(), ALONZO, ALONZO, Repeats::Fail),
        (4, vec![0x05], ALONZO, ALONZO, Repeats::Collapse),
        (6, plutus.clone(), ALONZO, BABBAGE, Repeats::Fail),
        (7, plutus, ALONZO, CONWAY, Repeats::Fail),
    ]
}

/// `items` as a list in all four wire forms: `(tagged, form, bytes)`.
fn list_forms(items: &[&[u8]]) -> Vec<(bool, &'static str, Vec<u8>)> {
    let definite = [head(4, items.len()), items.concat()].concat();
    let indefinite = [vec![0x9f], items.concat(), vec![0xff]].concat();
    let tag = |v: &[u8]| [&[0xd9, 0x01, 0x02][..], v].concat();
    vec![
        (true, "tagged", tag(&definite)),
        (true, "tagged indefinite", tag(&indefinite)),
        (false, "bare", definite),
        (false, "bare indefinite", indefinite),
    ]
}

/// The verdict on a transaction whose witness set is exactly `{key: value}`.
fn decode_field(era: u16, key: u8, value: &[u8]) -> Result<(), String> {
    let mut c = Case::new(era);
    c.ws = Some([&[0xa1, key][..], value].concat());
    c.decode()
}

/// Every set-like witness field, empty, single and repeated, in every wire form and era.
///
/// `Alonzo/TxWits.hs` (cardano-ledger 8af7a3a915): below decoder version 9 the plain
/// `decodeList` (L676, L686, L357, L716, L771-779) takes an empty list and a repeat, and no tag;
/// at 9 to 11 `decodeNonEmptyList` (keys 0, 2: L632-636; 1: L711-714; 4: L351-355) refuses an
/// empty one and collapses a repeat, while `scriptDecoderV9` (keys 3, 6, 7: L757-769) refuses
/// both; from 12 every field refuses both.
#[test]
fn each_witness_field_takes_what_its_decoder_version_takes() {
    let mut checked = 0;
    let mut wrong = Vec::new();
    for (key, item, first_era, first_element, repeats) in witness_fields() {
        for era in first_era..=DIJKSTRA {
            let none: &[&[u8]] = &[];
            for (what, items, taken) in [
                ("empty", none, era < CONWAY),
                ("single", &[&item[..]][..], era >= first_element),
                (
                    "repeated",
                    &[&item[..], &item[..]][..],
                    era >= first_element
                        && (era < CONWAY || (era == CONWAY && repeats == Repeats::Collapse)),
                ),
            ] {
                for (tagged, form, value) in list_forms(items) {
                    let expected = taken && (era >= CONWAY || !tagged);
                    let got = decode_field(era, key, &value);
                    let other_reason = what == "empty"
                        && era >= CONWAY
                        && !matches!(&got, Err(e) if e.contains("Empty list found")
                            || e.contains("Empty list of scripts is not allowed"));
                    if got.is_ok() != expected || other_reason {
                        wrong.push(format!("era {era} key {key}, {what}, {form}: {got:?}"));
                    }
                    checked += 1;
                }
            }
        }
    }
    // Keys 0 to 2 in 7 eras, 3, 4, 6 and 7 in 4; 3 contents in 4 forms.
    assert_eq!(checked, (3 * 7 + 4 * 4) * 12);
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// An Alonzo or Babbage transaction whose witness set has an empty list of a later Plutus
/// language: decoded, the empty field kept in the transaction's witness bytes. A key no Alonzo-family
/// witness set has is still refused with the same empty list.
#[test]
fn an_empty_script_list_of_a_later_language_is_taken_before_conway() {
    for (era, key) in [(ALONZO, 6u8), (ALONZO, 7), (BABBAGE, 7)] {
        for list in [&[0x80][..], &[0x9f, 0xff]] {
            let ws = [&[0xa1, key][..], list].concat();
            let mut c = Case::new(era);
            c.ws = Some(ws.clone());
            let tx = c
                .decode_tx()
                .unwrap_or_else(|e| panic!("era {era}, {ws:02x?}: {e}"));
            assert_eq!(tx.raw_witness_cbor.as_deref(), Some(&ws[..]), "era {era}");
            assert!(tx.witness_set.plutus_v2_scripts.is_empty());
            assert!(tx.witness_set.plutus_v3_scripts.is_empty());
        }
        for unknown in [8u8, 9] {
            assert!(
                decode_field(era, unknown, &[0x80]).is_err(),
                "era {era}, key {unknown}"
            );
        }
    }
}

/// Shelley, Allegra and Mary witness sets have keys 0 to 2 only (`Shelley/TxWits.hs` L242-265),
/// so scripts, datums and redeemers are unknown keys there, empty or not. Alonzo takes the same
/// values under keys 3 to 5.
#[test]
fn a_plutus_witness_key_is_unknown_before_alonzo() {
    let script = [&[0x81u8, 0x41][..], &[0x2a]].concat();
    let datum = vec![0x81, 0x01];
    let redeemer = vec![0x81, 0x84, 0x00, 0x00, 0x01, 0x82, 0x00, 0x00];
    for era in 1..ALONZO {
        for (key, filled) in [
            (3u8, &script),
            (4, &datum),
            (5, &redeemer),
            (6, &script),
            (7, &script),
        ] {
            for value in [&[0x80][..], &[0x9f, 0xff], &filled[..]] {
                let err = decode_field(era, key, value).expect_err("refused");
                assert!(
                    err.contains(&format!("unknown key {key}")),
                    "era {era} key {key}: {err}"
                );
            }
        }
        decode_field(era, 1, &[0x80]).unwrap_or_else(|e| panic!("era {era} key 1: {e}"));
    }
    for (key, filled) in [(3, &script), (4, &datum), (5, &redeemer)] {
        for value in [&[0x80][..], &[0x9f, 0xff], &filled[..]] {
            decode_field(ALONZO, key, value).unwrap_or_else(|e| panic!("Alonzo key {key}: {e}"));
        }
    }
}

/// The same fields in an indefinite witness-set map, and a repeated key, which `SparseKeyed`
/// refuses in every era.
#[test]
fn the_later_plutus_keys_in_an_indefinite_map_and_repeated() {
    let decode = |era, ws: &[u8]| {
        let mut c = Case::new(era);
        c.ws = Some(ws.to_vec());
        c.decode()
    };
    for (era, key) in [(ALONZO, 6u8), (ALONZO, 7), (BABBAGE, 7)] {
        for list in [&[0x80][..], &[0x9f, 0xff]] {
            let entry = [&[key][..], list].concat();
            decode(era, &[&[0xbf][..], &entry, &[0xff]].concat())
                .unwrap_or_else(|e| panic!("era {era} key {key}, indefinite map: {e}"));
            for repeated in [
                [&[0xa2][..], &entry, &entry].concat(),
                [&[0xbf][..], &entry, &entry, &[0xff]].concat(),
            ] {
                let err = decode(era, &repeated).expect_err("a repeated key");
                assert!(
                    err.to_lowercase().contains("duplicate"),
                    "era {era} key {key}: {err}"
                );
            }
        }
    }
    for era in [ALLEGRA, MARY] {
        for key in 3u8..=7 {
            let err = decode(era, &[0xbf, key, 0x80, 0xff]).expect_err("refused");
            assert!(
                err.contains(&format!("unknown key {key}")),
                "era {era} key {key}: {err}"
            );
        }
    }
}

/// The same fields in a whole block, through `decode_block`. The body hash covers the witness
/// bytes as they were written, so the decoded transactions must give the header's hash back.
#[test]
fn a_block_with_a_plutus_field_of_another_era_is_taken_or_refused_as_a_whole() {
    for (era, key) in [(ALONZO, 6u8), (ALONZO, 7), (BABBAGE, 7)] {
        for ws in [
            &[0xa1, key, 0x80][..],
            &[0xa1, key, 0x9f, 0xff],
            &[0xbf, key, 0x80, 0xff],
        ] {
            let decoded = decode_block(&block(era, ws, &[0xa0], &[0x80]))
                .unwrap_or_else(|e| panic!("era {era}, {ws:02x?}: {e}"));
            assert_eq!(
                decoded.transactions[0].raw_witness_cbor.as_deref(),
                Some(ws)
            );
            assert_eq!(
                compute_block_body_hash(&decoded.transactions),
                decoded.header.body_hash,
                "era {era}, {ws:02x?}"
            );
        }
        let script = [0xa1, key, 0x81, 0x41, 0x2a];
        let err = decode_block(&block(era, &script, &[0xa0], &[0x80]))
            .expect_err("a script")
            .to_string();
        assert!(err.contains("no such Plutus language"), "era {era}: {err}");
    }
    for era in [ALLEGRA, MARY] {
        decode_block(&block(era, &[0xa0], &[0xa0], &[]))
            .unwrap_or_else(|e| panic!("era {era}, no witnesses: {e}"));
        for key in 3u8..=7 {
            let err = decode_block(&block(era, &[0xa1, key, 0x80], &[0xa0], &[]))
                .expect_err("refused")
                .to_string();
            assert!(
                err.contains(&format!("unknown key {key}")),
                "era {era} key {key}: {err}"
            );
        }
    }
}

/// The lists, sets and maps of a Conway transaction that Haskell reads with a plain decoder,
/// so that an empty one is taken by the decoder (a ledger rule may still refuse it). Each is
/// next to one that is refused, and a check that spread to it would halt a node on a real block.
///
/// cardano-ledger 8af7a3a915: `Conway/TxBody.hs` L181-190 (inputs, outputs: `From`),
/// `State/StakePool.hs` L728-746 (owners, relays), `Conway/Governance/Procedures.hs` L949
/// (treasury withdrawals), L951 (committee members), `Mary/Value.hs` L343 (outer policy map of
/// an output), `Alonzo/TxAuxData.hs` L265-300 and L316-318 (every auxiliary-data field).
#[test]
fn an_empty_list_haskell_takes_is_taken() {
    let reward = bytes(&[&[0xe1][..], &[0x77; 28]].concat());
    let pool = [
        vec![0x81, 0x8a, 0x03],
        bytes(&[0x51; 28]),
        bytes(&[0x52; 32]),
        vec![0x00, 0x00, 0xd8, 0x1e, 0x82, 0x01, 0x02],
        reward,
        vec![0x80, 0x80, 0xf6],
    ]
    .concat();
    let mut registration = Case::new(CONWAY);
    registration.certs = Some(pool);
    let mut output = Case::new(CONWAY);
    let mut addr = vec![0x61];
    addr.extend([0x11u8; 28]);
    output.output = Some([vec![0x82], bytes(&addr), vec![0x82, 0x01, 0xa0]].concat());
    let committee = vec![0x85, 0x04, 0xf6, 0x80, 0xa0, 0xd8, 0x1e, 0x82, 0x01, 0x02];
    for (what, case) in [
        ("pool owners and relays", registration),
        ("multi-asset map of an output", output),
        (
            "treasury withdrawals",
            with_proposal(CONWAY, vec![0x83, 0x02, 0xa0, 0xf6]),
        ),
        ("committee members", with_proposal(CONWAY, committee)),
    ] {
        case.decode().unwrap_or_else(|e| panic!("{what}: {e}"));
    }

    // The auxiliary data follows the witness set: replace the trailing `null`.
    for aux in [
        &[0xa0][..],
        &[0x82, 0xa0, 0x80],
        &[0xd9, 0x01, 0x03, 0xa0],
        &[
            0xd9, 0x01, 0x03, 0xa5, 0x00, 0xa0, 0x01, 0x80, 0x02, 0x80, 0x03, 0x80, 0x04, 0x80,
        ],
    ] {
        let mut tx = Case::new(CONWAY).cbor();
        assert_eq!(tx.pop(), Some(0xf6));
        tx.extend_from_slice(aux);
        decode_transaction(CONWAY, &tx)
            .unwrap_or_else(|e| panic!("auxiliary data {}: {e}", hex::encode(aux)));
    }

    // No inputs and no outputs: `[{0: [], 1: [], 2: 0}, {}, true, null]`.
    let bare = [
        0x84, 0xa3, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0xa0, 0xf5, 0xf6,
    ];
    decode_transaction(CONWAY, &bare).unwrap_or_else(|e| panic!("inputs and outputs: {e}"));
}

/// Dijkstra's sub-transactions (body key 23): `decodeSubTransactions` (`Dijkstra/TxBody.hs`
/// L471-475) reads them with a non-empty decoder.
#[test]
fn an_empty_sub_transactions_field_is_refused() {
    for (form, empty) in [("bare", &[0x80][..]), ("bare indefinite", &[0x9f, 0xff])] {
        let mut c = Case::new(DIJKSTRA);
        c.extra.push((23, empty.to_vec()));
        let err = c.decode().expect_err(form);
        assert!(
            err.contains("'SubTransactions' must be non-empty"),
            "{form}: {err}"
        );
    }
}

/// Redeemers (key 5) in the list and the map form. `Alonzo/TxWits.hs` L566-597: an empty one of
/// either form fails from decoder version 9; the list form fails outright from 12, the map form
/// below 9; neither form takes a set tag.
#[test]
fn empty_redeemers_are_refused_in_both_forms_from_decoder_version_9() {
    let list_item: &[u8] = &[0x84, 0x00, 0x00, 0x05, 0x82, 0x01, 0x01];
    let map_item: &[u8] = &[0x82, 0x00, 0x00, 0x82, 0x05, 0x82, 0x01, 0x01];
    let in_map = |n: u8, items: &[u8]| {
        [
            ("map", [&[0xa0 | n][..], items].concat()),
            ("map indefinite", [&[0xbf][..], items, &[0xff]].concat()),
        ]
    };
    for (n, list, map) in [(0u8, &[][..], &[][..]), (1, list_item, map_item)] {
        let items: Vec<&[u8]> = if n == 0 { vec![] } else { vec![list] };
        for (tagged, form, value) in list_forms(&items) {
            for (era, taken) in [
                (ALONZO, true),
                (5, true),
                (CONWAY, n == 1),
                (DIJKSTRA, false),
            ] {
                let got = decode_field(era, 5, &value);
                assert_eq!(
                    got.is_ok(),
                    taken && !tagged,
                    "era {era}, {n} redeemers, list {form}: {got:?}"
                );
            }
        }
        for (form, value) in in_map(n, map) {
            for era in [ALONZO, 5, CONWAY, DIJKSTRA] {
                let got = decode_field(era, 5, &value);
                assert_eq!(
                    got.is_ok(),
                    n == 1 && era >= CONWAY,
                    "era {era}, {n} redeemers, {form}: {got:?}"
                );
            }
        }
    }
}

#[test]
fn a_map_form_output_without_a_value_is_refused() {
    let output_without_value = {
        let mut o = vec![0xa1, 0x00];
        let mut addr = vec![0x61];
        addr.extend([0x11u8; 28]);
        o.extend(bytes(&addr));
        o
    };
    let output_with_value = {
        let mut o = output_without_value.clone();
        o[0] = 0xa2;
        o.extend([0x01, 0x1a, 0x00, 0x2d, 0xc6, 0xc0]);
        o
    };
    for era in [5u16, CONWAY, DIJKSTRA] {
        let mut ok = Case::new(era);
        ok.output = Some(output_with_value.clone());
        ok.decode()
            .unwrap_or_else(|e| panic!("era {era}: output with a value: {e}"));
        let mut bad = Case::new(era);
        bad.output = Some(output_without_value.clone());
        let err = bad.decode().expect_err(&format!("era {era}: no value"));
        assert!(err.contains("missing value"), "era {era}: {err}");
    }
}

// ── block body index ranges ─────────────────────────────────────────────────────────────────

/// A block of `era` with one transaction. `ws`, `aux` and `invalid` are the raw CBOR of its
/// witness set, the auxiliary-data map and the invalid-transaction list (`invalid` is empty
/// before Alonzo, whose blocks have none). The header holds the hash of the body.
fn block(era: u16, ws: &[u8], aux: &[u8], invalid: &[u8]) -> Vec<u8> {
    let mut addr = vec![0x61];
    addr.extend([0x11u8; 28]);
    // transaction bodies [{0: [[txid, 0]], 1: [[addr, coin]], 2: fee}]
    let mut bodies = vec![0x81, 0xa3, 0x00, 0x81, 0x82];
    bodies.extend(bytes(&[0x01; 32]));
    bodies.push(0x00);
    bodies.extend([0x01, 0x81, 0x82]);
    bodies.extend(bytes(&addr));
    bodies.extend(uint(3_000_000));
    bodies.push(0x02);
    bodies.extend(uint(200_000));
    let witness_sets = [&[0x81][..], ws].concat();
    let mut segments = vec![&bodies[..], &witness_sets, aux];
    if era >= ALONZO {
        segments.push(invalid);
    }
    let hashes: Vec<u8> = segments
        .iter()
        .flat_map(|s| *blake2b_256(s).as_bytes())
        .collect();

    let vrf_cert = [vec![0x82], bytes(&[0x23; 64]), bytes(&[0x24; 80])].concat();
    let tpraos = era < BABBAGE;
    let mut hb = vec![if tpraos { 0x8f } else { 0x8a }];
    hb.extend(uint(1)); // block number
    hb.extend(uint(10)); // slot
    hb.push(0xf6); // prev hash: genesis
    hb.extend(bytes(&[0x21; 32])); // issuer vkey
    hb.extend(bytes(&[0x22; 32])); // vrf vkey
    hb.extend(&vrf_cert);
    if tpraos {
        hb.extend(&vrf_cert); // one for the nonce, one for the leader
    }
    hb.extend(uint(100)); // body size
    hb.extend(bytes(blake2b_256(&hashes).as_bytes()));
    if !tpraos {
        hb.push(0x84); // the operational certificate is a record from Babbage on
    }
    hb.extend(bytes(&[0x26; 32]));
    hb.extend(uint(0));
    hb.extend(uint(0));
    hb.extend(bytes(&[0x27; 64]));
    if !tpraos {
        hb.push(0x82); // and so is the protocol version
    }
    hb.extend([0x09, 0x00]);

    // the hard-fork envelope: Byron has tags 0 and 1
    let mut block = vec![0x82, era as u8 + 1, 0x80 | (segments.len() as u8 + 1), 0x82];
    block.extend(hb);
    block.extend(bytes(&[0x28; 448])); // KES signature
    block.extend(segments.concat());
    block
}

#[test]
fn a_block_with_an_auxiliary_data_or_is_valid_index_past_its_transactions_is_refused() {
    let aux_at = |ix: u8| vec![0xa1, ix, 0xa1, 0x00, 0x01];
    let invalid_at = |ix: u8| vec![0x81, ix];
    decode_block(&block(CONWAY, &[0xa0], &[0xa0], &[0x80])).expect("a block with no extras");
    decode_block(&block(CONWAY, &[0xa0], &aux_at(0), &invalid_at(0)))
        .expect("indices inside the block");
    let err = decode_block(&block(CONWAY, &[0xa0], &aux_at(1), &[0x80]))
        .expect_err("auxiliary data past the last transaction")
        .to_string();
    assert!(
        err.contains("Auxiliarydata index is not in the range"),
        "{err}"
    );
    // 2^32 must not wrap to transaction 0 (a truncating cast attached it to the first one).
    let wrapped = vec![0xa1, 0x1b, 0, 0, 0, 1, 0, 0, 0, 0, 0xa1, 0x00, 0x01];
    let err = decode_block(&block(CONWAY, &[0xa0], &wrapped, &[0x80]))
        .expect_err("an auxiliary-data key of 2^32")
        .to_string();
    assert!(
        err.contains("Auxiliarydata index is not in the range"),
        "{err}"
    );
    let err = decode_block(&block(CONWAY, &[0xa0], &[0xa0], &invalid_at(1)))
        .expect_err("an IsValid index past the last transaction")
        .to_string();
    assert!(err.contains("IsValid index is not in the range"), "{err}");
}
