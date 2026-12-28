//! A PlutusV4 reference script exists only from the Dijkstra era on.
//!
//! cardano-ledger 95b369053fd32422695a81fb7d5289d6dd35eee2:
//!
//! - Conway's `TxOut` is `BabbageTxOut ConwayEra`
//!   (`eras/conway/impl/src/Cardano/Ledger/Conway/TxOut.hs:37`). Its decoder reads key 3 with
//!   `decodeCIC "Script"` (`eras/babbage/impl/src/Cardano/Ledger/Babbage/TxOut.hs:648-650`,
//!   `:778-784`), which runs the era's `AlonzoScript` decoder over the tag-24 bytes.
//! - That decoder maps tag 4 to `decodePlutusScript SPlutusV4`
//!   (`eras/alonzo/impl/src/Cardano/Ledger/Alonzo/Scripts.hs:742`, and `:756` for decoder
//!   PV >= 12), and `decodePlutusScript` ends in the era's `mkPlutusScript` (`:695-702`).
//! - Conway's `mkPlutusScript` takes V1-V3 and sends every other language to
//!   `eraUnsupportedLanguage` (`eras/conway/impl/src/Cardano/Ledger/Conway/Scripts.hs:100-105`),
//!   a `fail "PlutusV4 isn't supported in the Conway era"` (`Alonzo/Scripts.hs:775-778`).
//!   Neither branch looks at the protocol version, so the failure holds at every Conway PV.
//! - Babbage's `mkPlutusScript` takes V1 and V2 only
//!   (`eras/babbage/impl/src/Cardano/Ledger/Babbage/Scripts.hs:63-69`, `eraMaxLanguage =
//!   PlutusV2`), so a Babbage output with a V3 (or V4) reference script fails the same way.
//! - Dijkstra's `mkPlutusScript` admits V4
//!   (`eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra/Scripts.hs:492`).
//!
//! So a Conway transaction or block carrying a V4 reference script is a DECODE failure in
//! cardano-node: it never reaches a ledger rule. The collateral return (body key 16) is the same
//! `TxOut` type. These tests drive `decode_block` (the function BlockFetch runs on every fetched
//! block before it can reach the apply loop) and `decode_transaction` (the tx-submission decode).

#[path = "support/dijkstra.rs"]
mod dijkstra;

use dugite_primitives::transaction::ScriptRef;
use dugite_serialization::{decode_block, decode_transaction, decode_transaction_output};

const BABBAGE: u16 = 5;
const CONWAY: u16 = 6;
const DIJKSTRA: u16 = 7;

const V4_REFUSAL: &str = "PlutusV4 isn't supported in the Conway era";
const BABBAGE_V3_REFUSAL: &str = "PlutusV3 isn't supported in the Babbage era";

/// An output `{0: addr, 1: 0, 3: #6.24(bytes [lang, bytes(script)])}`.
fn ref_script_output(lang: u8) -> Vec<u8> {
    let inner = [0x82, lang, 0x44, 0xde, 0xad, 0xbe, 0xef];
    let mut o = vec![0xa3, 0x00, 0x58, 0x1d, 0x61];
    o.extend_from_slice(&[0xbb; 28]);
    o.extend_from_slice(&[0x01, 0x00, 0x03, 0xd8, 0x18, 0x58, inner.len() as u8]);
    o.extend_from_slice(&inner);
    o
}

/// Where the reference script sits.
#[derive(Clone, Copy, Debug)]
enum Site {
    Output,
    CollateralReturn,
}

const SITES: [Site; 2] = [Site::Output, Site::CollateralReturn];

/// A transaction body carrying a `lang` reference script at `site`.
fn body(lang: u8, site: Site) -> Vec<u8> {
    match site {
        // `{0: [], 1: [output], 2: 0, 3: 0}`
        Site::Output => {
            let mut b = vec![0xa4, 0x00, 0x80, 0x01, 0x81];
            b.extend(ref_script_output(lang));
            b.extend_from_slice(&[0x02, 0x00, 0x03, 0x00]);
            b
        }
        // `{0: [], 1: [], 2: 0, 16: output}`
        Site::CollateralReturn => {
            let mut b = vec![0xa4, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x10];
            b.extend(ref_script_output(lang));
            b
        }
    }
}

/// A standalone transaction for `era_id` (Dijkstra drops the `isValid` flag).
fn tx_bytes(era_id: u16, lang: u8, site: Site) -> Vec<u8> {
    let has_is_valid = era_id != DIJKSTRA;
    let mut v = vec![if has_is_valid { 0x84 } else { 0x83 }];
    v.extend(body(lang, site));
    v.push(0xa0);
    if has_is_valid {
        v.push(0xf5);
    }
    v.push(0xf6);
    v
}

/// A one-transaction block of `era_tag`: 6 Babbage or 7 Conway, under the header of the Conway
/// test vector, or 8 Dijkstra.
fn block_bytes(era_tag: u8, lang: u8, site: Site) -> Vec<u8> {
    if era_tag == 8 {
        return dijkstra::block(&[dijkstra::tx(&body(lang, site), &[0xa0], None)]);
    }
    let path = format!(
        "{}/tests/test_vectors/conway.hex",
        env!("CARGO_MANIFEST_DIR")
    );
    let full = hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap();
    let mut d = minicbor::Decoder::new(&full);
    d.array().unwrap();
    d.u64().unwrap();
    d.array().unwrap();
    let hs = d.position();
    d.skip().unwrap();
    let mut blk = vec![0x82, era_tag, 0x85];
    blk.extend_from_slice(&full[hs..d.position()]);
    blk.push(0x81);
    blk.extend(body(lang, site));
    blk.push(0x81);
    blk.push(0xa0); // witness set
    blk.push(0xa0); // auxiliary data
    blk.push(0x80); // invalid transactions
    blk
}

fn describe<T>(r: Result<T, dugite_serialization::SerializationError>) -> String {
    match r {
        Ok(_) => "accepted".to_string(),
        Err(e) => e.to_string(),
    }
}

fn the_ref_script(tx: &dugite_primitives::transaction::Transaction, site: Site) -> ScriptRef {
    let out = match site {
        Site::Output => tx.body.outputs[0].clone(),
        Site::CollateralReturn => tx
            .body
            .collateral_return
            .clone()
            .expect("collateral return"),
    };
    out.script_ref.expect("reference script")
}

/// A Conway block whose transaction carries a V4 reference script does not decode, so it
/// never reaches block apply; the same block with a V3 script decodes.
#[test]
fn a_conway_block_with_a_plutus_v4_reference_script_does_not_decode() {
    for site in SITES {
        let msg = describe(decode_block(&block_bytes(7, 4, site)));
        assert!(
            msg.contains(V4_REFUSAL),
            "Conway block {site:?}: expected Haskell's `eraUnsupportedLanguage` decode failure, got: {msg}"
        );
        // Control: only the language differs.
        let blk = decode_block(&block_bytes(7, 3, site))
            .unwrap_or_else(|e| panic!("Conway block {site:?} with a V3 script: {e}"));
        assert!(matches!(
            the_ref_script(&blk.transactions[0], site),
            ScriptRef::PlutusV3(_)
        ));
    }
}

/// The same transaction in a Dijkstra block decodes and keeps the script as V4.
#[test]
fn a_dijkstra_block_with_a_plutus_v4_reference_script_decodes() {
    for site in SITES {
        let blk = decode_block(&block_bytes(8, 4, site))
            .unwrap_or_else(|e| panic!("Dijkstra block {site:?}: {e}"));
        assert!(matches!(
            the_ref_script(&blk.transactions[0], site),
            ScriptRef::PlutusV4(_)
        ));
    }
}

/// The submitted-transaction decode follows the era the same way.
#[test]
fn a_conway_transaction_with_a_plutus_v4_reference_script_does_not_decode() {
    for site in SITES {
        let msg = describe(decode_transaction(CONWAY, &tx_bytes(CONWAY, 4, site)));
        assert!(msg.contains(V4_REFUSAL), "Conway tx {site:?}: {msg}");
        // Babbage has no V3 or V4 either.
        assert!(
            decode_transaction(BABBAGE, &tx_bytes(BABBAGE, 4, site)).is_err(),
            "Babbage tx {site:?}"
        );
        let tx = decode_transaction(DIJKSTRA, &tx_bytes(DIJKSTRA, 4, site))
            .unwrap_or_else(|e| panic!("Dijkstra tx {site:?}: {e}"));
        assert!(matches!(the_ref_script(&tx, site), ScriptRef::PlutusV4(_)));
        // Control: V1-V3 decode in Conway.
        for lang in 1..=3 {
            let r = decode_transaction(CONWAY, &tx_bytes(CONWAY, lang, site));
            assert!(r.is_ok(), "Conway tx {site:?} V{lang}: {}", describe(r));
        }
    }
}

/// The standalone output decoder (N2C UTxO replies) follows the era too.
#[test]
fn standalone_output_decoder_follows_the_era() {
    let out = ref_script_output(4);
    assert!(decode_transaction_output(BABBAGE, &out).is_err());
    let msg = describe(decode_transaction_output(CONWAY, &out));
    assert!(msg.contains(V4_REFUSAL), "{msg}");
    assert!(matches!(
        decode_transaction_output(DIJKSTRA, &out)
            .expect("Dijkstra output")
            .script_ref,
        Some(ScriptRef::PlutusV4(_))
    ));
}

/// A Conway witness set has no PlutusV4 field: Haskell's key 8 decodes a V4 script and
/// Conway's `mkPlutusScript` refuses it (`Alonzo/TxWits.hs:664`). dugite refuses the key.
#[test]
fn a_conway_witness_set_with_a_plutus_v4_key_does_not_decode() {
    // body `{0: [], 1: [], 2: 0}`, witness set `{8: [bytes]}`
    let mut tx = vec![0x84, 0xa3, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00];
    tx.extend_from_slice(&[0xa1, 0x08, 0x81, 0x44, 0xde, 0xad, 0xbe, 0xef]);
    tx.extend_from_slice(&[0xf5, 0xf6]);
    assert!(decode_transaction(CONWAY, &tx).is_err());
}

/// A Babbage block whose transaction carries a V3 reference script does not decode; the same
/// block with a V2 script does.
#[test]
fn a_babbage_block_with_a_plutus_v3_reference_script_does_not_decode() {
    for site in SITES {
        let msg = describe(decode_block(&block_bytes(6, 3, site)));
        assert!(
            msg.contains(BABBAGE_V3_REFUSAL),
            "Babbage block {site:?}: expected Haskell's `eraUnsupportedLanguage` decode failure, got: {msg}"
        );
        let blk = decode_block(&block_bytes(6, 2, site))
            .unwrap_or_else(|e| panic!("Babbage block {site:?} with a V2 script: {e}"));
        assert!(matches!(
            the_ref_script(&blk.transactions[0], site),
            ScriptRef::PlutusV2(_)
        ));
    }
}

/// The Babbage transaction and standalone output decoders refuse V3 too; V1 and V2 decode.
#[test]
fn a_babbage_transaction_or_output_with_a_plutus_v3_reference_script_does_not_decode() {
    for site in SITES {
        let msg = describe(decode_transaction(BABBAGE, &tx_bytes(BABBAGE, 3, site)));
        assert!(
            msg.contains(BABBAGE_V3_REFUSAL),
            "Babbage tx {site:?}: {msg}"
        );
        for lang in 1..=2 {
            let r = decode_transaction(BABBAGE, &tx_bytes(BABBAGE, lang, site));
            assert!(r.is_ok(), "Babbage tx {site:?} V{lang}: {}", describe(r));
        }
    }
    let msg = describe(decode_transaction_output(BABBAGE, &ref_script_output(3)));
    assert!(msg.contains(BABBAGE_V3_REFUSAL), "{msg}");
    // The Conway decoder still reads V3.
    assert!(matches!(
        decode_transaction_output(CONWAY, &ref_script_output(3))
            .expect("Conway output")
            .script_ref,
        Some(ScriptRef::PlutusV3(_))
    ));
}
