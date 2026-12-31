//! A block that cannot be written to either database stops the node. It is not
//! invalid, nobody is blamed, nothing follows it, and the next start goes on.
//!
//! The file system refuses the log's rewrite here: a directory stands where the
//! new log would be written, and the next append rewrites the log first.
//! `write_failure_tests` of dugite-storage injects a failing append. For the
//! ImmutableDB a directory stands where its first index file would be.
use std::path::{Path, PathBuf};
use std::time::Duration;

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::TransactionInput;

use super::empty_topology_tests::{counted_clock, with_hang_guard};
use super::era_tag_tests::{build_node, Harness};
use super::startup_replay_tests::{extend, output_to, signed_spend, spender};
use super::utxo_pairing_tests::copy_image;

const PV: u64 = 10;
const K: u64 = 10;
/// The number of the last block before the failure.
const LAST: u64 = 1 + K;

/// The ledger snapshot is at the first block, k deep, so that a start takes it.
async fn node_with_blocks() -> (Harness, (u64, Hash32)) {
    let mut h = Harness::new_with(PV, K, Default::default()).await;
    let mut tip = h.bootstrap(Era::Conway, PV).await;
    h.node.save_ledger_snapshot().await;
    for block_no in 2..=LAST {
        tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
    }
    (h, tip)
}

/// From here on the next write of the log fails.
async fn refuse_the_log(h: &Harness) {
    let blocker = blocker(h.dir.path());
    std::fs::create_dir(blocker).expect("mkdir");
    let mut db = h.node.chain_db.write().await;
    db.set_volatile_wal_compaction_slack(0);
}

fn blocker(dir: &Path) -> PathBuf {
    dir.join("db").join("volatile").join("volatile-wal.tmp")
}

fn point(at: (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(at.0), at.1)
}

fn ledger_snapshots(h: &Harness) -> Vec<(PathBuf, Vec<u8>)> {
    super::start_point::ledger_snapshot_files(&h.dir.path().join("db"))
        .into_iter()
        .map(|s| (s.path.clone(), std::fs::read(&s.path).expect("snapshot")))
        .collect()
}

/// Nothing changed but the halt, and nothing is saved after it.
async fn assert_stopped_at(h: &mut Harness, tip: (u64, Hash32)) {
    assert_eq!(h.ledger_tip_point().await, point(tip));
    assert_eq!(h.chain_db_tip_point().await, point(tip));
    let handle = h.node.chain_sel_handle.as_ref().expect("chain sel");
    assert!(handle.invalid_cache.write().await.is_empty(), "no verdict");
    assert!(h.peer_rx.try_recv().is_err(), "no peer is blamed");
    let reason = h.node.ledger_halted().expect("the node is told to stop");
    let start = "storage failure: the VolatileDB log ";
    assert!(reason.starts_with(start), "{reason}");
    assert!(reason.contains("cannot be rewritten: "), "{reason}");
    let before = ledger_snapshots(h);
    assert_eq!(before.len(), 1, "control: the one saved before");
    h.node.save_ledger_snapshot().await;
    assert!(ledger_snapshots(h) == before, "no snapshot after it");
}

/// The same database started again, once the cause is gone.
async fn restarted(h: Harness) -> Harness {
    let image = tempfile::tempdir().expect("tempdir");
    copy_image(h.dir.path(), image.path());
    std::fs::remove_dir(blocker(image.path())).expect("rmdir");
    drop(h);
    started_on(image, Default::default()).await
}

/// A node that has started on the database in `image`, its ledger replayed.
pub(super) async fn started_on(
    image: tempfile::TempDir,
    storage: dugite_storage::StorageConfig,
) -> Harness {
    let node = build_node(image.path(), storage);
    started(node, image).await
}

/// `node`, built on the database in `image`, with its ledger replayed.
pub(super) async fn started(mut node: super::Node, image: tempfile::TempDir) -> Harness {
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    node.fetched_blocks_rx = Some(rx);
    let (peer_tx, peer_rx) = tokio::sync::mpsc::channel(16);
    node.peer_failure_tx = Some(peer_tx);
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    node.replay_ledger_from_storage(stopped).await;
    assert_eq!(node.ledger_halted(), None);
    node.show_applied_chain(super::visible_chain::Step::Settled)
        .await;
    Harness {
        node,
        creds: super::era_tag_tests::pool_credentials().0,
        tx,
        peer_rx,
        dir: image,
    }
}

/// A fetched block that extends the chain. Before the fix the failed write was a
/// warning and the block was applied, though the next start did not have it.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetched_block_that_cannot_be_stored_stops_the_node() {
    let (mut h, tip) = node_with_blocks().await;
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, tip.0 + 1, tip.0 + 40, LAST + 1, tip.1)
        .await;
    refuse_the_log(&h).await;
    let block = h.deliver(&cbor).await;
    assert_stopped_at(&mut h, tip).await;
    assert!(!h.node.chain_db.read().await.has_block(block.hash()));

    let mut h = restarted(h).await;
    assert_eq!(h.ledger_tip_point().await, point(tip));
    h.deliver(&cbor).await;
    let new = point((slot, *block.hash()));
    assert_eq!(h.ledger_tip_point().await, new, "follows the chain again");
    assert_eq!(h.chain_db_tip_point().await, new);
}

/// The block that would have switched the chain to a longer fork.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_switch_whose_block_cannot_be_stored_stops_the_node() {
    let (mut h, a) = node_with_blocks().await;
    let x = extend(&mut h, a.0 + 1, LAST + 1, a.1).await;
    // More than the 5-slot Conway window after X: it cannot win a tiebreak.
    let (p_slot, p_cbor) = h
        .honest_leader_block(Era::Conway, PV, x.0 + 6, x.0 + 30, LAST + 1, a.1)
        .await;
    let p = h.deliver(&p_cbor).await;
    assert_eq!(h.ledger_tip_point().await, point(x), "P is a side fork");
    let (e_slot, e_cbor) = h
        .honest_leader_block(
            Era::Conway,
            PV,
            p_slot + 1,
            p_slot + 20,
            LAST + 2,
            *p.hash(),
        )
        .await;
    refuse_the_log(&h).await;
    let e = h.deliver(&e_cbor).await;
    assert_stopped_at(&mut h, x).await;

    let mut h = restarted(h).await;
    assert_eq!(h.ledger_tip_point().await, point(x));
    h.deliver(&e_cbor).await;
    let new = point((e_slot, *e.hash()));
    assert_eq!(h.ledger_tip_point().await, new, "the switch happens now");
    assert_eq!(h.chain_db_tip_point().await, new);
}

/// A block the node forged: not announced or counted, and its transactions stay
/// in the mempool.
#[tokio::test(flavor = "multi_thread")]
async fn a_forged_block_that_cannot_be_stored_stops_the_node() {
    let (mut h, tip) = node_with_blocks().await;
    h.enable_forging().await;
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x5e; 32]),
        index: 0,
    };
    {
        let mut ls = h.node.ledger_state.write().await;
        let output = output_to(&spender(), 10_000_000);
        ls.utxo.utxo_set.insert(input.clone(), output);
    }
    let tx = signed_spend(&spender(), input, 10_000_000);
    let id = tx.hash;
    h.node.mempool.add_tx(id, tx, 200).expect("pooled");
    let (blocks, mut announced) = tokio::sync::broadcast::channel(16);
    h.node.block_announcement_tx = Some(blocks);
    refuse_the_log(&h).await;
    let mut slot = tip.0;
    while h.node.ledger_halted().is_none() {
        slot += 1;
        assert!(slot < tip.0 + 80, "the pool leads a slot");
        h.node.try_forge_block_at(SlotNo(slot)).await;
    }
    assert_stopped_at(&mut h, tip).await;
    let forged = &h.node.metrics.blocks_forged;
    assert_eq!(forged.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert!(h.node.mempool.contains(&id), "no transaction is blamed");
    assert!(announced.try_recv().is_err(), "not announced");

    let mut h = restarted(h).await;
    h.enable_forging().await;
    let new = h.forge_first_block_in(slot, slot + 80).await;
    assert!(new.is_some(), "it forges again");
}

/// The copy of the blocks deeper than k to the ImmutableDB. Before the fix it was
/// tried again for ever, with a warning, while the VolatileDB grew.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_copy_to_the_immutable_db_stops_the_node() {
    std::env::set_var("DUGITE_VOLATILE_RETAIN", "2");
    let mut h = Harness::new_with(PV, 2, Default::default()).await;
    let mut blocks = vec![h.bootstrap(Era::Conway, PV).await];
    let index = |dir: &Path| dir.join("db").join("immutable").join("00000.secondary");
    std::fs::create_dir(index(h.dir.path())).expect("mkdir");
    while h.node.ledger_halted().is_none() {
        let (slot, hash) = blocks[blocks.len() - 1];
        assert!(blocks.len() < 20, "nothing was copied");
        let block_no = blocks.len() as u64 + 1;
        blocks.push(extend(&mut h, slot + 1, block_no, hash).await);
        h.node.run_background_maintenance().await;
    }
    let reason = h.node.ledger_halted().expect("halted");
    let start = "storage failure: the ImmutableDB ";
    assert!(reason.starts_with(start), "{reason}");
    let tip = point(blocks[blocks.len() - 1]);
    {
        let db = h.node.chain_db.read().await;
        assert_eq!(db.get_immutable_tip_point(), None);
        assert_eq!(db.volatile_block_count(), blocks.len());
    }
    h.node.flush_chain_db_for_shutdown().await;
    assert_eq!(h.node.ledger_halted(), Some(reason), "the first is kept");

    let image = tempfile::tempdir().expect("tempdir");
    copy_image(h.dir.path(), image.path());
    drop(h);
    std::fs::remove_dir(index(image.path())).expect("rmdir");
    let node = build_node(image.path(), Default::default());
    let mut db = node.chain_db.write().await;
    assert_eq!(db.get_tip().point, tip);
    for (_, hash) in &blocks {
        assert!(db.has_block(hash));
    }
    assert!(db.shown().flush_to_immutable().expect("copies now") > 0);
}

/// Outside the block paths, here a rewrite of the log, `run` returns the reason.
#[test]
fn a_failed_rewrite_ends_the_run_with_the_reason() {
    with_hang_guard("a_failed_rewrite_ends_the_run", || async {
        let (mut h, (tip, _)) = node_with_blocks().await;
        let path = h.dir.path().join("topology.json");
        std::fs::write(&path, r#"{ "localRoots": [], "publicRoots": [] }"#).unwrap();
        h.node.topology = crate::topology::Topology::load(&path).unwrap();
        h.node.topology_path = path;
        let (clock, _) = counted_clock(&h, tip + 1, 1_000_000).await;
        h.node.slot_clock_now_for_test = Some(clock);
        refuse_the_log(&h).await;
        let db = h.node.chain_db.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            db.write().await.compact_volatile_wal();
        });
        let stopped = tokio::time::timeout(Duration::from_secs(60), h.node.run()).await;
        let e = stopped.expect("the node goes on").expect_err("an error");
        let e = e.to_string();
        assert!(e.contains("storage failure: the VolatileDB log "), "{e}");
    });
}

/// The reason names the cause and its remedy, and the first one is kept.
#[tokio::test(flavor = "multi_thread")]
async fn the_reason_names_what_to_do() {
    let failure = |os_error: i32| dugite_storage::WriteFailure {
        database: "VolatileDB log",
        operation: "appended to",
        path: "db/volatile/volatile-wal.bin".into(),
        reason: "refused".into(),
        kind: std::io::Error::from_raw_os_error(os_error).kind(),
        os_error: Some(os_error),
    };
    for (errno, advice) in [
        (libc::ENOSPC, "free some space"),
        (libc::EDQUOT, "free some space"),
        (libc::EMFILE, "LimitNOFILE="),
        (libc::EIO, "Check the disk"),
    ] {
        let h = Harness::new(PV).await;
        super::halt_for_write_failure(&h.node.ledger_halt, &failure(errno));
        let first = h.node.ledger_halted().expect("halted");
        let start = "storage failure: the VolatileDB log db/volatile/volatile-wal.bin cannot \
                     be appended to: refused. ";
        assert!(first.starts_with(start), "{first}");
        assert!(first.contains(advice), "{first}");
        h.node.halt_ledger("something else.", "Wait.");
        assert_eq!(h.node.ledger_halted(), Some(first));
    }
}

/// A block that the ImmutableDB does not take is no matter of the disk, and a restart
/// does not help.
#[tokio::test]
async fn a_refused_block_halts_with_what_helps() {
    let h = Harness::new(PV).await;
    let cause = dugite_storage::StopCause::Refused("the next block has no place".into());
    super::halt_for_stop(&h.node.ledger_halt, &cause);
    let reason = h.node.ledger_halted().expect("halted");
    let start = "storage failure: the next block has no place. The disk is not the reason";
    assert!(reason.starts_with(start), "{reason}");
    assert!(reason.contains("dugite-node mithril-import"), "{reason}");
}

/// A panic of a task nobody waits for, while it changes the ChainDB: the node halts
/// for the half-made change, and nothing is flushed at the shutdown.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_cut_off_by_a_panic_stops_the_node() {
    let (h, tip) = node_with_blocks().await;
    h.node.halt_on_storage_failure().await;
    let db = h.node.chain_db.clone();
    let task = tokio::spawn(async move {
        let _db = db.write().await;
        panic!("test: while it changes the ChainDB");
    });
    assert!(task.await.is_err());
    let halted = async {
        while h.node.ledger_halted().is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let halted = tokio::time::timeout(Duration::from_secs(30), halted).await;
    halted.expect("the node goes on");
    let reason = h.node.ledger_halted().unwrap();
    assert!(reason.contains("cut off by a panic"), "{reason}");
    h.node.flush_chain_db_for_shutdown().await;
    assert!(!h.dir.path().join("db/immutable/clean").exists());

    let image = tempfile::tempdir().expect("tempdir");
    copy_image(h.dir.path(), image.path());
    drop(h);
    let node = build_node(image.path(), Default::default());
    assert_eq!(node.chain_db.read().await.get_tip().point, point(tip));
}
