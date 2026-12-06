//! Map-form `redeemers` below decoder version 9.
//!
//! cardano-ledger `95b369053fd32422695a81fb7d5289d6dd35eee2`,
//! `eras/alonzo/impl/src/Cardano/Ledger/Alonzo/TxWits.hs` L566-597, `DecCBOR (Annotator
//! (RedeemersRaw era))`:
//!
//! ```haskell
//! ifDecoderVersionAtLeast (natVersion @9)
//!   ( peekTokenType >>= \case
//!       TypeMapLenIndef -> decodeMapRedeemers
//!       TypeMapLen -> decodeMapRedeemers
//!       _ -> ifDecoderVersionAtLeast (natVersion @12) (fail ...) decodeListRedeemers )
//!   ( mapTraverseableDecoderA (decodeList decodeAnnElement) (RedeemersRaw . Map.fromList) )
//! ```
//!
//! Below version 9 (Alonzo 5, Babbage 7) there is no map branch: a map head is refused by
//! `decodeList`. Both wire forms are accepted from Conway (9) to PV11, the map form only from
//! Dijkstra. Every assertion goes through a whole transaction or block, never the redeemers
//! reader alone.

use dugite_serialization::{decode_block, decode_block_minimal, decode_transaction};

fn load_vector(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/test_vectors/{}.hex",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap()
}

/// `[0, 0, 0, [50, 100]]`: spend 0, plutus data `0`, ex units.
const REDEEMER_ARRAY: &[u8] = &[0x84, 0x00, 0x00, 0x00, 0x82, 0x18, 0x32, 0x18, 0x64];
/// the list form `[[0, 0, 0, [50, 100]]]`
fn list_form() -> Vec<u8> {
    let mut v = vec![0x81];
    v.extend_from_slice(REDEEMER_ARRAY);
    v
}
/// the map form `{[0, 0]: [0, [50, 100]]}`
fn map_form() -> Vec<u8> {
    vec![
        0xa1, 0x82, 0x00, 0x00, 0x82, 0x00, 0x82, 0x18, 0x32, 0x18, 0x64,
    ]
}
/// the indefinite map form `{_ [0, 0]: [0, [50, 100]]}`
fn indef_map_form() -> Vec<u8> {
    let mut m = vec![
        0xbf, 0x82, 0x00, 0x00, 0x82, 0x00, 0x82, 0x18, 0x32, 0x18, 0x64, 0xff,
    ];
    m.shrink_to_fit();
    m
}

/// `{0: [], 1: [], 2: 0}`
const BODY: &[u8] = &[0xa3, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00];

fn witnesses(redeemers: &[u8]) -> Vec<u8> {
    let mut w = vec![0xa1, 0x05];
    w.extend_from_slice(redeemers);
    w
}

fn standalone(era_id: u16, redeemers: &[u8]) -> Vec<u8> {
    let mut t = vec![0x84];
    t.extend_from_slice(BODY);
    t.extend(witnesses(redeemers));
    let _ = era_id;
    t.extend([0xf5, 0xf6]);
    t
}

fn block(vector: &str, redeemers: &[u8]) -> Vec<u8> {
    let full = load_vector(vector);
    let mut d = minicbor::Decoder::new(&full);
    d.array().unwrap();
    let era = d.u64().unwrap();
    let n = d.array().unwrap().unwrap();
    let hs = d.position();
    d.skip().unwrap();
    let mut blk = vec![0x82, era as u8, 0x80 + n as u8];
    blk.extend_from_slice(&full[hs..d.position()]);
    blk.push(0x81);
    blk.extend_from_slice(BODY);
    blk.push(0x81);
    blk.extend(witnesses(redeemers));
    blk.extend([0xa0]);
    if n == 5 {
        blk.push(0x80);
    }
    blk
}

/// (HFC era id, block vector, map form accepted?)
const ERAS: &[(u16, &str, bool)] = &[
    (4, "alonzo", false),
    (5, "babbage", false),
    (6, "conway", true),
];

#[test]
fn the_list_form_decodes_in_alonzo_babbage_and_conway() {
    for &(era_id, vector, _) in ERAS {
        let tx = decode_transaction(era_id, &standalone(era_id, &list_form()))
            .unwrap_or_else(|e| panic!("era {era_id} tx: {e}"));
        assert_eq!(tx.witness_set.redeemers.len(), 1, "era {era_id}");
        for (path, r) in [
            ("decode_block", decode_block(&block(vector, &list_form()))),
            (
                "decode_block_minimal",
                decode_block_minimal(&block(vector, &list_form())),
            ),
        ] {
            r.unwrap_or_else(|e| panic!("era {era_id} {path}: {e}"));
        }
    }
}

#[test]
fn the_map_form_is_refused_below_conway_and_accepted_in_conway() {
    for map in [map_form(), indef_map_form()] {
        for &(era_id, vector, accepted) in ERAS {
            let tx = decode_transaction(era_id, &standalone(era_id, &map));
            let full = decode_block(&block(vector, &map));
            let minimal = decode_block_minimal(&block(vector, &map));
            if accepted {
                let tx = tx.unwrap_or_else(|e| panic!("era {era_id} tx: {e}"));
                assert_eq!(tx.witness_set.redeemers.len(), 1);
                full.unwrap_or_else(|e| panic!("era {era_id} block: {e}"));
                minimal.unwrap_or_else(|e| panic!("era {era_id} minimal: {e}"));
            } else {
                assert!(tx.is_err(), "era {era_id}: tx must refuse a map");
                assert!(
                    full.is_err(),
                    "era {era_id}: decode_block must refuse a map"
                );
                assert!(
                    minimal.is_err(),
                    "era {era_id}: decode_block_minimal must refuse a map"
                );
            }
        }
    }
}

/// The ledger's consumer of an Alonzo/Babbage witness set's raw bytes
/// (`witness_native_script_original_bytes`, phase-1 native-script hashing) reads the
/// redeemers field with the era's decoder version: a map there is a decode failure, so the
/// original-bytes lookup yields nothing instead of treating the witness set as well formed.
#[test]
fn the_witness_set_consumer_refuses_a_map_below_conway() {
    use dugite_primitives::era::Era;
    use dugite_serialization::witness_native_script_original_bytes;
    // {1: [[1, []]], 5: <redeemers>}
    let ws = |redeemers: &[u8]| {
        let mut w = vec![0xa2, 0x01, 0x81, 0x82, 0x01, 0x80, 0x05];
        w.extend_from_slice(redeemers);
        w
    };
    for era in [Era::Alonzo, Era::Babbage] {
        assert_eq!(
            witness_native_script_original_bytes(&ws(&list_form()), era),
            Some(vec![vec![0x82, 0x01, 0x80]]),
            "{era:?}: list form"
        );
        assert_eq!(
            witness_native_script_original_bytes(&ws(&map_form()), era),
            None,
            "{era:?}: map form must be a decode failure"
        );
    }
    assert_eq!(
        witness_native_script_original_bytes(&ws(&map_form()), Era::Conway),
        Some(vec![vec![0x82, 0x01, 0x80]])
    );
}
