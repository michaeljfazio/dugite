//! The forecast horizon against a real chain: no script transaction that the chain has may reach
//! past it. Needs a copy of a cardano-node's or dugite's ImmutableDB of preview, which is only
//! read, and an empty folder for a ledger store:
//!
//! ```text
//! DUGITE_PREVIEW_IMMUTABLE=<dir> DUGITE_REPLAY_DIR=<dir> cargo nextest run --release \
//!     -p dugite-node --run-ignored only -E 'test(no_script_tx_of_preview_reaches)'
//! ```
//!
//! The whole chain is applied from genesis, so what the ledger knows of each hard fork is its
//! own. The epochs around a change of the major version are applied with full validation, scripts
//! included. The replay ends with the first block that certifies an endorser block, which the
//! ImmutableDB does not have.

use std::collections::BTreeMap;
use std::path::PathBuf;

use dugite_ledger::BlockValidationMode;
use dugite_primitives::era::Era;
use dugite_primitives::time::SlotNo;
use dugite_storage::immutable_db::ImmutableDB;

use super::forge_snapshot::horizon_at;

/// What the script transactions of one epoch ask of the horizon.
#[derive(Debug, Default)]
struct Reach {
    blocks: u64,
    /// Blocks judged on a state that knows the next hard fork.
    fork_known: u64,
    script_txs: u64,
    bounded: u64,
    /// Bounds in the last epoch before the horizon.
    in_last_epoch: u64,
    /// Bounds that only a known fork allows.
    needs_the_fork: u64,
    /// The least distance from a bound to the horizon.
    least: Option<u64>,
}

fn folder(name: &str) -> PathBuf {
    std::env::var_os(name)
        .unwrap_or_else(|| panic!("{name} names a folder"))
        .into()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the ImmutableDB of preview"]
async fn no_script_tx_of_preview_reaches_past_the_horizon() {
    super::era_tag_tests::install_test_subscriber();
    let dir = folder("DUGITE_REPLAY_DIR");
    let config = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../config/preview");
    for file in std::fs::read_dir(&config).unwrap() {
        let file = file.unwrap();
        std::fs::copy(file.path(), dir.join(file.file_name())).unwrap();
    }
    let config = crate::config::NodeConfig::load(&dir.join("config.json")).unwrap();
    let storage = super::startup_replay_tests::lsm_storage();
    let node =
        super::era_tag_tests::try_build_node_as_configured(&dir, storage, config, None).unwrap();
    let chain = ImmutableDB::open_read_only(
        &folder("DUGITE_PREVIEW_IMMUTABLE"),
        super::stored_body_bound_to_header,
    )
    .unwrap();

    let mut ledger = node.ledger_state.write().await;
    let mut eras = node.era_history.write().await;
    let mut epochs: BTreeMap<u64, Reach> = BTreeMap::new();
    let mut past = Vec::new();
    let mut last_change = 0;
    let mut validated = 0u64;
    const AT_ONCE: u64 = 4_320;
    let mut from = 0;
    'chain: while from <= chain.tip_slot() {
        let blocks = chain.get_blocks_in_slot_range(from, from + AT_ONCE - 1);
        from += AT_ONCE;
        for cbor in blocks.unwrap() {
            let block = dugite_serialization::decode_block(&cbor).unwrap();
            let slot = block.slot().0;
            if block.dijkstra.as_ref().is_some_and(|c| c.leios.is_some()) {
                println!("the first certified endorser block, at slot {slot}");
                break 'chain;
            }
            let (before, major) = (
                ledger.epoch.0,
                ledger.epochs.protocol_params.protocol_version_major,
            );
            let epoch = ledger.epoch_of_slot(slot);
            let horizon = horizon_at(&eras, &ledger, slot).expect("bounded");
            let unknown =
                eras.forecast_horizon(ledger.tip.point.slot(), ledger.forks_around(slot).0, None);
            let reach = epochs.entry(epoch).or_default();
            reach.blocks += 1;
            reach.fork_known += u64::from(ledger.forks_around(slot).1.is_some());
            if block.era >= Era::Babbage {
                for tx in &block.transactions {
                    if tx.witness_set.redeemers.is_empty() {
                        continue;
                    }
                    reach.script_txs += 1;
                    let bounds = [tx.body.validity_interval_start, tx.body.ttl];
                    let Some(SlotNo(last)) = bounds.into_iter().flatten().max() else {
                        continue;
                    };
                    reach.bounded += 1;
                    reach.in_last_epoch += u64::from(last + 86_400 >= horizon);
                    if unknown.is_some_and(|horizon| last >= horizon) {
                        reach.needs_the_fork += 1;
                        println!("slot {slot}, tx {}, up to {last}: a known fork", tx.hash);
                    }
                    if last >= horizon {
                        past.push((slot, tx.hash, last, horizon));
                    } else {
                        let left = horizon - last;
                        reach.least = Some(reach.least.map_or(left, |least| least.min(left)));
                    }
                }
            }
            let changes = ledger.protocol_major_for_slot((ledger.epoch.0 + 1) * 86_400) != major;
            let near = epoch <= last_change + 1 || changes;
            let mode = if near && epoch > 0 {
                validated += 1;
                ledger.phase2_apply_horizon = Some(horizon);
                BlockValidationMode::ValidateAll
            } else {
                BlockValidationMode::ApplyOnly
            };
            if let Err(e) = ledger.apply_block(&block, mode) {
                panic!("the block at slot {slot} is refused: {e}");
            }
            super::epoch::reconcile_era_history(&mut eras, 2, &mut ledger);
            let now = ledger.epochs.protocol_params.protocol_version_major;
            if now != major {
                println!("epoch {epoch}: version {major} -> {now}, {:?}", ledger.era);
                last_change = epoch;
            }
            if ledger.epoch.0 != before {
                if let Some(reach) = epochs.get(&before) {
                    println!("epoch {before}: {reach:?}");
                }
            }
        }
    }
    println!(
        "validated in full: {validated} blocks; ended at {}",
        ledger.tip
    );
    println!("past the horizon: {past:?}");
    assert!(past.is_empty());
}
