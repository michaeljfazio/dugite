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

// ── The history follows the ledger (#1238 review) ───────────────────────────

use dugite_network::{TxValidationError, TxValidator};
use tokio::sync::watch;

use super::era_tag_tests::Harness;
use super::serve::LedgerTxValidator;

/// The validator the node hands N2C, N2N and RPC, over the node's own ledger and
/// era history.
fn node_validator(h: &Harness) -> LedgerTxValidator {
    LedgerTxValidator {
        ledger: h.node.ledger_state.clone(),
        slot_config: dugite_ledger::plutus::SlotConfig {
            zero_time: 0,
            zero_slot: 0,
            slot_length: 1000,
            safe_zone_horizon_slot: None,
        },
        metrics: h.node.metrics.clone(),
        mempool: None,
        network: dugite_primitives::network::NetworkId::Testnet,
        era_history: h.node.era_history.clone(),
    }
}

/// `(era, start epoch)` of every entry of the node's era history.
async fn history_of(h: &Harness) -> Vec<(Era, u64)> {
    h.node
        .era_history
        .read()
        .await
        .entries()
        .iter()
        .map(|e| (e.era, e.start.epoch))
        .collect()
}

/// B1: a fresh devnet (magic 42, Conway from epoch 0). The genesis ledger's era
/// is a placeholder, so the first Conway block records no transition; the era
/// history used to stay at Shelley and `validate_tx` answered every Conway
/// submission with `HardForkApplyTxErrWrongEra`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fresh_devnet_admits_a_conway_transaction_after_its_first_block() {
    let mut h = Harness::new_with(10, 40, dugite_storage::StorageConfig::default()).await;
    let _ = h.bootstrap(Era::Conway, 10).await;
    assert_eq!(
        h.node.era_history.read().await.current_era(),
        Era::Conway,
        "the history follows the ledger"
    );
    let v = node_validator(&h);
    let conway = Era::Conway.to_era_index() as u16;
    // Garbage bytes: the point is that the WIRE-ERA check passes and the
    // verdict is about the bytes, not the era.
    match v.validate_tx(conway, &[0xff, 0x00]) {
        Err(TxValidationError::HardForkApplyTxErrWrongEra { .. }) => {
            panic!("a Conway transaction on a Conway ledger is not a wrong-era submission")
        }
        Err(TxValidationError::DecodeFailed { .. }) => {}
        other => panic!("expected a decode failure, got {other:?}"),
    }
}

/// B2: a ledger replayed from Origin crosses Babbage and Conway with no
/// consumer of the transitions. The history must end up as the full list, with
/// the live transition at its own epoch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replay_from_origin_yields_the_full_era_history() {
    // The chain, built live on one node.
    let mut live = Harness::new_with(8, 40, dugite_storage::StorageConfig::default()).await;
    live.node
        .ledger_state
        .write()
        .await
        .set_hard_fork_triggers([(Era::Conway, 1)].into_iter().collect());
    let b1 = live.bootstrap(Era::Babbage, 8).await;
    let (_, c2) = live
        .honest_leader_block(Era::Conway, 8, 100, 200, 2, b1.1)
        .await;
    live.deliver(&c2).await;
    let expected = vec![
        (Era::Byron, 0),
        (Era::Shelley, 0),
        (Era::Allegra, 0),
        (Era::Mary, 0),
        (Era::Alonzo, 0),
        (Era::Babbage, 0),
        (Era::Conway, 1),
    ];
    assert_eq!(history_of(&live).await, expected, "the live node");
    let first = live
        .node
        .chain_db
        .read()
        .await
        .get_block(&b1.1)
        .unwrap()
        .expect("block 1 is stored");

    // The same chain replayed from Origin on a node that applied nothing.
    let mut replay = Harness::new_with(8, 40, dugite_storage::StorageConfig::default()).await;
    replay
        .node
        .ledger_state
        .write()
        .await
        .set_hard_fork_triggers([(Era::Conway, 1)].into_iter().collect());
    assert_eq!(history_of(&replay).await.len(), 2, "Byron and Shelley only");
    for cbor in [first, c2] {
        let b = replay.decode(&cbor).unwrap();
        replay
            .node
            .chain_db
            .write()
            .await
            .add_block(*b.hash(), b.slot(), b.block_number(), *b.prev_hash(), cbor)
            .expect("store");
    }
    let (_tx, rx) = watch::channel(false);
    replay.node.replay_ledger_from_storage(rx).await;
    assert_eq!(replay.ledger_era().await, Era::Conway, "the replay applied");
    assert_eq!(
        history_of(&replay).await,
        expected,
        "the replayed history equals the live one"
    );
}

/// B1 (preview): from genesis the first block is already past Allegra, Mary and
/// Alonzo, so they are never a transition; the history records them from the
/// network's table, and a later fork at its own epoch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn preview_from_genesis_yields_all_seven_eras() {
    // The test forger writes Babbage and later blocks, not Alonzo, so the first
    // block is Babbage: Allegra, Mary and Alonzo are still never a transition
    // (the placeholder genesis ledger jumps straight to the first block's era).
    let mut h = Harness::new_with_magic(8, 40, dugite_storage::StorageConfig::default(), 2).await;
    h.node
        .ledger_state
        .write()
        .await
        .set_hard_fork_triggers([(Era::Conway, 1)].into_iter().collect());
    let b1 = h.bootstrap(Era::Babbage, 8).await;
    assert_eq!(
        h.node.era_history.read().await.current_era(),
        Era::Babbage,
        "after the first block"
    );
    let (_, c2) = h
        .honest_leader_block(Era::Conway, 8, 100, 200, 2, b1.1)
        .await;
    h.deliver(&c2).await;
    let history = history_of(&h).await;
    let eras: Vec<Era> = history.iter().map(|(e, _)| *e).collect();
    assert_eq!(
        eras,
        vec![
            Era::Byron,
            Era::Shelley,
            Era::Allegra,
            Era::Mary,
            Era::Alonzo,
            Era::Babbage,
            Era::Conway
        ],
        "seven eras, as Haskell's summary has: {history:?}"
    );
    // Preview's own table puts Allegra, Mary and Alonzo at epoch 0.
    assert_eq!(
        &history[2..5],
        &[(Era::Allegra, 0), (Era::Mary, 0), (Era::Alonzo, 0)]
    );
    // Ascending, never before the era it follows.
    assert!(history.windows(2).all(|w| w[0].1 <= w[1].1), "{history:?}");
}
