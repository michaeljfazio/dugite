//! The rollback window across a restart.
//!
//! Haskell's ChainDB copies a block to the ImmutableDB only once it is more
//! than k blocks deep on the current chain (`copyToImmutableDBRunner` waits
//! for `AF.length curChain > AF.length curChainVolSuffix`, the suffix being
//! `takeVolatileSuffix weights k` (`ChainDB/Impl/Query.hs` L181-185), then
//! `copyToImmutableDB` copies exactly the blocks below it, L171-207 — all
//! ouroboros-consensus 5.4.0.1 `ChainDB/Impl/Background.hs` L258-285), and
//! `closeDB` (`ChainDB/Impl.hs` L437-465) copies nothing: it stops the
//! background threads and closes the three databases. At the next start
//! `initialChainSelection` (`ChainDB/Impl/ChainSel.hs` L130-181) rebuilds the
//! selection from the VolatileDB, anchored at the ImmutableDB tip. So the
//! last k blocks stay volatile across a restart and the node can still roll
//! back up to k of them.
//!
//! These tests drive the real node: blocks from the real forge through
//! `apply_fetched_block`, the real shutdown flush
//! (`flush_chain_db_for_shutdown`) and shutdown snapshot, then `Node::new` on
//! the same database and the startup replay, as `run` does.
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use tokio::sync::{mpsc, watch};

use super::era_tag_tests::{pool_credentials, try_build_node_with_config, Harness};
use super::startup_replay_tests::{copy_crash_image, extend, lsm_storage};

const PV: u64 = 10;
const K: u64 = 3;
/// Blocks on the chain before the restart: B1..=B10.
const TIP_BLOCK: u64 = 10;

fn in_memory() -> dugite_storage::StorageConfig {
    let mut s = dugite_storage::StorageConfig::default();
    s.utxo.backend = dugite_storage::UtxoBackend::InMemory;
    s
}

fn point(t: (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(t.0), t.1)
}

/// The node configuration, with a Byron genesis whose `protocolConsts.k` is
/// `byron_k` (`None`: no Byron genesis). The Shelley genesis carries k = `K`.
/// Real networks have both, with the same k, and startup refuses any other pair.
pub(super) fn node_config_with(
    dir: &std::path::Path,
    byron_k: Option<u64>,
) -> crate::config::NodeConfig {
    let mut config = crate::config::NodeConfig {
        shelley_genesis_file: Some("shelley-genesis.json".into()),
        network_magic: Some(42),
        ..crate::config::NodeConfig::default()
    };
    if let Some(byron_k) = byron_k {
        // Preprod's Byron genesis (for a well-formed `blockVersionData`) with
        // this k and magic and no initial balances.
        let preprod = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../config/preprod/byron-genesis.json");
        let mut g: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(preprod).expect("read")).expect("json");
        g["protocolConsts"]["k"] = byron_k.into();
        g["protocolConsts"]["protocolMagic"] = 42.into();
        g["avvmDistr"] = serde_json::json!({});
        g["nonAvvmBalances"] = serde_json::json!({});
        std::fs::write(dir.join("byron-genesis.json"), g.to_string()).expect("write byron genesis");
        config.byron_genesis_file = Some("byron-genesis.json".into());
    }
    config
}

/// A node with k = 3 whose chain is B1..=B10, with a ledger snapshot at B2 (k
/// deep after the restart, so the startup replay starts there). The runtime
/// retention is 10 000 blocks (`DUGITE_VOLATILE_RETAIN`), so before shutdown
/// every block is still volatile. `blocks[i]` is B(i+1). The Byron genesis
/// has the same k.
pub(super) async fn chain(
    storage: &dugite_storage::StorageConfig,
) -> (Harness, Vec<(u64, Hash32)>) {
    chain_with(storage, Some(K)).await
}

/// As [`chain`], with a Byron genesis of k = `byron_k` (`None`: none).
async fn chain_with(
    storage: &dugite_storage::StorageConfig,
    byron_k: Option<u64>,
) -> (Harness, Vec<(u64, Hash32)>) {
    let mut h = Harness::new_with_config(
        PV,
        K,
        storage.clone(),
        |g| g,
        |dir| node_config_with(dir, byron_k),
    )
    .await;
    assert_eq!(h.node.consensus.security_param, K, "consensus runs on k");
    // A wide retention, set on the node: `DUGITE_VOLATILE_RETAIN` is
    // shared by every test of the process under `cargo test`, and other
    // tests set it to 2.
    h.node.volatile_retain_override = Some(10_000);
    let mut blocks = vec![h.bootstrap(Era::Conway, PV).await];
    for block_no in 2..=TIP_BLOCK {
        let tip = *blocks.last().unwrap();
        blocks.push(extend(&mut h, tip.0 + 1, block_no, tip.1).await);
        h.node.run_background_maintenance().await;
        if block_no == 2 {
            h.node.save_ledger_snapshot().await;
        }
    }
    assert_eq!(
        h.node.chain_db.read().await.get_immutable_tip_point(),
        None,
        "the runtime flush keeps far more than k blocks volatile"
    );
    (h, blocks)
}

/// Unless told otherwise the running node keeps the last k blocks volatile and no more.
#[tokio::test(flavor = "multi_thread")]
async fn the_running_node_copies_every_block_that_is_more_than_k_deep() {
    let config = |dir: &std::path::Path| node_config_with(dir, Some(K));
    let mut h = Harness::new_with_config(PV, K, in_memory(), |g| g, config).await;
    assert!(h.node.volatile_retain_override.is_none(), "control");
    let mut blocks = vec![h.bootstrap(Era::Conway, PV).await];
    for block_no in 2..=TIP_BLOCK {
        let tip = *blocks.last().unwrap();
        blocks.push(extend(&mut h, tip.0 + 1, block_no, tip.1).await);
        h.node.run_background_maintenance().await;
        let immutable = h.node.chain_db.read().await.get_immutable_tip_point();
        let expected = blocks.len().checked_sub(K as usize + 1);
        assert_eq!(immutable, expected.map(|i| point(blocks[i])), "{block_no}");
    }
}

/// The node takes its periodic snapshots every 40k slots, with the k of its genesis.
#[tokio::test(flavor = "multi_thread")]
async fn the_snapshot_interval_is_forty_k_slots() {
    let config = |dir: &std::path::Path| node_config_with(dir, Some(K));
    let h = Harness::new_with_config(PV, K, in_memory(), |g| g, config).await;
    let scheduler = &h.node.bg_snapshot_scheduler;
    assert_eq!(scheduler.snapshot_slot_interval(), 40 * K);
}

/// The graceful stop as `run` performs it: the shutdown flush (which persists
/// the ChainDB), then the shutdown ledger snapshot.
pub(super) async fn graceful_stop(h: &Harness) {
    h.node.flush_chain_db_for_shutdown().await;
    h.node.save_ledger_snapshot().await;
}

/// `Node::new` on a copy of the database as the stopped (or killed) node left
/// it, then the startup replay, as `run` does.
async fn restart(h: Harness, storage: &dugite_storage::StorageConfig) -> Harness {
    super::utxo_pairing_tests::flush_store(&h.node).await;
    let image = tempfile::tempdir().expect("tempdir");
    copy_crash_image(h.dir.path(), image.path());
    drop(h);
    reopen(image, storage).await
}

async fn reopen(image: tempfile::TempDir, storage: &dugite_storage::StorageConfig) -> Harness {
    reopen_with(image, storage, K).await
}

/// As [`reopen`], on a network with `k`.
pub(super) async fn reopen_with(
    image: tempfile::TempDir,
    storage: &dugite_storage::StorageConfig,
    k: u64,
) -> Harness {
    let config = node_config_with(image.path(), Some(k));
    let node = try_build_node_with_config(image.path(), storage.clone(), config)
        .expect("Node::new on the stopped node's database");
    let (tx, rx) = mpsc::channel(16);
    let (peer_tx, peer_rx) = mpsc::channel(16);
    let mut h = Harness {
        node,
        creds: pool_credentials().0,
        tx,
        peer_rx,
        dir: image,
    };
    h.node.fetched_blocks_rx = Some(rx);
    h.node.peer_failure_tx = Some(peer_tx);
    h.node.volatile_retain_override = Some(10_000);
    let (_stx, srx) = watch::channel(false);
    if !h.node.replay_ledger_from_storage(srx).await {
        h.node.reanchor_ledger_seq("startup replay complete").await;
    }
    h
}

async fn immutable_tip(h: &Harness) -> Option<Point> {
    h.node.chain_db.read().await.get_immutable_tip_point()
}

/// Forge and deliver a fork of `len` blocks off `blocks[fork_parent]`, its
/// first block in a slot after `after_slot`. Returns the fork's blocks.
async fn deliver_fork(
    h: &mut Harness,
    blocks: &[(u64, Hash32)],
    fork_parent: usize,
    len: u64,
    after_slot: u64,
) -> Vec<(u64, Hash32)> {
    let mut prev = blocks[fork_parent];
    let mut slot = after_slot;
    let mut fork = Vec::new();
    for i in 0..len {
        let block_no = fork_parent as u64 + 2 + i;
        let (s, cbor) = h
            .honest_leader_block(Era::Conway, PV, slot + 1, slot + 201, block_no, prev.1)
            .await;
        let b = h.deliver(&cbor).await;
        prev = (s, *b.hash());
        slot = s;
        fork.push(prev);
    }
    fork
}

/// After a graceful stop the last k blocks are still volatile: the ImmutableDB
/// ends exactly k blocks below the tip, and the restart selects the full chain.
async fn stop_keeps_k_volatile(storage: dugite_storage::StorageConfig) {
    let (h, blocks) = chain(&storage).await;
    let tip = point(blocks[TIP_BLOCK as usize - 1]);
    graceful_stop(&h).await;
    let k_deep = point(blocks[(TIP_BLOCK - K) as usize - 1]);
    assert_eq!(
        immutable_tip(&h).await,
        Some(k_deep.clone()),
        "the shutdown flush ends the ImmutableDB exactly k blocks below the tip"
    );
    let h = restart(h, &storage).await;
    assert_eq!(immutable_tip(&h).await, Some(k_deep));
    assert_eq!(
        h.chain_db_tip_point().await,
        tip,
        "the restart selects the tip"
    );
    assert_eq!(
        h.ledger_tip_point().await,
        tip,
        "the ledger replays to the tip"
    );
    assert_eq!(
        h.node.chain_db.read().await.volatile_selected_chain_count(),
        K as usize,
        "the last k blocks are volatile and selected after the restart"
    );
    assert!(h.node.ledger_halted().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn graceful_stop_keeps_the_last_k_blocks_volatile_in_memory() {
    stop_keeps_k_volatile(in_memory()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn graceful_stop_keeps_the_last_k_blocks_volatile_lsm() {
    stop_keeps_k_volatile(lsm_storage()).await;
}

/// After a graceful stop and restart, a longer fork that rolls back exactly k
/// blocks (to the ImmutableDB tip) is adopted, by the chain and the ledger.
async fn restart_then_rollback_k(storage: dugite_storage::StorageConfig) {
    let (h, blocks) = chain(&storage).await;
    graceful_stop(&h).await;
    let mut h = restart(h, &storage).await;
    let tip_slot = blocks[TIP_BLOCK as usize - 1].0;
    // Fork off B7 = the block k below the tip: B8..B10 roll back.
    let parent = (TIP_BLOCK - K) as usize - 1;
    let fork = deliver_fork(&mut h, &blocks, parent, K + 1, tip_slot).await;
    let want = point(*fork.last().unwrap());
    assert_eq!(
        h.chain_db_tip_point().await,
        want,
        "a longer fork k deep is adopted after a restart"
    );
    assert_eq!(
        h.ledger_tip_point().await,
        want,
        "and the ledger follows it"
    );
    for (_, hash) in &fork {
        assert!(!h.is_marked_invalid(hash).await, "no fork block is invalid");
    }
    assert!(h.node.ledger_halted().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_then_rollback_of_k_blocks_to_a_longer_fork_in_memory() {
    restart_then_rollback_k(in_memory()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_then_rollback_of_k_blocks_to_a_longer_fork_lsm() {
    restart_then_rollback_k(lsm_storage()).await;
}

/// A shorter fork that was stored before a graceful stop is still stored after
/// the restart, and is adopted once blocks that arrive later make it the longer
/// one. It branches off at the ImmutableDB tip of the restart, so the open must
/// tell it from a fork that can no longer be adopted.
async fn a_fork_stored_before_the_stop_is_adopted_after_it(storage: dugite_storage::StorageConfig) {
    let (mut h, blocks) = chain(&storage).await;
    let tip = blocks[TIP_BLOCK as usize - 1];
    // B8' and B9' on B7, k below the tip.
    let parent = (TIP_BLOCK - K) as usize - 1;
    let stored = deliver_fork(&mut h, &blocks, parent, K - 1, tip.0).await;
    assert_eq!(h.chain_db_tip_point().await, point(tip), "control: shorter");
    graceful_stop(&h).await;
    let mut h = restart(h, &storage).await;
    assert_eq!(immutable_tip(&h).await, Some(point(blocks[parent])));
    assert_eq!(h.chain_db_tip_point().await, point(tip));
    for (_, hash) in &stored {
        assert!(
            h.node.chain_db.read().await.has_block(hash),
            "the restart keeps the fork"
        );
    }
    // B10' and B11' alone reach the node now.
    let fork: Vec<_> = blocks[..=parent].iter().chain(&stored).copied().collect();
    let last = fork.len() - 1;
    let after = stored.last().expect("a fork").0;
    let new = deliver_fork(&mut h, &fork, last, 2, after).await;
    let want = point(*new.last().expect("new blocks"));
    assert_eq!(h.chain_db_tip_point().await, want);
    assert_eq!(h.ledger_tip_point().await, want, "the ledger follows");
    assert!(h.node.ledger_halted().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fork_stored_before_the_stop_is_adopted_after_it_in_memory() {
    a_fork_stored_before_the_stop_is_adopted_after_it(in_memory()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fork_stored_before_the_stop_is_adopted_after_it_lsm() {
    a_fork_stored_before_the_stop_is_adopted_after_it(lsm_storage()).await;
}

/// A shallower rollback (1 block) after a restart is adopted too.
#[tokio::test(flavor = "multi_thread")]
async fn restart_then_rollback_of_one_block_to_a_longer_fork() {
    let storage = in_memory();
    let (h, blocks) = chain(&storage).await;
    graceful_stop(&h).await;
    let mut h = restart(h, &storage).await;
    let tip_slot = blocks[TIP_BLOCK as usize - 1].0;
    let parent = TIP_BLOCK as usize - 2; // B9: B10 rolls back
    let fork = deliver_fork(&mut h, &blocks, parent, 2, tip_slot).await;
    let want = point(*fork.last().unwrap());
    assert_eq!(h.chain_db_tip_point().await, want);
    assert_eq!(h.ledger_tip_point().await, want);
}

/// A longer fork that would roll back k + 1 blocks after a restart is refused:
/// its parent is below the ImmutableDB tip, and the node stays on its chain.
#[tokio::test(flavor = "multi_thread")]
async fn restart_then_rollback_of_more_than_k_blocks_is_refused() {
    let storage = in_memory();
    let (h, blocks) = chain(&storage).await;
    graceful_stop(&h).await;
    let mut h = restart(h, &storage).await;
    let tip = point(blocks[TIP_BLOCK as usize - 1]);
    // Fork off B6: B7..B10 (k + 1 blocks) would roll back.
    let parent = (TIP_BLOCK - K) as usize - 2;
    let fork = deliver_fork(&mut h, &blocks, parent, K + 3, tip.slot().unwrap().0).await;
    assert_eq!(fork.len() as u64, K + 3);
    assert_eq!(
        h.chain_db_tip_point().await,
        tip,
        "a fork more than k deep is never adopted"
    );
    assert_eq!(
        h.ledger_tip_point().await,
        tip,
        "the ledger stays on the chain"
    );
    assert_eq!(
        immutable_tip(&h).await,
        Some(point(blocks[(TIP_BLOCK - K) as usize - 1])),
        "the ImmutableDB is unchanged"
    );
}

/// A kill -9 in the middle of the shutdown: the flush has appended blocks to
/// the ImmutableDB, but neither the chunk file's buffered tail nor the index
/// was made durable (`persist` did not run). The copy is taken while the node
/// is still alive, so it holds exactly what a killed process leaves on disk.
/// No block is lost: the restart selects the whole chain and the ledger
/// replays to its tip. `batch` bounds how many blocks the flush moved before
/// the kill (`u64::MAX` = the whole shutdown flush).
async fn kill_mid_shutdown(batch: u64) {
    let storage = in_memory();
    let (h, blocks) = chain(&storage).await;
    let tip = point(blocks[TIP_BLOCK as usize - 1]);
    {
        let retain = h.node.flush_lag_retain().await;
        let mut db = h.node.chain_db.write().await;
        let moved = db
            .flush_to_immutable_batch_retain(retain, batch)
            .expect("flush");
        assert!(moved > 0, "the flush moved blocks before the kill");
    }
    let image = tempfile::tempdir().expect("tempdir");
    copy_crash_image(h.dir.path(), image.path());
    drop(h);
    let h = reopen(image, &storage).await;
    assert_eq!(
        h.chain_db_tip_point().await,
        tip,
        "the restart selects the tip"
    );
    assert_eq!(
        h.ledger_tip_point().await,
        tip,
        "the ledger replays to the tip"
    );
    let db = h.node.chain_db.read().await;
    for (i, (_, hash)) in blocks.iter().enumerate() {
        assert!(
            db.get_block(hash).expect("read").is_some(),
            "B{} survives the kill",
            i + 1
        );
    }
    let imm_block = db.get_immutable_tip().block_number.0;
    assert!(
        imm_block <= TIP_BLOCK - K,
        "the ImmutableDB never holds a block within k of the tip (holds up to B{imm_block})"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn kill_after_the_whole_shutdown_flush_before_persist_loses_no_block() {
    kill_mid_shutdown(u64::MAX).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn kill_part_way_through_the_shutdown_flush_loses_no_block() {
    kill_mid_shutdown(2).await;
}

/// The ChainDB's window is consensus's k (the Shelley genesis `securityParam`)
/// with or without a Byron genesis: after the shutdown flush the ImmutableDB
/// ends exactly Shelley-k blocks below the tip. Haskell's ChainDB has the one
/// k of its consensus config (`configSecurityParam cdbTopLevelConfig`,
/// `ChainDB/Impl/Query.hs` L185). The Byron k fixes only the chunk size.
async fn shutdown_keeps_shelley_k(byron_k: Option<u64>) {
    let storage = in_memory();
    let (h, blocks) = chain_with(&storage, byron_k).await;
    graceful_stop(&h).await;
    assert_eq!(
        immutable_tip(&h).await,
        Some(point(blocks[(TIP_BLOCK - K) as usize - 1])),
        "the shutdown flush ends the ImmutableDB exactly Shelley-k (B7) below the tip"
    );
    assert_eq!(
        h.node.chain_db.read().await.security_param_k() as u64,
        h.node.consensus.security_param,
        "the ChainDB runs on consensus's k"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_keeps_shelley_k_with_a_byron_genesis() {
    shutdown_keeps_shelley_k(Some(K)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_keeps_shelley_k_without_a_byron_genesis() {
    shutdown_keeps_shelley_k(None).await;
}

/// The fork-switch rollback bound is consensus's k too, with or without a Byron
/// genesis (`switch_to_fork` passes the ChainDB's k to the VolatileDB).
/// On a running node, every block still volatile: a longer fork rolling back
/// exactly Shelley-k blocks is adopted, and one rolling back Shelley-k + 1 is
/// refused. Each case on its own node, so the first switch cannot move the
/// second's baseline.
async fn rollback_bound_is_shelley_k(byron_k: Option<u64>) {
    let storage = in_memory();

    // k deep: fork off B7, rolls back B8..B10.
    let (mut h, blocks) = chain_with(&storage, byron_k).await;
    let tip_slot = blocks[TIP_BLOCK as usize - 1].0;
    let fork = deliver_fork(
        &mut h,
        &blocks,
        (TIP_BLOCK - K) as usize - 1,
        K + 1,
        tip_slot,
    )
    .await;
    let want = point(*fork.last().unwrap());
    assert_eq!(
        h.chain_db_tip_point().await,
        want,
        "a longer fork Shelley-k deep is adopted"
    );
    assert_eq!(
        h.ledger_tip_point().await,
        want,
        "and the ledger follows it"
    );
    drop(h);

    // k + 1 deep: fork off B6, would roll back B7..B10.
    let (mut h, blocks) = chain_with(&storage, byron_k).await;
    let tip = point(blocks[TIP_BLOCK as usize - 1]);
    deliver_fork(
        &mut h,
        &blocks,
        (TIP_BLOCK - K) as usize - 2,
        K + 3,
        tip.slot().unwrap().0,
    )
    .await;
    assert_eq!(
        h.chain_db_tip_point().await,
        tip,
        "a fork more than Shelley-k deep is never adopted"
    );
    assert_eq!(
        h.ledger_tip_point().await,
        tip,
        "the ledger stays on the chain"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rollback_bound_is_shelley_k_with_a_byron_genesis() {
    rollback_bound_is_shelley_k(Some(K)).await;
}

/// A Byron genesis with another k, larger or smaller, does not start: Haskell has one k,
/// `assert (kByron == kShelley) kByron` (ouroboros-consensus 5.5.0.0 `Cardano/Node.hs`
/// L790-791).
#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_a_byron_k_that_is_not_the_shelley_k() {
    for byron_k in [K + 2, K - 1, K] {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("shelley-genesis.json"),
            super::era_tag_tests::shelley_genesis_json(PV, K),
        )
        .expect("write");
        let config = node_config_with(dir.path(), Some(byron_k));
        let started = try_build_node_with_config(dir.path(), in_memory(), config);
        match started {
            Ok(_) => assert_eq!(byron_k, K, "a different Byron k must be refused"),
            Err(e) => {
                assert_ne!(byron_k, K, "equal k must start: {e:#}");
                let want = format!(
                    "protocolConsts.k is {byron_k} but the Shelley genesis securityParam is {K}"
                );
                assert!(format!("{e:#}").contains(&want), "{e:#}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rollback_bound_is_shelley_k_without_a_byron_genesis() {
    rollback_bound_is_shelley_k(None).await;
}
