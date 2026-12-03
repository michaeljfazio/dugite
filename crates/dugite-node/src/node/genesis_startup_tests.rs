//! A configured Alonzo or Conway genesis that does not load stops the node.
//!
//! cardano-node cannot build its initial ledger state without every configured
//! genesis, so it refuses to start. `Node::new` used to `warn!` and continue,
//! which dropped the whole genesis (max value size, collateral, ex-unit
//! limits, the cost-model override and the hash check) and ran on built-in
//! defaults.

use super::era_tag_tests::{shelley_genesis_json, try_build_node_with_config};
use super::Node;
use crate::config::NodeConfig;

const MAINNET_ALONZO: &str = include_str!("../../../../config/mainnet/alonzo-genesis.json");
const MAINNET_CONWAY: &str = include_str!("../../../../config/mainnet/conway-genesis.json");

/// `Node::new` on a fresh directory holding the test Shelley genesis plus the
/// given Alonzo and Conway genesis texts.
fn start(alonzo: &str, conway: &str) -> (tempfile::TempDir, anyhow::Result<Node>) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("shelley-genesis.json"),
        shelley_genesis_json(10, 40),
    )
    .unwrap();
    std::fs::write(dir.path().join("alonzo-genesis.json"), alonzo).unwrap();
    std::fs::write(dir.path().join("conway-genesis.json"), conway).unwrap();
    let config = NodeConfig {
        shelley_genesis_file: Some("shelley-genesis.json".into()),
        alonzo_genesis_file: Some("alonzo-genesis.json".into()),
        conway_genesis_file: Some("conway-genesis.json".into()),
        network_magic: Some(42),
        ..NodeConfig::default()
    };
    let result = try_build_node_with_config(dir.path(), Default::default(), config);
    (dir, result)
}

/// The refusal's message. A refused start must not have touched the
/// database: the genesis files are checked before the ChainDB is opened (it
/// used to leave `immutable/chunk_size`, `hash_index.dat`, `volatile-wal.bin`
/// and `lock` behind).
fn refusal(alonzo: &str, conway: &str) -> String {
    let (dir, result) = start(alonzo, conway);
    match result {
        Ok(_) => panic!("Node::new must refuse to start on a genesis that does not load"),
        Err(e) => {
            assert!(
                !dir.path().join("db").exists(),
                "a refused start must write nothing to the database"
            );
            format!("{e:#}")
        }
    }
}

/// The control: the same startup with mainnet's real Alonzo and Conway
/// genesis files succeeds, so each refusal below is about the file it breaks.
#[tokio::test(flavor = "multi_thread")]
async fn startup_accepts_the_mainnet_alonzo_and_conway_genesis() {
    let (_dir, result) = start(MAINNET_ALONZO, MAINNET_CONWAY);
    if let Err(e) = result {
        panic!("mainnet Alonzo + Conway genesis must start: {e:#}");
    }
}

/// An execution price aeson's `FromJSON (Ratio a)` refuses ("Ratio
/// denominator was 0") stops the node.
#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_a_zero_denominator_alonzo_price() {
    let bad = MAINNET_ALONZO.replacen(
        "\"numerator\" :   577,\n\t    \"denominator\" : 10000",
        "\"numerator\" :   577,\n\t    \"denominator\" : 0",
        1,
    );
    assert_ne!(bad, MAINNET_ALONZO, "the fixture edit must apply");
    let err = refusal(&bad, MAINNET_CONWAY);
    assert!(err.contains("failed to load the Alonzo genesis"), "{err}");
    assert!(err.contains("denominator was 0"), "{err}");
}

/// The fuzz crash's value, through the real startup path.
#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_an_unrepresentable_alonzo_float_price() {
    let v: serde_json::Value = serde_json::from_str(MAINNET_ALONZO).unwrap();
    let mut v = v;
    v["executionPrices"]["prMem"] =
        serde_json::from_str("33333333333333334000000000000000").unwrap();
    let err = refusal(&v.to_string(), MAINNET_CONWAY);
    assert!(err.contains("failed to load the Alonzo genesis"), "{err}");
    assert!(err.contains("outside of bounds"), "{err}");
}

/// A Conway genesis that does not parse stops the node.
#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_an_unparsable_conway_genesis() {
    let err = refusal(MAINNET_ALONZO, "{ not json");
    assert!(err.contains("failed to load the Conway genesis"), "{err}");
}
