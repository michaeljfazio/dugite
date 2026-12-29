//! Every PlutusV4 script that ran on the preview network from its start of protocol version 12
//! (slot 131760020) to slot 132032498: eight transactions in blocks that cardano-node 12.0.1 took,
//! with the outputs they spend and read and the cost model of epoch 1527.
//!
//! `used` is what cardano-cli 12.0.1 computes for each script
//! (`dijkstra transaction calculate-plutus-script-cost offline`), not what the transaction
//! declares, which is more for three of them. The purposes among them are minting and guarding, and
//! one guard sees a sub-transaction.

use dugite_primitives::era::Era;
use dugite_uplc::phase_two::{eval_phase_two_raw_for_era, SlotConfig};
use serde_json::Value;

type Used = (String, u64, i64, i64);

fn bytes(value: &Value) -> Vec<u8> {
    hex::decode(value.as_str().expect("hex")).expect("hex")
}

#[test]
fn the_plutus_v4_scripts_of_preview_use_what_cardano_node_computes() {
    let file = include_str!("fixtures/preview_plutus_v4.json");
    let file: Value = serde_json::from_str(file).expect("fixture");
    let utxos = file["utxo_pairs"].as_array().unwrap().iter();
    let utxos: Vec<_> = utxos
        .map(|u| (bytes(&u["input"]), bytes(&u["output"])))
        .collect();
    let models = bytes(&file["cost_models_cbor"]);
    let slots = SlotConfig {
        network_start_unix_seconds: 1_666_656_000,
        slot_zero_offset: 0,
        slot_length_ms: 1_000,
        safe_zone_horizon_slot: None,
    };
    let mut scripts = 0;
    for tx in file["transactions"].as_array().unwrap() {
        let hash = &tx["hash"];
        let results = eval_phase_two_raw_for_era(
            Some(Era::Dijkstra),
            &bytes(&tx["tx_cbor"]),
            &utxos,
            Some(&models),
            (10_000_000_000, 16_500_000),
            slots,
            12,
            false,
            &mut (),
        )
        .unwrap_or_else(|e| panic!("{hash}: {e}"));
        let mut used: Vec<Used> = results
            .iter()
            .map(|r| {
                assert_eq!(r.sub_index, None, "{hash}");
                let (tag, index) = (format!("{:?}", r.tag), r.index.into());
                (tag, index, r.consumed.mem, r.consumed.cpu)
            })
            .collect();
        let mut expected: Vec<Used> = serde_json::from_value(tx["used"].clone()).unwrap();
        used.sort();
        expected.sort();
        assert_eq!(used, expected, "{hash}");
        scripts += used.len();
    }
    assert_eq!(scripts, 9);
}
