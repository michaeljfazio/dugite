//! A Shelley genesis written by cardano-cli 11.7 `create-testnet-data` keeps its funded
//! addresses and staking data under `extraConfig`. The node must seed the same ledger
//! state from it as from the same data in the 11.0 layout.
//!
//! These tests build the real `Node` on a genesis file (`Node::new`), so the funds, pools
//! and delegations are read off the ledger the node ends up with, not off the loader.
//! cardano-ledger 95b369053fd3 `Shelley/Transition.hs` L497-517 (`resolveInjectionSource`).

use super::era_tag_tests::build_node;

const CLI_11_7_GENESIS: &str =
    include_str!("../../tests/fixtures/cardano-cli-11.7-genesis/shelley-genesis.json");

/// The same genesis with the `extraConfig` data in the legacy fields.
fn legacy_layout(json: &str) -> String {
    let mut v: serde_json::Value = serde_json::from_str(json).unwrap();
    let extra = v.as_object_mut().unwrap().remove("extraConfig").unwrap();
    v["initialFunds"] = extra["initialFunds"]["data"].clone();
    v["staking"] = serde_json::json!({
        "pools": extra["stakePools"]["data"],
        "stake": extra["stakeCredentials"]["data"],
    });
    serde_json::to_string(&v).unwrap()
}

/// (utxo count, sorted pool ids, sorted (credential, pool) delegations) of the ledger
/// a node builds on `genesis_json`.
async fn seeded_ledger(genesis_json: &str) -> (usize, Vec<String>, Vec<String>) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("shelley-genesis.json"), genesis_json).expect("write");
    let node = build_node(dir.path(), dugite_storage::StorageConfig::default());
    let ls = node.ledger_state.read().await;
    let mut pools: Vec<String> = ls
        .certs
        .pool_params
        .keys()
        .map(|k| format!("{k:?}"))
        .collect();
    pools.sort();
    let mut delegations: Vec<String> = ls
        .certs
        .delegations
        .iter()
        .map(|(c, p)| format!("{c:?}->{p:?}"))
        .collect();
    delegations.sort();
    (ls.utxo.utxo_set.len(), pools, delegations)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_seeds_a_cardano_cli_11_7_genesis_like_the_11_0_layout() {
    let (utxos, pools, delegations) = seeded_ledger(CLI_11_7_GENESIS).await;
    assert_eq!(utxos, 21, "the 21 funded addresses are in the UTxO set");
    assert_eq!(pools.len(), 1, "the one pool is registered");
    assert_eq!(delegations.len(), 20, "the 20 delegations are seeded");

    let legacy = seeded_ledger(&legacy_layout(CLI_11_7_GENESIS)).await;
    assert_eq!(
        (utxos, pools, delegations),
        legacy,
        "extraConfig and the legacy layout seed the same ledger"
    );
}
