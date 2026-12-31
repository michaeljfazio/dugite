//! PlutusV4 scripts against cardano-node 12.0.1, on a test network that follows it.
//!
//! `fixtures/test_network_plutus_v4.json` has transactions that were sent to that node. In each, a
//! script that hashes its whole context spends, mints, certifies, guards, proposes, withdraws or
//! votes, at the top level (`-top`) or in a sub-transaction (`-sub`).
//!
//! With units that suffice for nothing (`starved`) the node names every script with the context it
//! gave it. It took the transaction with the units dugite computes (`accepted`), and no script did
//! with one unit less of either kind. `failing` have a script that fails.

use dugite_primitives::era::Era;
use dugite_uplc::phase_two::{
    eval_phase_two_raw_for_era, evaluate_each_redeemer, script_contexts, SlotConfig,
};
use serde_json::Value;

const MAX_UNITS: (u64, u64) = (10_000_000_000, 140_000_000);

fn bytes(value: &Value) -> Vec<u8> {
    hex::decode(value.as_str().unwrap()).unwrap()
}

struct Network {
    file: Value,
    utxo: Vec<(Vec<u8>, Vec<u8>)>,
    models: Vec<u8>,
    slots: SlotConfig,
}

fn network() -> Network {
    let file = include_str!("fixtures/test_network_plutus_v4.json");
    let file: Value = serde_json::from_str(file).unwrap();
    let utxo = file["utxo"].as_array().unwrap().iter();
    let utxo = utxo.map(|u| (bytes(&u[0]), bytes(&u[1]))).collect();
    let models = bytes(&file["cost_models_cbor"]);
    let slots = SlotConfig {
        network_start_unix_seconds: file["start"].as_u64().unwrap(),
        slot_zero_offset: 0,
        slot_length_ms: 1_000,
        safe_zone_horizon_slot: None,
    };
    Network {
        file,
        utxo,
        models,
        slots,
    }
}

impl Network {
    fn contexts(&self, tx: &Value) -> Vec<String> {
        let contexts =
            script_contexts(Some(Era::Dijkstra), &bytes(tx), &self.utxo, self.slots, 12).unwrap();
        let contexts = contexts.iter().map(|c| c.context.to_cbor().unwrap());
        let mut contexts: Vec<String> = contexts.map(hex::encode).collect();
        contexts.sort();
        contexts
    }

    /// The place among the sub-transactions, purpose, index, memory and steps of each script.
    fn run(&self, tx: &[u8]) -> Result<Vec<Value>, String> {
        let results = eval_phase_two_raw_for_era(
            Some(Era::Dijkstra),
            tx,
            &self.utxo,
            Some(&self.models),
            MAX_UNITS,
            self.slots,
            12,
            false,
            &mut (),
        );
        let results = results.map_err(|e| {
            assert!(e.is_script_evaluation_failure(), "{e}");
            e.to_string()
        })?;
        let form = |r: &dugite_uplc::phase_two::RedeemerResult| {
            let tag = format!("{:?}", r.tag);
            serde_json::json!([r.sub_index, tag, r.index, r.consumed.mem, r.consumed.cpu])
        };
        Ok(results.iter().map(form).collect())
    }
}

/// The node's own list of a script's arguments is a list with the context.
fn contexts_of_the_node(case: &Value) -> Vec<String> {
    let contexts = case["contexts"].as_array().unwrap().iter();
    let mut contexts: Vec<String> = contexts.map(|c| c.as_str().unwrap().to_owned()).collect();
    contexts.sort();
    contexts
}

#[test]
fn scripts_of_every_level_get_the_contexts_of_cardano_node() {
    let network = network();
    let mut scripts = 0;
    for case in network.file["accepted"].as_array().unwrap() {
        let ours = network.contexts(&case["starved"]);
        assert_eq!(ours, contexts_of_the_node(case), "{}", case["name"]);
        scripts += ours.len();
    }
    assert_eq!(scripts, 31);
    for case in network.file["failing"].as_array().unwrap() {
        let ours = network.contexts(&case["tx"]);
        assert_eq!(ours, contexts_of_the_node(case), "{}", case["name"]);
    }
}

#[test]
fn scripts_of_every_level_use_what_cardano_node_computes() {
    let network = network();
    let mut of_subs = 0;
    for case in network.file["accepted"].as_array().unwrap() {
        let used = network.run(&bytes(&case["accepted"])).unwrap();
        // The units that the transaction declares, which cardano-node found just enough.
        assert_eq!(&Value::Array(used), &case["units"], "{}", case["name"]);
        let units = case["units"].as_array().unwrap();
        of_subs += units.iter().filter(|u| !u[0].is_null()).count();
        assert!(network.run(&bytes(&case["starved"])).is_err());
    }
    assert_eq!(of_subs, 14);
}

#[test]
fn a_failing_script_of_any_level_fails_the_transaction() {
    let network = network();
    for case in network.file["failing"].as_array().unwrap() {
        assert!(
            network.run(&bytes(&case["tx"])).is_err(),
            "{}",
            case["name"]
        );
    }
}

/// `cardano-cli dijkstra transaction calculate-plutus-script-cost online` of 12.0.1 reports both
/// transactions so. Each has a sub-transaction whose script fails.
#[test]
fn each_redeemer_of_the_top_level_is_reported_for_itself() {
    let network = network();
    for case in network.file["evaluated"].as_array().unwrap() {
        let reports = evaluate_each_redeemer(
            Some(Era::Dijkstra),
            &bytes(&case["tx"]),
            &network.utxo,
            Some(&network.models),
            MAX_UNITS,
            network.slots,
            12,
        )
        .unwrap();
        assert!(network.run(&bytes(&case["tx"])).is_err());
        let used = reports[0].result.as_ref().unwrap();
        if case["error_at"].is_null() {
            assert_eq!(reports.len(), 1);
            assert_eq!((used.mem, used.cpu), (1_848, 70_462_243));
        } else {
            assert_eq!(reports.len(), 2);
            let failed = reports[1].result.as_ref().unwrap_err();
            assert!(failed.is_script_evaluation_failure(), "{failed}");
        }
    }
}
