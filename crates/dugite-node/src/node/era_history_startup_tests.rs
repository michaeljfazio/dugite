//! The era history a node starts with (#1238).
//!
//! `Node::new` seeded the HFC era history from a per-network transition table up
//! to the genesis ledger's placeholder era (`Conway`). On preprod the table put
//! Allegra, Mary and Alonzo at epoch 0, before the Shelley start at epoch 4, so
//! a start with debug assertions panicked in `EraHistory::record_era_transition`.
//! These tests start a real `Node` for each known network on a temporary
//! database (the test profile has debug assertions on).

use dugite_primitives::era::Era;

use super::era_tag_tests::try_build_node_for_magic;

/// Shelley genesis with the real shape of `magic`'s network.
fn genesis_json(epoch_length: u64, k: u64) -> String {
    format!(
        r#"{{
  "systemStart": "2022-06-01T00:00:00Z",
  "networkMagic": 1,
  "networkId": "Testnet",
  "activeSlotsCoeff": 0.05,
  "securityParam": {k},
  "epochLength": {epoch_length},
  "slotLength": 1,
  "maxLovelaceSupply": 45000000000000000,
  "maxKESEvolutions": 62,
  "slotsPerKESPeriod": 129600,
  "updateQuorum": 5,
  "protocolParams": {{
    "minFeeA": 44, "minFeeB": 155381, "maxBlockBodySize": 65536,
    "maxTxSize": 16384, "maxBlockHeaderSize": 1100, "keyDeposit": 2000000,
    "poolDeposit": 500000000, "minPoolCost": 340000000, "eMax": 18,
    "nOpt": 150, "a0": 0.3, "rho": 0.003, "tau": 0.2,
    "protocolVersion": {{ "major": 2, "minor": 0 }}
  }}
}}"#
    )
}

/// A fresh start on every known network does not panic and begins as Byron then
/// Shelley (preprod and mainnet) or Shelley only on its Byron-less start
/// (preview): no era transition is assumed before a block applies.
#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_start_seeds_no_era_transitions_on_any_known_network() {
    for (magic, epoch_length, k) in [
        (1u64, 432_000u64, 2160u64),
        (764_824_073, 432_000, 2160),
        (2, 86_400, 432),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("shelley-genesis.json"),
            genesis_json(epoch_length, k),
        )
        .expect("write genesis");
        let node =
            try_build_node_for_magic(dir.path(), dugite_storage::StorageConfig::default(), magic)
                .unwrap_or_else(|e| panic!("magic {magic}: Node::new failed: {e:#}"));
        let eh = node.era_history.read().await;
        assert_eq!(
            eh.current_era(),
            Era::Shelley,
            "magic {magic}: a fresh chain has crossed no era transition"
        );
        assert_eq!(eh.len(), 2, "magic {magic}: Byron and Shelley only");
    }
}
