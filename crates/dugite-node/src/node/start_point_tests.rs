//! Which ledger snapshot a restart starts from.
//!
//! A start point is a snapshot whose tip is on the selected chain and final
//! enough that no rollback the node must serve goes below it: k blocks below
//! the ChainDB tip (`Depth::KDeep`), or failing that on the ImmutableDB
//! (`Depth::Immutable`). With the LSM backend it must also have its UTxO
//! store snapshot, saved at the same tip. With no start point the node
//! starts from genesis and wipes the store. The startup replay then
//! validates the whole volatile suffix, which rebuilds the rollback window.
//!
//! Every assertion reads the ledger right after `Node::new`, before any
//! replay, so it pins the choice of start point itself.
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use super::era_tag_tests::{build_node, Harness};
use super::startup_replay_tests::{copy_crash_image, extend, lsm_storage};

const PV: u64 = 10;

fn in_memory() -> dugite_storage::StorageConfig {
    let mut s = dugite_storage::StorageConfig::default();
    s.utxo.backend = dugite_storage::UtxoBackend::InMemory;
    s
}

fn point(t: (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(t.0), t.1)
}

struct Chain {
    h: Harness,
    tip: (u64, Hash32),
    block_no: u64,
}

impl Chain {
    /// A chain whose node keeps `retain` blocks volatile (at least k), set on
    /// the node itself: `DUGITE_VOLATILE_RETAIN` is shared by every test
    /// thread of the process.
    async fn new(storage: &dugite_storage::StorageConfig, k: u64, retain: u64) -> Self {
        let mut h = Harness::new_with(PV, k, storage.clone()).await;
        h.node.volatile_retain_override = Some(retain);
        let tip = h.bootstrap(Era::Conway, PV).await;
        Chain {
            h,
            tip,
            block_no: 1,
        }
    }

    /// `n` more blocks; with `finalise`, a maintenance pass after each, which
    /// moves all but `DUGITE_VOLATILE_RETAIN` blocks to the ImmutableDB.
    async fn grow(&mut self, n: usize, finalise: bool) {
        for _ in 0..n {
            self.block_no += 1;
            self.tip = extend(&mut self.h, self.tip.0 + 1, self.block_no, self.tip.1).await;
            if finalise {
                self.h.node.run_background_maintenance().await;
            }
        }
    }

    async fn snapshot(&mut self) -> (u64, Hash32) {
        self.h.node.save_ledger_snapshot().await;
        self.tip
    }

    /// The database as a crash leaves it, in a directory of its own.
    async fn crash(self) -> tempfile::TempDir {
        {
            let mut db = self.h.node.chain_db.write().await;
            db.persist().expect("persist");
            db.sync_volatile_wal().expect("sync");
        }
        let crash = tempfile::tempdir().expect("tempdir");
        copy_crash_image(self.h.dir.path(), crash.path());
        drop(self.h);
        crash
    }
}

/// The ledger tip a node opened on `dir` starts from, and whether its UTxO
/// store (if any) holds entries.
async fn start(dir: &std::path::Path, storage: &dugite_storage::StorageConfig) -> (Point, bool) {
    let node = build_node(dir, storage.clone());
    let ls = node.ledger_state.read().await;
    let store_holds = ls
        .utxo
        .utxo_set
        .store()
        .is_some_and(|store| store.holds_entries());
    (ls.tip.point.clone(), store_holds)
}

fn db(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("db")
}

/// The ledger snapshot file (and its sidecar) of the snapshot at `slot`.
fn ledger_files_at(dir: &std::path::Path, slot: u64) -> Vec<std::path::PathBuf> {
    let suffix = format!("-slot{slot}.bin");
    let mut out: Vec<_> = std::fs::read_dir(db(dir))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            name.starts_with("ledger-snapshot-epoch")
                && (name.ends_with(&suffix) || name.ends_with(&format!("{suffix}.meta.json")))
        })
        .collect();
    out.sort();
    out
}

/// Point `ledger-snapshot.bin` at the ledger file of the snapshot at `slot`,
/// as it was before a later save relinked it.
fn relink_latest(dir: &std::path::Path, slot: u64) {
    let latest = db(dir).join(super::start_point::LATEST_SNAPSHOT);
    let file = ledger_files_at(dir, slot)
        .into_iter()
        .find(|p| p.extension().is_some_and(|e| e == "bin"))
        .expect("control: the ledger file");
    std::fs::remove_file(&latest).unwrap();
    std::fs::hard_link(&file, &latest).unwrap();
}

fn store_snapshot_dir(dir: &std::path::Path, slot: u64) -> std::path::PathBuf {
    db(dir)
        .join("utxo-store")
        .join("snapshots")
        .join(dugite_ledger::state::utxo_store_snapshot_name(slot))
}

/// Two snapshots, `a` older than `b`, both k (2) deep, all blocks still in
/// the VolatileDB (the ImmutableDB is empty, the #1057 case: only a k-deep
/// snapshot may start).
async fn two_deep_snapshots(
    storage: &dugite_storage::StorageConfig,
) -> (Chain, (u64, Hash32), (u64, Hash32)) {
    let mut c = Chain::new(storage, 2, 1000).await;
    c.grow(1, false).await;
    let a = c.snapshot().await;
    c.grow(1, false).await;
    let b = c.snapshot().await;
    c.grow(2, false).await;
    assert!(
        c.h.node
            .chain_db
            .read()
            .await
            .get_immutable_tip_point()
            .is_none(),
        "control: an empty ImmutableDB"
    );
    (c, a, b)
}

async fn newest_k_deep_snapshot_is_the_start_point(storage: dugite_storage::StorageConfig) {
    let (mut c, _a, b) = two_deep_snapshots(&storage).await;
    // A newer snapshot at the tip: on the selected chain, but not final.
    let shallow = c.snapshot().await;
    assert_ne!(shallow, b);
    let crash = c.crash().await;
    assert!(
        !ledger_files_at(crash.path(), shallow.0).is_empty(),
        "control"
    );
    let (tip, _) = start(crash.path(), &storage).await;
    assert_eq!(tip, point(b), "the newest k-deep snapshot, not the tip one");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_newest_k_deep_snapshot_is_the_start_point_lsm() {
    newest_k_deep_snapshot_is_the_start_point(lsm_storage()).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn the_newest_k_deep_snapshot_is_the_start_point_in_memory() {
    newest_k_deep_snapshot_is_the_start_point(in_memory()).await;
}

/// The newer snapshot that is not k deep is passed over with a reason the
/// startup logs, and the k-deep one is not.
#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_that_is_not_k_deep_is_passed_over_with_its_reason() {
    use super::start_point::{candidates_and_passed_over, not_a_start_point, Depth, StorePairing};
    let (mut c, _a, b) = two_deep_snapshots(&in_memory()).await;
    let shallow = c.snapshot().await;
    let db = c.h.node.chain_db.read().await;
    let mut passed = Vec::new();
    let all = candidates_and_passed_over(
        &c.h.node.database_path,
        &db,
        2,
        &StorePairing::NotNeeded,
        &mut |_| None,
        &mut passed,
    );
    assert!(passed.is_empty(), "every file is a candidate: {passed:?}");
    let depth_of = |slot: u64| {
        all.iter()
            .find(|c| c.slot == slot)
            .expect("candidate")
            .depth
    };
    assert_eq!(depth_of(shallow.0), Depth::Shallow);
    assert_eq!(depth_of(b.0), Depth::KDeep);
    let reason = not_a_start_point(Depth::Shallow, true).expect("passed over");
    assert!(reason.contains("fewer than k blocks"), "{reason}");
    assert_eq!(not_a_start_point(Depth::KDeep, true), None);
    assert!(not_a_start_point(Depth::Immutable, true).is_some());
    assert_eq!(not_a_start_point(Depth::Immutable, false), None);
}

/// The pruner keeps a snapshot at or below the ImmutableDB tip. Which ones are is read
/// from the database: the one at the tip itself is, the next one is not.
#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_up_to_the_immutable_tip_is_known_as_immutable() {
    let mut c = Chain::new(&in_memory(), 2, 2).await;
    c.h.node.snapshot_policy.max_snapshots = 100;
    let mut slots = vec![c.snapshot().await.0];
    for _ in 0..7 {
        c.grow(1, true).await;
        slots.push(c.snapshot().await.0);
    }
    let db = c.h.node.chain_db.read().await;
    let tip = db.get_immutable_tip_point().and_then(|p| p.slot());
    let tip = tip.expect("control: blocks are immutable").0;
    let mut found: Vec<(u64, bool)> = super::start_point::candidates(
        &c.h.node.database_path,
        &db,
        2,
        &super::start_point::StorePairing::NotNeeded,
        &mut |_| None,
    )
    .into_iter()
    .map(|c| (c.slot, c.immutable))
    .collect();
    found.sort_unstable();
    found.dedup();
    let expected: Vec<(u64, bool)> = slots.iter().map(|&s| (s, s <= tip)).collect();
    assert_eq!(found, expected);
    let at = slots.binary_search(&tip).expect("control: one at the tip");
    assert!(at > 0 && at + 1 < slots.len(), "control: some on each side");
}

/// The VolatileDB is short of k blocks above the ImmutableDB tip (after a
/// Mithril import, or with the VolatileDB lost), so no snapshot can be k
/// deep: the newest one on the ImmutableDB is the start point. The node
/// keeps at least k blocks volatile (`DUGITE_VOLATILE_RETAIN` is raised to
/// k), so this is the only way a snapshot is on the ImmutableDB without
/// being k deep.
async fn an_immutable_snapshot_is_the_fallback(storage: dugite_storage::StorageConfig) {
    let mut c = Chain::new(&storage, 2, 2).await;
    c.grow(1, true).await;
    let a = c.snapshot().await;
    while c
        .h
        .node
        .chain_db
        .read()
        .await
        .get_volatile_block_meta(&a.1)
        .is_some()
    {
        assert!(
            c.block_no < 20,
            "the snapshot's block never left the VolatileDB"
        );
        c.grow(1, true).await;
    }
    // A newer snapshot, on blocks that are lost below.
    let lost = c.snapshot().await;
    let crash = c.crash().await;
    std::fs::remove_dir_all(db(crash.path()).join("volatile")).unwrap();
    assert!(!ledger_files_at(crash.path(), lost.0).is_empty(), "control");
    let (tip, _) = start(crash.path(), &storage).await;
    assert_eq!(tip, point(a), "the snapshot on the ImmutableDB");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_immutable_snapshot_is_the_fallback_start_point_lsm() {
    an_immutable_snapshot_is_the_fallback(lsm_storage()).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn an_immutable_snapshot_is_the_fallback_start_point_in_memory() {
    an_immutable_snapshot_is_the_fallback(in_memory()).await;
}

/// Only snapshots that are neither k deep nor on the ImmutableDB: the node
/// starts from genesis, and wipes the store.
async fn no_start_point_starts_from_genesis(storage: dugite_storage::StorageConfig) {
    let mut c = Chain::new(&storage, 2, 1000).await;
    c.grow(1, false).await;
    let s1 = c.snapshot().await;
    c.grow(1, false).await;
    let s2 = c.snapshot().await;
    let crash = c.crash().await;
    assert!(!ledger_files_at(crash.path(), s1.0).is_empty(), "control");
    assert!(!ledger_files_at(crash.path(), s2.0).is_empty(), "control");
    let (tip, store_holds) = start(crash.path(), &storage).await;
    assert_eq!(tip, Point::Origin, "the ledger starts from genesis");
    assert!(!store_holds, "the UTxO store is wiped");
}

#[tokio::test(flavor = "multi_thread")]
async fn with_no_start_point_the_node_starts_from_genesis_lsm() {
    no_start_point_starts_from_genesis(lsm_storage()).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn with_no_start_point_the_node_starts_from_genesis_in_memory() {
    no_start_point_starts_from_genesis(in_memory()).await;
}

/// After a start from a k-deep snapshot with an empty ImmutableDB (the
/// #1057 regime, replayed as deltas), a reorg k blocks deep is served in
/// memory: nothing halts and the ledger follows the fork.
async fn a_reorg_within_k_after_a_k_deep_start(storage: dugite_storage::StorageConfig) {
    let (c, _a, b) = two_deep_snapshots(&storage).await;
    let fork_block_no = c.block_no - 2;
    let crash = c.crash().await;
    // (One node per image: a dropped node's tasks keep the store's lock.)
    let node = build_node(crash.path(), storage.clone());
    assert_eq!(
        node.ledger_state.read().await.tip.point,
        point(b),
        "control: the k-deep start"
    );
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let (peer_tx, peer_rx) = tokio::sync::mpsc::channel(16);
    let mut h = Harness {
        node,
        creds: super::era_tag_tests::pool_credentials().0,
        tx,
        peer_rx,
        dir: crash,
    };
    h.node.fetched_blocks_rx = Some(rx);
    h.node.peer_failure_tx = Some(peer_tx);
    let (_stx, srx) = tokio::sync::watch::channel(false);
    h.node.replay_ledger_from_storage(srx).await;
    let chain_tip = h.chain_db_tip_point().await;
    assert_eq!(
        h.ledger_tip_point().await,
        chain_tip,
        "the replay reaches the tip"
    );
    // Three blocks off `b`, which orphan the two above it.
    let mut prev = b.1;
    let mut slot = chain_tip.slot().unwrap().0;
    let mut fork_tip = b;
    for i in 1..=3 {
        let (s, cbor) = h
            .honest_leader_block(
                Era::Conway,
                PV,
                slot + 1,
                slot + 200,
                fork_block_no + i,
                prev,
            )
            .await;
        let blk = h.deliver(&cbor).await;
        prev = *blk.hash();
        slot = s;
        fork_tip = (s, prev);
    }
    assert!(
        h.node.ledger_halted().is_none(),
        "a reorg within k halted the ledger"
    );
    assert_eq!(
        h.chain_db_tip_point().await,
        point(fork_tip),
        "the fork is selected"
    );
    assert_eq!(
        h.ledger_tip_point().await,
        point(fork_tip),
        "and the ledger follows it"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reorg_within_k_after_a_k_deep_start_is_served_lsm() {
    a_reorg_within_k_after_a_k_deep_start(lsm_storage()).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn a_reorg_within_k_after_a_k_deep_start_is_served_in_memory() {
    a_reorg_within_k_after_a_k_deep_start(in_memory()).await;
}

/// A snapshot on a fork the node has since switched away from. By block
/// number it is k deep, and its file names a slot below the tip; neither
/// matters, since its tip is not on the selected chain. The older canonical
/// snapshot is the start point.
async fn a_dead_fork_snapshot_is_never_the_start_point(storage: dugite_storage::StorageConfig) {
    let mut c = Chain::new(&storage, 2, 1000).await;
    c.grow(1, false).await;
    let a = c.snapshot().await;
    c.grow(2, false).await;
    let (fork_from, fork_block_no) = (c.tip, c.block_no);
    c.grow(1, false).await;
    let dead = c.snapshot().await;
    // A longer fork off the block below the snapshot.
    let mut prev = fork_from.1;
    let mut slot = dead.0;
    let mut fork_tip = fork_from;
    for i in 1..=4 {
        let (s, cbor) =
            c.h.honest_leader_block(
                Era::Conway,
                PV,
                slot + 1,
                slot + 200,
                fork_block_no + i,
                prev,
            )
            .await;
        let b = c.h.deliver(&cbor).await;
        prev = *b.hash();
        slot = s;
        fork_tip = (s, prev);
    }
    {
        let chain = c.h.node.chain_db.read().await;
        assert_eq!(
            chain.get_tip().point,
            point(fork_tip),
            "control: the fork is selected"
        );
        assert_eq!(
            chain.canonical_point_slot(&dead.1).unwrap(),
            None,
            "control: the snapshot is on the dead fork"
        );
        assert!(
            chain.get_tip().block_number.0 - (fork_block_no + 1) >= 2,
            "control: by block number the dead snapshot is k deep"
        );
    }
    assert_eq!(
        c.h.ledger_tip_point().await,
        point(fork_tip),
        "control: the ledger switched"
    );
    let crash = c.crash().await;
    assert!(!ledger_files_at(crash.path(), dead.0).is_empty(), "control");
    let (tip, _) = start(crash.path(), &storage).await;
    assert_eq!(tip, point(a), "the canonical snapshot, not the dead fork's");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dead_fork_snapshot_is_never_the_start_point_lsm() {
    a_dead_fork_snapshot_is_never_the_start_point(lsm_storage()).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_fork_snapshot_is_never_the_start_point_in_memory() {
    a_dead_fork_snapshot_is_never_the_start_point(in_memory()).await;
}

// ── Crash points in the save and the prune ─────────────────────────────────
//
// A save writes the UTxO store snapshot (built under `<name>.staging`, then
// renamed), then the ledger file, then the `ledger-snapshot.bin` link. A
// prune removes a ledger file before its store snapshot. A crash may stop
// either at any step: each image below is one of those, and none may start
// the node from a ledger without its UTxO set.

/// Crash after the store snapshot, before the ledger file.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_snapshot_without_its_ledger_file_is_not_a_start_point() {
    let storage = lsm_storage();
    let (c, a, b) = two_deep_snapshots(&storage).await;
    let crash = c.crash().await;
    relink_latest(crash.path(), a.0);
    let files = ledger_files_at(crash.path(), b.0);
    assert!(!files.is_empty(), "control");
    for f in files {
        std::fs::remove_file(f).unwrap();
    }
    assert!(store_snapshot_dir(crash.path(), b.0).exists(), "control");
    let (tip, _) = start(crash.path(), &storage).await;
    assert_eq!(tip, point(a), "the older pair");
}

/// Crash in the middle of the store snapshot: only its staging directory
/// exists. (The ledger file is kept here too, the worst case: in a real
/// save it is not written yet.)
#[tokio::test(flavor = "multi_thread")]
async fn a_staging_store_snapshot_is_not_a_start_point() {
    let storage = lsm_storage();
    let (c, a, b) = two_deep_snapshots(&storage).await;
    let crash = c.crash().await;
    let complete = store_snapshot_dir(crash.path(), b.0);
    let staging = complete.with_file_name(format!(
        "{}{}",
        dugite_ledger::state::utxo_store_snapshot_name(b.0),
        dugite_ledger::state::UTXO_SNAPSHOT_STAGING_SUFFIX
    ));
    std::fs::rename(&complete, &staging).unwrap();
    let (tip, _) = start(crash.path(), &storage).await;
    assert_eq!(tip, point(a), "the older pair");
}

/// A ledger file whose store snapshot is gone (a prune that removed the
/// store snapshot first, or lost storage): not a start point.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_file_without_its_store_snapshot_is_not_a_start_point() {
    let storage = lsm_storage();
    let (c, a, b) = two_deep_snapshots(&storage).await;
    let crash = c.crash().await;
    std::fs::remove_dir_all(store_snapshot_dir(crash.path(), b.0)).unwrap();
    assert!(!ledger_files_at(crash.path(), b.0).is_empty(), "control");
    let (tip, _) = start(crash.path(), &storage).await;
    assert_eq!(tip, point(a), "the older pair");
}

/// Crash after the ledger file, before `ledger-snapshot.bin` is relinked:
/// the link names the older snapshot, and the newer one still starts.
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_latest_link_does_not_hide_the_newer_start_point() {
    let storage = lsm_storage();
    let (c, a, b) = two_deep_snapshots(&storage).await;
    let crash = c.crash().await;
    relink_latest(crash.path(), a.0);
    let (tip, _) = start(crash.path(), &storage).await;
    assert_eq!(tip, point(b), "the newer pair");
}

/// Both halves of every pair gone but the oldest's store snapshot, and the
/// newest's ledger file: no pair is left, so the node starts from genesis
/// rather than from a ledger without its UTxO set.
#[tokio::test(flavor = "multi_thread")]
async fn with_no_complete_pair_the_node_starts_from_genesis() {
    let storage = lsm_storage();
    let (c, a, b) = two_deep_snapshots(&storage).await;
    let crash = c.crash().await;
    for f in ledger_files_at(crash.path(), a.0) {
        std::fs::remove_file(f).unwrap();
    }
    std::fs::remove_dir_all(store_snapshot_dir(crash.path(), b.0)).unwrap();
    let (tip, store_holds) = start(crash.path(), &storage).await;
    assert_eq!(tip, Point::Origin);
    assert!(!store_holds, "the UTxO store is wiped");
}

/// A store snapshot named for a ledger file's slot but labelled with another
/// tip (a fork at the same slot): not that file's pair, so not a start point.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_snapshot_labelled_with_another_tip_is_not_a_pair() {
    let storage = lsm_storage();
    let (c, a, b) = two_deep_snapshots(&storage).await;
    let crash = c.crash().await;
    {
        let mut store =
            dugite_ledger::utxo_store::UtxoStore::open(db(crash.path()).join("utxo-store"))
                .expect("open store");
        let name = dugite_ledger::state::utxo_store_snapshot_name(b.0);
        let other = Point::Specific(SlotNo(b.0), Hash32::from_bytes([0x5e; 32]));
        store
            .save_snapshot_labeled(&name, &dugite_ledger::state::utxo_snapshot_label(&other))
            .expect("relabel");
    }
    let (tip, _) = start(crash.path(), &storage).await;
    assert_eq!(tip, point(a), "the older pair, not the mislabelled one");
}

/// A `ledger-snapshot.bin` linked to no epoch file (written by an import,
/// `snapshot-convert` or an earlier build) is named by its tip and becomes a
/// candidate: here it is the newest start point.
#[tokio::test(flavor = "multi_thread")]
async fn a_standalone_latest_snapshot_is_a_start_point() {
    let storage = lsm_storage();
    let (c, _a, b) = two_deep_snapshots(&storage).await;
    let crash = c.crash().await;
    let files = ledger_files_at(crash.path(), b.0);
    assert!(!files.is_empty(), "control");
    for f in files {
        std::fs::remove_file(f).unwrap();
    }
    assert!(
        db(crash.path())
            .join(super::start_point::LATEST_SNAPSHOT)
            .exists(),
        "control: the latest file still holds b"
    );
    let (tip, _) = start(crash.path(), &storage).await;
    assert_eq!(tip, point(b), "the standalone latest snapshot");
    assert!(
        !ledger_files_at(crash.path(), b.0).is_empty(),
        "it is named by its tip"
    );
}

/// An in-memory snapshot started under the LSM backend carries its whole
/// UTxO set: the store on disk is rebuilt from it, not merged into, so an
/// entry only the store held is gone.
#[tokio::test(flavor = "multi_thread")]
async fn an_in_memory_snapshot_under_lsm_replaces_the_store() {
    let storage = in_memory();
    let mut c = Chain::new(&storage, 2, 1000).await;
    let sk = super::utxo_pairing_tests::key();
    let kept = dugite_primitives::transaction::TransactionInput {
        transaction_id: Hash32::from_bytes([0x61; 32]),
        index: 0,
    };
    c.h.node
        .ledger_state
        .write()
        .await
        .utxo
        .utxo_set
        .insert(kept.clone(), super::utxo_pairing_tests::out(&sk, 5_000_000));
    c.grow(1, false).await;
    let a = c.snapshot().await;
    c.grow(2, false).await;
    let crash = c.crash().await;
    let junk = dugite_primitives::transaction::TransactionInput {
        transaction_id: Hash32::from_bytes([0x62; 32]),
        index: 0,
    };
    {
        let mut store =
            dugite_ledger::utxo_store::UtxoStore::open(db(crash.path()).join("utxo-store"))
                .expect("open store");
        store.insert(junk.clone(), super::utxo_pairing_tests::out(&sk, 7_000_000));
        store.flush().expect("flush");
    }
    let node = build_node(crash.path(), lsm_storage());
    let ls = node.ledger_state.read().await;
    assert_eq!(ls.tip.point, point(a), "control: the in-memory snapshot");
    assert!(ls.utxo.utxo_set.store().is_some(), "control: on the store");
    assert!(ls.utxo.utxo_set.contains(&kept), "the snapshot's UTxO set");
    assert!(
        !ls.utxo.utxo_set.contains(&junk),
        "the store's own entry is gone"
    );
}

/// The replay paths' save (`save_snapshot_files`) writes the store snapshot
/// that pairs the ledger file, labelled with its tip.
#[tokio::test(flavor = "multi_thread")]
async fn the_replay_save_writes_the_paired_store_snapshot() {
    let storage = lsm_storage();
    let mut c = Chain::new(&storage, 2, 1000).await;
    c.grow(1, false).await;
    let database_path = c.h.node.database_path.clone();
    {
        let mut ls = c.h.node.ledger_state.write().await;
        super::epoch::save_snapshot_files(&mut ls, &database_path).expect("save");
    }
    let label = dugite_ledger::state::utxo_store_snapshot_label(
        &database_path.join("utxo-store"),
        &dugite_ledger::state::utxo_store_snapshot_name(c.tip.0),
    );
    assert_eq!(
        label,
        Some(dugite_ledger::state::utxo_snapshot_label(&point(c.tip)))
    );
}

/// A store written before labels, with an empty ImmutableDB (#1057): even
/// the released any-depth rule is held to k deep there, so a shallow
/// snapshot does not start the node.
#[tokio::test(flavor = "multi_thread")]
async fn an_unlabelled_store_with_an_empty_immutable_db_needs_k_deep() {
    let storage = lsm_storage();
    let mut c = Chain::new(&storage, 2, 1000).await;
    c.grow(1, false).await;
    let s = c.snapshot().await;
    let crash = c.crash().await;
    {
        let mut store =
            dugite_ledger::utxo_store::UtxoStore::open(db(crash.path()).join("utxo-store"))
                .expect("open store");
        store
            .delete_snapshot(&dugite_ledger::state::utxo_store_snapshot_name(s.0))
            .expect("delete");
        store.save_snapshot("ledger").expect("legacy save");
        assert!(!store.has_labelled_snapshot(), "control: a pre-label store");
    }
    assert!(!ledger_files_at(crash.path(), s.0).is_empty(), "control");
    let (tip, _) = start(crash.path(), &storage).await;
    assert_eq!(tip, Point::Origin, "the shallow snapshot is not used");
}
