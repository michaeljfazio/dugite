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
            "6000000000000000000000000000000000000000000000000000000001": 1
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

/// The 11.7 fixture with nothing to inject: no `extraConfig`, no funds, no staking.
fn fixture_without_sources(network_id: &str) -> String {
    fixture_with(|v| {
        v.as_object_mut().unwrap().remove("extraConfig");
        v["initialFunds"] = serde_json::json!({});
        v["staking"] = serde_json::Value::Null;
        v["networkId"] = network_id.into();
    })
}

/// cardano-node refuses Mainnet in `injectInitialFundsAndStaking` before it looks at a
/// source, so a Mainnet genesis with nothing to inject does not start on a chain whose
/// first era is Shelley-based. The same file as Testnet starts.
#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_a_mainnet_genesis_without_sources_on_a_chain_that_skips_byron() {
    let err = startup_error(&fixture_without_sources("Mainnet"), &[]);
    assert!(
        err.contains("Injection of initial data is not allowed on Mainnet"),
        "{err}"
    );

    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("shelley-genesis.json"),
        fixture_without_sources("Testnet"),
    )
    .expect("write");
    super::era_tag_tests::try_build_node(dir.path(), dugite_storage::StorageConfig::default())
        .expect("the same genesis as Testnet starts");
}

/// The refusal is where the injection runs: on a chain whose era at slot 0 is
/// Shelley-based. Mainnet itself starts in Byron (Shelley at epoch 208), is never asked
/// by cardano-node, and is not refused. The triggers decide before the epoch of the
/// network does.
#[test]
fn a_mainnet_genesis_is_refused_only_where_the_injection_runs() {
    use super::era_tag_tests::triggers_up_to;
    use dugite_primitives::era::Era;
    let genesis = |network_id: &str| -> crate::genesis::ShelleyGenesis {
        serde_json::from_str(&fixture_without_sources(network_id)).expect("the genesis parses")
    };
    let (mainnet, testnet) = (genesis("Mainnet"), genesis("Testnet"));
    let none = std::collections::BTreeMap::new();
    let later: std::collections::BTreeMap<Era, u64> = [(Era::Shelley, 2)].into();

    // Starts in Byron: not refused.
    super::refuse_injection_on_mainnet(&mainnet, &none, 208).expect("mainnet's own schedule");
    super::refuse_injection_on_mainnet(&mainnet, &later, 0).expect("Shelley at epoch 2");
    // Starts in a Shelley-based era: refused, by the network's epoch or by a trigger.
    for (triggers, shelley_epoch) in [
        (none.clone(), 0),
        (triggers_up_to(Era::Shelley), 208),
        (triggers_up_to(Era::Conway), 208),
    ] {
        let err = super::refuse_injection_on_mainnet(&mainnet, &triggers, shelley_epoch)
            .expect_err("refused");
        assert!(
            format!("{err:#}").contains("Injection of initial data is not allowed on Mainnet"),
            "{err:#}"
        );
        super::refuse_injection_on_mainnet(&testnet, &triggers, shelley_epoch)
            .expect("a Testnet genesis is never refused here");
    }
}

/// A custom network with `networkId` Mainnet that began in Byron and whose magic the
/// node does not know: with the Shelley epoch in its configuration it is not refused.
/// Without it the node takes Shelley from epoch 0, refuses, and the error names the
/// setting.
#[test]
fn a_mainnet_genesis_on_an_unknown_magic_starts_with_its_shelley_epoch_configured() {
    use dugite_primitives::era::Era;
    let mainnet: crate::genesis::ShelleyGenesis =
        serde_json::from_str(&fixture_without_sources("Mainnet")).expect("the genesis parses");
    // What `shelley_transition_epoch_for_magic` answers for a magic it does not know.
    let unknown_magic = super::epoch::shelley_transition_epoch_for_magic(42);
    assert_eq!(unknown_magic, 0);

    let configured: std::collections::BTreeMap<Era, u64> = [(Era::Shelley, 5)].into();
    super::refuse_injection_on_mainnet(&mainnet, &configured, unknown_magic)
        .expect("Shelley at epoch 5: the chain starts in Byron");

    let err = super::refuse_injection_on_mainnet(&mainnet, &Default::default(), unknown_magic)
        .expect_err("no setting: Shelley is taken from epoch 0");
    let err = format!("{err:#}");
    assert!(err.contains("TestShelleyHardForkAtEpoch"), "{err}");
    assert!(err.contains("magic it does not know"), "{err}");

    // A trigger at 0 is the configuration's own word: no hint to set it.
    let at_zero: std::collections::BTreeMap<Era, u64> = [(Era::Shelley, 0)].into();
    let err = super::refuse_injection_on_mainnet(&mainnet, &at_zero, unknown_magic)
        .expect_err("Shelley at epoch 0");
    assert!(!format!("{err:#}").contains("TestShelleyHardForkAtEpoch"));
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_an_injection_file_with_the_wrong_hash() {
    let funds = br#"{"6000000000000000000000000000000000000000000000000000000001": 5}"#;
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
