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

// ── Every loader refusal stops `Node::new` ─────────────────────────────────────
//
// cardano-node cannot build its initial ledger state from a genesis it refuses, so it
// does not start. `Node::new` used to catch every Shelley genesis load error, log a
// warning and carry on with NO Shelley genesis (no parameters, funds or staking). Each
// test below goes through the real startup path and requires that it fails, with the
// loader's reason in the error chain.

/// `Node::new` on `genesis_json` (plus `extra_files` beside it), as `{e:#}`.
fn startup_error(genesis_json: &str, extra_files: &[(&str, &[u8])]) -> String {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("shelley-genesis.json"), genesis_json).expect("write");
    for (name, bytes) in extra_files {
        std::fs::write(dir.path().join(name), bytes).expect("write extra file");
    }
    match super::era_tag_tests::try_build_node(dir.path(), dugite_storage::StorageConfig::default())
    {
        Ok(_) => panic!("Node::new started on a genesis the loader refuses"),
        Err(e) => format!("{e:#}"),
    }
}

/// The 11.7 fixture with `f` applied to its JSON.
fn fixture_with(f: impl FnOnce(&mut serde_json::Value)) -> String {
    let mut v: serde_json::Value = serde_json::from_str(CLI_11_7_GENESIS).unwrap();
    f(&mut v);
    serde_json::to_string(&v).unwrap()
}

fn assert_refused(err: &str, reason: &str) {
    assert!(
        err.contains("failed to load the Shelley genesis"),
        "startup error names the Shelley genesis: {err}"
    );
    assert!(
        err.contains(reason),
        "startup error carries `{reason}`: {err}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_extra_config_conflicting_with_a_legacy_field() {
    let json = fixture_with(|v| {
        v["initialFunds"] = serde_json::json!({
            "addr_test1vztc80na8320zymhjekl40yjsnxkcvhu58x59mc2fuwvgkc332vxv": 1
        });
    });
    assert_refused(
        &startup_error(&json, &[]),
        "Both legacy and 'extraConfig.initialFunds' are specified",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_injection_on_mainnet() {
    let json = fixture_with(|v| v["networkId"] = "Mainnet".into());
    assert_refused(&startup_error(&json, &[]), "is not allowed on Mainnet");
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_an_injection_file_with_the_wrong_hash() {
    let funds = br#"{"addr_test1vztc80na8320zymhjekl40yjsnxkcvhu58x59mc2fuwvgkc332vxv": 5}"#;
    let json = fixture_with(|v| {
        v["extraConfig"]["initialFunds"] = serde_json::json!({
            "file": ["funds.json"],
            "hash": "00".repeat(32),
        });
    });
    assert_refused(
        &startup_error(&json, &[("funds.json", funds)]),
        "Hash mismatch for injection file",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_an_injection_with_both_file_and_data() {
    let json = fixture_with(|v| {
        v["extraConfig"]["initialFunds"]["file"] = serde_json::json!(["funds.json"]);
        v["extraConfig"]["initialFunds"]["hash"] = "00".repeat(32).into();
    });
    assert_refused(
        &startup_error(&json, &[]),
        "cannot specify both \"file\" and \"data\"",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_an_injection_file_path_that_leaves_the_genesis_directory() {
    let json = fixture_with(|v| {
        v["extraConfig"]["initialFunds"] = serde_json::json!({
            "file": ["..", "funds.json"],
            "hash": "00".repeat(32),
        });
    });
    assert_refused(
        &startup_error(&json, &[]),
        "extraConfig.initialFunds: invalid file path segment \"..\"",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_a_delegation_to_an_unregistered_pool() {
    // cardano-ledger 95b369053fd3 `Shelley/Transition.hs` L286-299: `error $
    // delegationInvariantMsg ..` when the delegated pool is not registered.
    let json = fixture_with(|v| {
        let stake = v["extraConfig"]["stakeCredentials"]["data"]
            .as_object_mut()
            .unwrap();
        let first = stake.keys().next().unwrap().clone();
        stake[&first] = "ab".repeat(28).into();
    });
    assert_refused(&startup_error(&json, &[]), "to an unregistered stake pool");
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_an_unparsable_shelley_genesis() {
    assert_refused(
        &startup_error("{ not json", &[]),
        "Failed to parse Shelley genesis",
    );
}
