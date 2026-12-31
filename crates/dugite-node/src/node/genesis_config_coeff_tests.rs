//! The LocalStateQuery `GetGenesisConfig` reply (what `cardano-cli` decodes) carries the
//! genesis's own exact `activeSlotsCoeff`: `sgActiveSlotsCoeff :: PositiveUnitInterval`
//! (cardano-ledger 95b369053fd3 `Shelley/Genesis.hs` L311), encoded as the plain
//! `[numerator, denominator]` of `CompactGenesis` field 3. Not a constant, and not an f64 round
//! trip.
//!
//! The reply is driven through the production path end to end: the genesis text is parsed by the
//! node's genesis reader, the snapshot is built by the function `update_query_state` uses, the
//! query is answered from its MsgQuery CBOR by the N2C query handler, and the answer is read back
//! out of the encoded MsgResult bytes.

use super::n2c_query::encoding::strip_wrappers_for_test;
use super::n2c_query::{encode_query_result, NodeStateSnapshot, QueryHandler};
use super::query::genesis_config_snapshot;
use crate::genesis::ShelleyGenesis;

const PREVIEW_SHELLEY: &str = include_str!("../../../../config/preview/shelley-genesis.json");

fn genesis_with(coeff: &str) -> ShelleyGenesis {
    const SPELLING: &str = "\"activeSlotsCoeff\": 0.05,";
    assert!(PREVIEW_SHELLEY.contains(SPELLING), "fixture layout changed");
    let text = PREVIEW_SHELLEY.replace(SPELLING, &format!("\"activeSlotsCoeff\": {coeff},"));
    serde_json::from_str(&text).unwrap()
}

/// `MsgQuery [3, BlockQuery [0, QueryIfCurrent [0, [era, [11]]]]]`: Shelley query tag 11,
/// `GetGenesisConfig`.
fn genesis_config_query(era: u32) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = minicbor::Encoder::new(&mut buf);
    enc.array(2).unwrap().u32(3).unwrap();
    enc.array(2).unwrap().u32(0).unwrap();
    enc.array(2).unwrap().u32(0).unwrap();
    enc.array(2).unwrap().u32(era).unwrap();
    enc.array(1).unwrap().u32(11).unwrap();
    buf
}

/// The `activeSlotsCoeff` of the encoded `GetGenesisConfig` reply for this genesis.
fn lsq_active_slots_coeff(genesis: &ShelleyGenesis) -> (u64, u64) {
    let state = NodeStateSnapshot {
        genesis_config: Some(genesis_config_snapshot(genesis)),
        ..NodeStateSnapshot::default()
    };
    let era = state.era;
    let mut handler = QueryHandler::new(11);
    handler.update_state(state);
    let result = handler.handle_query_cbor(&genesis_config_query(era));
    let encoded = encode_query_result(&result);
    let inner = strip_wrappers_for_test(&encoded);
    let mut dec = minicbor::Decoder::new(&inner);
    assert_eq!(
        dec.array().unwrap(),
        Some(16),
        "CompactGenesis is array(16) from version 24 on"
    );
    dec.skip().unwrap(); // [0] systemStart
    dec.skip().unwrap(); // [1] networkMagic
    dec.skip().unwrap(); // [2] networkId
    assert_eq!(dec.array().unwrap(), Some(2), "[3] activeSlotsCoeff");
    (dec.u64().unwrap(), dec.u64().unwrap())
}

#[test]
fn the_lsq_genesis_config_reports_the_genesis_coefficient_exactly() {
    for (text, want) in [
        ("0.05", (1u64, 20u64)),
        ("0.0500001", (500_001, 10_000_000)),
        ("0.0000001", (1, 10_000_000)),
        (
            "0.30000000000000001",
            (30_000_000_000_000_001, 100_000_000_000_000_000),
        ),
        ("0.0000000000000000001", (1, 10_000_000_000_000_000_000)),
        (r#"{"numerator": 1, "denominator": 3}"#, (1, 3)),
        ("1", (1, 1)),
    ] {
        assert_eq!(
            lsq_active_slots_coeff(&genesis_with(text)),
            want,
            "activeSlotsCoeff = {text}"
        );
    }
}
