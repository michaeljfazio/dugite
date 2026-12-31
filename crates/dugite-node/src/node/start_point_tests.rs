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
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use super::announce_order_tests::{fund, input};
use super::era_tag_tests::{
    build_node, close_node, try_build_node_with_config, Harness, EPOCH_LENGTH,
};
use super::restart_rollback_tests::node_config_with;
use super::start_sequence_tests::with_the_pool;
use super::startup_replay_tests::{copy_crash_image, extend, extend_with_bytes, lsm_storage};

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
        Self::on(Harness::new_with(PV, k, storage.clone()).await, retain).await
    }

    async fn on(mut h: Harness, retain: u64) -> Self {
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
        super::utxo_pairing_tests::flush_store(&self.h.node).await;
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
    let tip = ls.tip.point.clone();
    drop(ls);
    // The caller may start on `dir` again.
    close_node(node).await;
    (tip, store_holds)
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

/// The ledger file of the snapshot at `slot`.
fn ledger_file_at(dir: &std::path::Path, slot: u64) -> std::path::PathBuf {
    ledger_files_at(dir, slot)
        .into_iter()
        .find(|p| p.extension().is_some_and(|e| e == "bin"))
        .expect("the ledger file")
}

/// Whether anything of the snapshot at `slot` is left: its ledger file, the sidecar, or its
/// UTxO store snapshot.
fn anything_left_of(dir: &std::path::Path, slot: u64) -> bool {
    !ledger_files_at(dir, slot).is_empty() || store_snapshot_dir(dir, slot).exists()
}

/// Beside the sidecar of another file a snapshot is damaged. The start deletes it and goes
/// on from the older one, and the pruner, which deletes nothing for damage, does not count
/// on it. (cardano-node: the checksum in `meta` is not that of the state,
/// `ReadSnapshotDataCorruption`, ouroboros-consensus 5.5.0.0 `LedgerDB/V2/LSM.hs` L584-588,
/// and `LedgerDB/API.hs` L636-639 deletes the snapshot.)
async fn a_snapshot_beside_a_foreign_sidecar_is_deleted(storage: dugite_storage::StorageConfig) {
    use dugite_ledger::SnapshotMeta;
    let (c, a, b) = two_deep_snapshots(&storage).await;
    assert_eq!(c.h.node.snapshots_to_keep().await.unwrap().floor, b.0);
    let folder = db(c.h.dir.path());
    let file = ledger_file_at(c.h.dir.path(), b.0);
    let mut foreign = SnapshotMeta::load(&file).expect("sidecar");
    foreign.state_checksum = "a5".repeat(32);
    foreign.write_atomic(&file).expect("write");

    let keep = c.h.node.snapshots_to_keep().await.expect("a start point");
    assert_eq!(keep.floor, a.0);
    super::start_point::prune_snapshots(&folder, Some(&keep), 0);
    assert!(file.exists());
    let crash = c.crash().await;
    relink_latest(crash.path(), b.0);
    let (tip, _) = start(crash.path(), &storage).await;
    assert_eq!(tip, point(a));
    assert!(!anything_left_of(crash.path(), b.0));
    assert!(!db(crash.path())
        .join(super::start_point::LATEST_SNAPSHOT)
        .exists());
    assert!(anything_left_of(crash.path(), a.0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_beside_a_foreign_sidecar_is_deleted_lsm() {
    a_snapshot_beside_a_foreign_sidecar_is_deleted(lsm_storage()).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_beside_a_foreign_sidecar_is_deleted_in_memory() {
    a_snapshot_beside_a_foreign_sidecar_is_deleted(in_memory()).await;
}

/// Whatever the damage to the newest ledger state or its sidecar, the start deletes that
/// snapshot, and its state is the one of a start that never had it. A second start is the
/// same.
async fn a_damaged_newest_snapshot_is_deleted(storage: dugite_storage::StorageConfig) {
    let (c, a, b) = two_deep_snapshots(&storage).await;
    let whole = c.crash().await;
    let copy = || {
        let dir = tempfile::tempdir().expect("tempdir");
        copy_crash_image(whole.path(), dir.path());
        // The copy has broken the link.
        relink_latest(dir.path(), b.0);
        dir
    };
    let state = |dir: std::path::PathBuf| {
        let storage = storage.clone();
        async move {
            let node = build_node(&dir, storage);
            let state = {
                let ls = node.ledger_state.read().await;
                let saved = tempfile::tempdir().expect("tempdir");
                let file = saved.path().join("state.bin");
                ls.save_snapshot(&file).expect("save");
                (ls.tip.point.clone(), std::fs::read(file).expect("read"))
            };
            close_node(node).await;
            state
        }
    };
    let without = copy();
    for file in ledger_files_at(without.path(), b.0) {
        std::fs::remove_file(file).expect("remove");
    }
    let latest = db(without.path()).join(super::start_point::LATEST_SNAPSHOT);
    std::fs::remove_file(&latest).expect("remove");
    let expected = state(without.path().to_path_buf()).await;
    assert_eq!(expected.0, point(a), "control");

    type Damage = fn(&mut Vec<u8>);
    let damages: [(&str, Damage); 8] = [
        ("bin", |f| f.truncate(f.len() / 2)),
        ("bin", |f| f.truncate(20)),
        ("bin", |f| f.clear()),
        ("bin", |f| f.fill(0)),
        ("bin", |f| *f.last_mut().expect("not empty") ^= 1),
        ("bin", |f| f[5] ^= 1),
        ("json", |f| f.truncate(f.len() / 2)),
        ("json", |f| f.fill(0)),
    ];
    for (n, (kind, damage)) in damages.into_iter().enumerate() {
        let dir = copy();
        let file = ledger_files_at(dir.path(), b.0)
            .into_iter()
            .find(|p| p.extension().is_some_and(|e| e == kind))
            .expect("the file");
        let mut bytes = std::fs::read(&file).expect("read");
        damage(&mut bytes);
        // In place: `ledger-snapshot.bin` is the same file.
        std::fs::write(&file, bytes).expect("write");
        for start in 1..=2 {
            let found = state(dir.path().to_path_buf()).await;
            assert_eq!(found.0, expected.0, "damage {n}, start {start}");
            assert!(
                found.1 == expected.1,
                "damage {n}, start {start}: the state"
            );
            assert!(!anything_left_of(dir.path(), b.0), "damage {n}");
            assert!(anything_left_of(dir.path(), a.0), "damage {n}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_newest_snapshot_is_deleted_lsm() {
    a_damaged_newest_snapshot_is_deleted(lsm_storage()).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_newest_snapshot_is_deleted_in_memory() {
    a_damaged_newest_snapshot_is_deleted(in_memory()).await;
}

/// A snapshot in the format of another version is never damaged, whatever its sidecar: it is
/// kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_of_another_version_is_not_damaged() {
    let storage = lsm_storage();
    let (c, a, b) = two_deep_snapshots(&storage).await;
    let whole = c.crash().await;
    for step in [-1i8, 1] {
        for (n, damage) in ["cut", "foreign"].into_iter().enumerate() {
            let crash = tempfile::tempdir().expect("tempdir");
            copy_crash_image(whole.path(), crash.path());
            let file = ledger_file_at(crash.path(), b.0);
            let mut sidecar = dugite_ledger::SnapshotMeta::load(&file).expect("sidecar");
            sidecar.state_checksum = "a5".repeat(32);
            sidecar.write_atomic(&file).expect("write");
            if n == 0 {
                let path = dugite_ledger::SnapshotMeta::sidecar_path(&file);
                std::fs::write(path, "{").expect("write");
            }
            let mut bytes = std::fs::read(&file).expect("read");
            bytes[4] = bytes[4].wrapping_add_signed(step);
            std::fs::write(&file, &bytes).expect("write");
            let (tip, _) = start(crash.path(), &storage).await;
            assert_eq!(tip, point(a), "{damage}");
            assert!(std::fs::read(&file).expect("kept") == bytes, "{damage}");
        }
    }
}

/// A damaged snapshot older than the one the start uses is not looked at, and stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_older_snapshot_stays() {
    let storage = lsm_storage();
    let (c, a, b) = two_deep_snapshots(&storage).await;
    let crash = c.crash().await;
    let sidecar = dugite_ledger::SnapshotMeta::sidecar_path(&ledger_file_at(crash.path(), a.0));
    std::fs::write(&sidecar, "{").expect("write");
    let (tip, _) = start(crash.path(), &storage).await;
    assert_eq!(tip, point(b));
    assert_eq!(ledger_files_at(crash.path(), a.0).len(), 2);
    assert!(store_snapshot_dir(crash.path(), a.0).exists());
}

/// A snapshot without a sidecar was not saved to the end: passed over, and kept.
/// (cardano-node: `MetadataFileDoesNotExist`, ouroboros-consensus 5.5.0.0
/// `LedgerDB/API.hs` L618-620.)
async fn a_snapshot_without_a_sidecar_is_passed_over_and_kept(
    storage: dugite_storage::StorageConfig,
) {
    let (c, a, b) = two_deep_snapshots(&storage).await;
    let crash = c.crash().await;
    let file = ledger_file_at(crash.path(), b.0);
    // As a save that was not finished leaves it: `ledger-snapshot.bin` is linked last.
    let latest = db(crash.path()).join(super::start_point::LATEST_SNAPSHOT);
    for gone in [&file, &latest] {
        std::fs::remove_file(dugite_ledger::SnapshotMeta::sidecar_path(gone)).expect("remove");
    }
    std::fs::remove_file(&latest).expect("remove");
    let before = std::fs::read(&file).expect("read");
    let (tip, _) = start(crash.path(), &storage).await;
    assert_eq!(tip, point(a));
    assert!(std::fs::read(&file).expect("still there") == before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_without_a_sidecar_is_passed_over_and_kept_lsm() {
    a_snapshot_without_a_sidecar_is_passed_over_and_kept(lsm_storage()).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_without_a_sidecar_is_passed_over_and_kept_in_memory() {
    a_snapshot_without_a_sidecar_is_passed_over_and_kept(in_memory()).await;
}

/// Damaged metadata of a UTxO store snapshot stops each start that would use it, deletes
/// nothing, and the message says how to go on from the older snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_store_snapshot_of_the_start_point_stops_every_start() {
    let storage = lsm_storage();
    let (c, a, b) = two_deep_snapshots(&storage).await;
    let crash = c.crash().await;
    relink_latest(crash.path(), b.0);
    let meta = store_snapshot_dir(crash.path(), b.0).join("metadata.bin");
    let mut bytes = std::fs::read(&meta).expect("read");
    bytes[3] ^= 1;
    std::fs::write(&meta, bytes).expect("write");
    for _ in 0..2 {
        let msg = super::era_tag_tests::try_build_node(crash.path(), storage.clone())
            .err()
            .expect("the start stops")
            .to_string();
        assert!(msg.contains(&meta.display().to_string()), "{msg}");
        assert!(msg.contains("checksum mismatch"), "{msg}");
        assert!(msg.contains("`ledger-snapshot.bin`"), "{msg}");
        assert_eq!(ledger_files_at(crash.path(), b.0).len(), 2);
        assert!(meta.exists());
    }
    // What the message says.
    let latest = db(crash.path()).join(super::start_point::LATEST_SNAPSHOT);
    let mut move_away = ledger_files_at(crash.path(), b.0);
    move_away.push(dugite_ledger::SnapshotMeta::sidecar_path(&latest));
    move_away.push(latest);
    for file in move_away {
        std::fs::remove_file(file).expect("move away");
    }
    let (tip, _) = start(crash.path(), &storage).await;
    assert_eq!(tip, point(a));
}

/// With a state that does not decode either, the snapshot is deleted as any other damaged
/// one: cardano-node decodes the state before it opens the tables. One that decodes and
/// only fails its checksum stops the start: there the tables come before the checksum
/// (ouroboros-consensus 5.5.0.0 `LedgerDB/V2/LSM.hs` L567-588).
#[tokio::test(flavor = "multi_thread")]
async fn with_damaged_store_metadata_the_state_decides() {
    let storage = lsm_storage();
    let (c, a, b) = two_deep_snapshots(&storage).await;
    let whole = c.crash().await;
    for (decodes, foreign) in [(false, false), (true, false), (true, true)] {
        let crash = tempfile::tempdir().expect("tempdir");
        copy_crash_image(whole.path(), crash.path());
        let meta = store_snapshot_dir(crash.path(), b.0).join("metadata.bin");
        std::fs::write(&meta, "").expect("write");
        let file = ledger_file_at(crash.path(), b.0);
        let mut bytes = std::fs::read(&file).expect("read");
        if foreign {
            let mut sidecar = dugite_ledger::SnapshotMeta::load(&file).expect("sidecar");
            sidecar.state_checksum = "a5".repeat(32);
            sidecar.write_atomic(&file).expect("write");
        } else if decodes {
            // The checksum in the header, and with it the one in the sidecar.
            bytes[5] ^= 1;
            let mut sidecar = dugite_ledger::SnapshotMeta::load(&file).expect("sidecar");
            let digit = u8::from_str_radix(&sidecar.state_checksum[..2], 16).expect("hex") ^ 1;
            sidecar
                .state_checksum
                .replace_range(..2, &format!("{digit:02x}"));
            sidecar.write_atomic(&file).expect("write");
        } else {
            bytes.truncate(bytes.len() / 2);
        }
        std::fs::write(&file, bytes).expect("write");
        relink_latest(crash.path(), b.0);
        if decodes {
            let stopped = super::era_tag_tests::try_build_node(crash.path(), storage.clone());
            assert!(stopped.is_err());
            assert_eq!(ledger_files_at(crash.path(), b.0).len(), 2);
            assert!(meta.exists());
        } else {
            let (tip, _) = start(crash.path(), &storage).await;
            assert_eq!(tip, point(a));
            assert!(!anything_left_of(crash.path(), b.0));
        }
    }
}

/// Of a snapshot that is not deep enough to start from it stops nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_store_snapshot_above_the_start_point_stops_nothing() {
    let storage = lsm_storage();
    let (mut c, _a, b) = two_deep_snapshots(&storage).await;
    let shallow = c.snapshot().await;
    let crash = c.crash().await;
    let meta = store_snapshot_dir(crash.path(), shallow.0).join("metadata.bin");
    std::fs::write(&meta, "").expect("write");
    let (tip, _) = start(crash.path(), &storage).await;
    assert_eq!(tip, point(b));
    assert_eq!(ledger_files_at(crash.path(), shallow.0).len(), 2);
}

/// An older snapshot, or an unlinked `ledger-snapshot.bin`, that cannot be read does not
/// stop a start that has a good one: it is not opened before its turn comes.
async fn an_unreadable_file_beside_a_good_snapshot_is_no_obstacle(
    storage: dugite_storage::StorageConfig,
) {
    let (c, a, b) = two_deep_snapshots(&storage).await;
    let crash = c.crash().await;
    let older = ledger_files_at(crash.path(), a.0)
        .into_iter()
        .find(|p| p.extension().is_some_and(|e| e == "bin"))
        .expect("control: the ledger file");
    let latest = db(crash.path()).join(super::start_point::LATEST_SNAPSHOT);
    for file in [older, latest] {
        // A folder in its place: reading it fails for every user.
        std::fs::remove_file(&file).expect("remove");
        std::fs::create_dir(&file).expect("mkdir");
        assert!(dugite_ledger::SnapshotMeta::sidecar_path(&file).exists());
        let (tip, _) = start(crash.path(), &storage).await;
        assert_eq!(tip, point(b), "{}", file.display());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_file_beside_a_good_snapshot_is_no_obstacle_lsm() {
    an_unreadable_file_beside_a_good_snapshot_is_no_obstacle(lsm_storage()).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_file_beside_a_good_snapshot_is_no_obstacle_in_memory() {
    an_unreadable_file_beside_a_good_snapshot_is_no_obstacle(in_memory()).await;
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

/// A ledger snapshot that is newer than the end of the store is no start point, and the
/// startup logs why. So no start gives a ledger ahead of its ChainDB, whose missing blocks
/// could only be asked for by headers that nothing can judge. cardano-node passes such a
/// snapshot over too (`InitFailureTooRecent`, ouroboros-consensus 5.5.0.0
/// `LedgerDB/API.hs` L579-612).
#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_ahead_of_the_store_is_passed_over_with_its_reason() {
    use super::start_point::{candidates_and_passed_over, StorePairing};
    let storage = in_memory();
    let mut c = Chain::new(&storage, 2, 2).await;
    c.grow(1, true).await;
    let within = c.snapshot().await;
    c.grow(6, true).await;
    let ahead = c.snapshot().await;
    let crash = c.crash().await;
    std::fs::remove_dir_all(db(crash.path()).join("volatile")).unwrap();
    assert!(
        !ledger_files_at(crash.path(), ahead.0).is_empty(),
        "control"
    );

    let node = build_node(crash.path(), storage.clone());
    let chain_db = node.chain_db.read().await;
    let end = chain_db.get_immutable_tip_point().expect("blocks");
    assert!(
        end.slot().unwrap().0 >= within.0 && end.slot().unwrap().0 < ahead.0,
        "control: the store ends between the two"
    );
    let mut passed = Vec::new();
    let candidates = candidates_and_passed_over(
        &node.database_path,
        &chain_db,
        2,
        &StorePairing::NotNeeded,
        &mut |_| None,
        &mut passed,
    );
    let slots: Vec<_> = candidates.iter().map(|c| c.slot).collect();
    assert_eq!(slots, [within.0]);
    let reasons: Vec<_> = passed.iter().map(|p| (p.slot, p.reason)).collect();
    assert_eq!(
        reasons,
        [(ahead.0, super::start_point::NEWER_THAN_THE_CHAIN)]
    );
    assert_eq!(node.ledger_state.read().await.tip.point, point(within));
}

/// In Genesis mode the chain a start goes on from ends k blocks past the immutable tip, and
/// the ledger starts on that chain, from the snapshot the pruner keeps at or below the
/// immutable tip. The newer snapshot is k blocks below the last stored block, but above that
/// end. A start from it left the ledger ahead of the ChainDB.
async fn a_genesis_mode_start_leaves_no_ledger_ahead(storage: dugite_storage::StorageConfig) {
    const K: u64 = 2;
    let mut c = Chain::new(&storage, K, K).await;
    c.grow(1, true).await;
    let low = c.snapshot().await;
    c.grow(3, true).await;
    c.h.node.volatile_retain_override = Some(1000);
    c.grow(3, false).await;
    let high = c.snapshot().await;
    c.grow(K as usize, false).await;
    let last = c.tip;
    let immutable = c.h.node.chain_db.read().await.get_immutable_tip();
    assert!(
        immutable.point.slot().expect("blocks").0 >= low.0,
        "control: the older snapshot is immutable"
    );
    let crash = c.crash().await;
    for at in [low, high] {
        assert!(!ledger_files_at(crash.path(), at.0).is_empty(), "control");
    }
    let praos = tempfile::tempdir().expect("tempdir");
    copy_crash_image(crash.path(), praos.path());
    assert_eq!(
        start(praos.path(), &storage).await.0,
        point(high),
        "control"
    );

    super::era_tag_tests::build_in_genesis_mode(true);
    let (log, _guard) = super::header_shadow_tests::Log::start();
    let mut node = build_node(crash.path(), storage.clone());
    assert_eq!(node.ledger_state.read().await.tip.point, point(low));
    let end = node.chain_db.read().await.get_tip();
    assert_eq!(end.block_number.0, immutable.block_number.0 + K);
    let logged = log.take();
    assert!(
        logged.contains(super::start_point::ABOVE_THE_GENESIS_CUT),
        "{logged}"
    );
    // By itself the lookup does not know of the cut. Nor does it take the newer one for one
    // that came with too few blocks.
    let mut passed = Vec::new();
    super::start_point::candidates_and_passed_over(
        &node.database_path,
        &*node.chain_db.read().await,
        K,
        &super::start_point::StorePairing::NotNeeded,
        &mut |_| None,
        &mut passed,
    );
    let of_high = passed.iter().find(|p| p.slot == high.0);
    assert_eq!(
        of_high.map(|p| p.reason),
        Some(super::start_point::AFTER_THE_CHAIN)
    );
    let (_shutdown, rx) = tokio::sync::watch::channel(false);
    node.replay_ledger_from_storage(rx.clone()).await;
    node.settle_chain_db_with_ledger(&rx).await;
    assert_eq!(node.ledger_halted(), None);
    assert_eq!(node.ledger_state.read().await.tip.point, end.point);
    let db = node.chain_db.read().await;
    assert_eq!(db.get_tip().point, end.point);
    assert!(db.has_block(&last.1), "the blocks after it stay stored");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_genesis_mode_start_leaves_no_ledger_ahead_lsm() {
    a_genesis_mode_start_leaves_no_ledger_ahead(lsm_storage()).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn a_genesis_mode_start_leaves_no_ledger_ahead_in_memory() {
    a_genesis_mode_start_leaves_no_ledger_ahead(in_memory()).await;
}

/// Whatever left the ledger ahead of the selected chain at the end of a start: the node
/// does not go on. It names both tips, sets the snapshot aside and halts, and the next
/// start takes the older one. With every start going wrong, the last one is a replay from
/// genesis.
async fn a_start_that_ends_off_the_selected_chain_halts_and_the_next_one_goes_further_back(
    storage: dugite_storage::StorageConfig,
) {
    const K: u64 = 2;
    let mut c = Chain::new(&storage, K, 1000).await;
    c.h.node.snapshot_policy.max_snapshots = 100;
    c.grow(1, false).await;
    let low = c.snapshot().await;
    c.grow(3, false).await;
    let high = c.snapshot().await;
    c.grow(K as usize, false).await;
    let end_of_chain = c.tip;
    // Not deep enough to start from.
    let shallow = c.snapshot().await;
    let first = c.crash().await;
    let mut node = build_node(first.path(), storage.clone());
    assert_eq!(node.ledger_state.read().await.tip.point, point(high));
    let (_shutdown, rx) = tokio::sync::watch::channel(false);
    // The replay goes past the shallow one, to the end of the chain.
    node.replay_ledger_from_storage(rx.clone()).await;
    assert_eq!(
        node.ledger_state.read().await.tip.point,
        point(end_of_chain)
    );
    node.settle_chain_db_with_ledger(&rx).await;
    assert_eq!(node.ledger_halted(), None, "control: on the chain");

    let end = {
        let mut db = node.chain_db.write().await;
        assert!(db.truncate_selection_to_depth(3) > 0, "control");
        db.get_tip().point
    };
    assert!(end.slot().unwrap().0 < high.0, "control");
    node.settle_chain_db_with_ledger(&rx).await;
    let why = node.ledger_halted().expect("it halts");
    for part in [
        point(end_of_chain).to_string(),
        end.to_string(),
        format!("from the ledger snapshot at slot {}", high.0),
        "Set aside: ".into(),
        "goes further back by itself".into(),
    ] {
        assert!(why.contains(&part), "no {part} in {why}");
    }
    let files = |slot| ledger_files_at(first.path(), slot);
    assert!(files(high.0).is_empty() && files(shallow.0).is_empty());
    assert!(!files(low.0).is_empty());
    close_node(node).await;

    // The next start, on the same chain. It goes wrong too.
    let node = build_node(first.path(), storage.clone());
    assert_eq!(node.ledger_state.read().await.tip.point, point(low));
    let left = node.chain_db.write().await.truncate_selection_to_depth(1);
    assert!(left > 0, "control");
    node.settle_chain_db_with_ledger(&rx).await;
    assert!(node.ledger_halted().is_some());
    assert!(files(low.0).is_empty());
    close_node(node).await;

    let node = build_node(first.path(), storage.clone());
    assert_eq!(node.ledger_state.read().await.tip.point, Point::Origin);
    node.settle_chain_db_with_ledger(&rx).await;
    assert_eq!(node.ledger_halted(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_ends_off_the_selected_chain_halts_and_the_next_one_goes_further_back_lsm() {
    a_start_that_ends_off_the_selected_chain_halts_and_the_next_one_goes_further_back(lsm_storage()).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_ends_off_the_selected_chain_halts_and_the_next_one_goes_further_back_in_memory(
) {
    a_start_that_ends_off_the_selected_chain_halts_and_the_next_one_goes_further_back(in_memory())
        .await;
}

/// Which snapshots the pruner keeps for the ImmutableDB tip is read from the database:
/// the one at the tip itself, or the newest before it, and the next one.
#[tokio::test(flavor = "multi_thread")]
async fn the_snapshots_kept_at_the_immutable_tip_are_read_from_the_database() {
    let mut c = Chain::new(&in_memory(), 2, 2).await;
    c.h.node.snapshot_policy.max_snapshots = 100;
    let mut slots = vec![c.snapshot().await.0];
    for _ in 0..7 {
        c.grow(1, true).await;
        slots.push(c.snapshot().await.0);
    }
    let tip = c.h.node.chain_db.read().await.get_immutable_tip_point();
    let tip = tip
        .and_then(|p| p.slot())
        .expect("control: blocks are immutable");
    let at = slots
        .binary_search(&tip.0)
        .expect("control: one at the tip");
    assert!(at > 0 && at + 1 < slots.len(), "control: some on each side");
    let older = |keep: Option<super::start_point::Keep>| keep.expect("a start point").older;
    let kept = older(c.h.node.snapshots_to_keep().await);
    assert_eq!(kept[..2], slots[at..at + 2]);

    // Without the one at the tip it is the one before it.
    for file in ledger_files_at(c.h.dir.path(), tip.0) {
        std::fs::remove_file(file).unwrap();
    }
    let kept = older(c.h.node.snapshots_to_keep().await);
    assert_eq!(kept[..2], [slots[at - 1], slots[at + 1]]);
}

/// The start cuts the last chunk of the ImmutableDB at its first block. The snapshots
/// the node has kept while it ran go further back than that, so the ledger is not
/// replayed from genesis.
async fn a_cut_of_the_whole_last_chunk(storage: dugite_storage::StorageConfig) {
    // The Byron genesis sets the chunk size. All blocks are in epoch 0, or the pool's
    // stake would be gone.
    const K: u64 = 2;
    let long_epoch = |genesis: String| {
        let from = format!("\"epochLength\": {EPOCH_LENGTH},");
        assert!(genesis.contains(&from));
        genesis.replace(&from, "\"epochLength\": 100000,")
    };
    let config = |dir: &std::path::Path| node_config_with(dir, Some(K));
    let h = Harness::new_with_config(PV, K, storage.clone(), long_epoch, config).await;
    let mut c = Chain::on(h, K).await;
    let chunk_size = c.h.node.chain_db.read().await.immutable_chunk_slots();
    assert_eq!(chunk_size, 10 * K, "control");
    let mut chain = vec![c.tip];
    let immutable_tip = loop {
        c.grow(1, true).await;
        chain.push(c.tip);
        // The node's own pruner runs with every snapshot.
        if chain.len() % 3 == 0 {
            c.snapshot().await;
        }
        let tip = c.h.node.chain_db.read().await.get_immutable_tip_point();
        let tip = tip.and_then(|p| p.slot()).map_or(0, |slot| slot.0);
        // Far enough into its chunk that every snapshot near the tip is in it.
        if tip > 2 * chunk_size && tip % chunk_size >= chunk_size - 3 {
            break tip;
        }
        assert!(chain.len() < 100, "the ImmutableDB stands at slot {tip}");
    };
    let first = immutable_tip / chunk_size * chunk_size;
    let at = chain.iter().position(|(slot, _)| *slot >= first).unwrap();
    let crash = c.crash().await;
    std::fs::remove_dir_all(db(crash.path()).join("volatile")).unwrap();
    std::fs::remove_file(db(crash.path()).join("immutable/clean")).unwrap();
    let before = damage_stored_block(crash.path(), &chain[at].1, 0);
    assert_eq!(before, None, "control: the first block of its chunk");

    let config = config(crash.path());
    let node = try_build_node_with_config(crash.path(), storage.clone(), config).expect("a start");
    let tip = node.chain_db.read().await.get_immutable_tip_point();
    assert_eq!(tip, Some(point(chain[at - 1])), "the last chunk is gone");
    let start = node.ledger_state.read().await.tip.point.clone();
    let start = start.slot().expect("not from genesis").0;
    assert!(
        start < first && first - start <= 2 * chunk_size,
        "the ledger starts at slot {start}, the chain is cut at {first}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_of_the_whole_last_chunk_leaves_a_start_point_lsm() {
    a_cut_of_the_whole_last_chunk(lsm_storage()).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn a_cut_of_the_whole_last_chunk_leaves_a_start_point_in_memory() {
    a_cut_of_the_whole_last_chunk(in_memory()).await;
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

/// Change a byte of the stored block that is `after` blocks after the one with
/// `hash` in its ImmutableDB chunk. Returns the hash of the last block before it.
fn damage_stored_block(dir: &std::path::Path, hash: &Hash32, after: usize) -> Option<Hash32> {
    let immutable = db(dir).join("immutable");
    for file in std::fs::read_dir(&immutable).unwrap().flatten() {
        let path = file.path();
        if path.extension().is_none_or(|e| e != "secondary") {
            continue;
        }
        let index = std::fs::read(&path).unwrap();
        let entries: Vec<&[u8]> = index.chunks_exact(56).collect();
        let Some(at) = entries
            .iter()
            .position(|e| e[16..48] == hash.as_bytes()[..])
        else {
            continue;
        };
        let damaged = at + after;
        let offset = u64::from_be_bytes(entries[damaged][..8].try_into().unwrap()) as usize;
        let chunk = path.with_extension("chunk");
        let mut data = std::fs::read(&chunk).unwrap();
        data[offset + 100] ^= 1;
        std::fs::write(&chunk, data).unwrap();
        return damaged
            .checked_sub(1)
            .map(|i| Hash32::from_bytes(entries[i][16..48].try_into().unwrap()));
    }
    panic!("control: the block is in the ImmutableDB");
}

/// After a storage failure the start cuts the ImmutableDB at the damage, below
/// the newest snapshot. The ledger starts from the newest snapshot that is still
/// on the chain (with its own UTxO store), and from genesis with a wiped store if
/// there is none. cardano-node: `snapshotTooRecent` and `tryNewestFirst`
/// (ouroboros-consensus 5.5.0.0 `LedgerDB/API.hs`).
async fn a_cut_below_a_snapshot(storage: dugite_storage::StorageConfig) {
    for one_is_left in [true, false] {
        let mut c = Chain::new(&storage, 2, 2).await;
        c.grow(1, true).await;
        // The chain's blocks make no outputs, so each snapshot gets one of its own:
        // it tells which UTxO set the ledger comes back with.
        let holds = |ls: &dugite_ledger::LedgerState| {
            [1, 2].map(|tag| ls.utxo.utxo_set.lookup(&input(tag)).is_some())
        };
        assert_eq!(holds(&*c.h.node.ledger_state.read().await), [false; 2]);
        fund(&c.h, &[1]).await;
        let a = c.snapshot().await;
        c.grow(6, true).await;
        fund(&c.h, &[2]).await;
        let ahead = c.snapshot().await;
        assert_eq!(holds(&*c.h.node.ledger_state.read().await), [true; 2]);
        let crash = c.crash().await;
        // The blocks are no longer in the VolatileDB's log, and there is no marker.
        std::fs::remove_dir_all(db(crash.path()).join("volatile")).unwrap();
        std::fs::remove_file(db(crash.path()).join("immutable/clean")).unwrap();
        for slot in [a.0, ahead.0] {
            assert!(!ledger_files_at(crash.path(), slot).is_empty(), "control");
        }
        let kept = damage_stored_block(crash.path(), &a.1, if one_is_left { 2 } else { 0 });

        // (One node per image: a dropped node's tasks keep the store's lock.)
        let mut images = vec![crash];
        for restart in 1..=2 {
            let node = build_node(images[restart - 1].path(), storage.clone());
            let tip = node.chain_db.read().await.get_immutable_tip_point();
            assert_eq!(
                tip.and_then(|p| p.hash().copied()),
                kept,
                "restart {restart}: the chain ends before the damage"
            );
            let ls = node.ledger_state.read().await;
            let expected = if one_is_left { point(a) } else { Point::Origin };
            assert_eq!(ls.tip.point, expected, "restart {restart}");
            assert_eq!(
                holds(&ls),
                [one_is_left, false],
                "restart {restart}: the UTxO set of the snapshot it starts from"
            );
            if let Some(store) = ls.utxo.utxo_set.store() {
                assert_eq!(store.holds_entries(), one_is_left, "restart {restart}");
            }
            let next = tempfile::tempdir().expect("tempdir");
            copy_crash_image(images[restart - 1].path(), next.path());
            images.push(next);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_below_a_snapshot_starts_from_an_older_one_lsm() {
    a_cut_below_a_snapshot(lsm_storage()).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn a_cut_below_a_snapshot_starts_from_an_older_one_in_memory() {
    a_cut_below_a_snapshot(in_memory()).await;
}

/// Take the block at `position` in the harness chain out of the VolatileDB's log, as a
/// failed append of an older release left it out.
fn drop_from_the_log(dir: &std::path::Path, position: u64) {
    let number = super::era_tag_tests::wire_block_no(position).0;
    let path = db(dir).join("volatile/volatile-wal.bin");
    let log = std::fs::read(&path).unwrap();
    let (mut rest, mut left, mut dropped) = (&log[..], Vec::new(), 0);
    while !rest.is_empty() {
        // An 88-byte header, with the block's number and size, the block, its CRC32.
        let size = u32::from_be_bytes(rest[84..88].try_into().unwrap()) as usize;
        let (entry, after) = rest.split_at(88 + size + 4);
        if entry[12..20] == number.to_be_bytes() {
            dropped += 1;
        } else {
            left.extend_from_slice(entry);
        }
        rest = after;
    }
    assert_eq!(dropped, 1, "control");
    std::fs::write(&path, left).unwrap();
}

/// A ledger snapshot newer than the blocks that are left after a gap in the log is no
/// start point: the node starts from an older one, below the gap. The start keeps the
/// blocks above the gap and does not select them, with an empty ImmutableDB and with a
/// filled one, so the missing block alone brings the node back to the old tip.
async fn a_gap_in_the_log_below_a_snapshot(storage: dugite_storage::StorageConfig) {
    for (retain, gap) in [(1000, true), (4, true), (1000, false), (4, false)] {
        let what = format!("{retain} blocks volatile, gap {gap}");
        let mut c = Chain::new(&storage, 2, retain).await;
        // Blocks 2 to 8; snapshots at 2 and 6.
        let mut blocks = Vec::new();
        for n in 2..=8 {
            let (slot, hash, cbor) = extend_with_bytes(&mut c.h, c.tip.0 + 1, n, c.tip.1).await;
            c.tip = (slot, hash);
            blocks.push((c.tip, cbor));
            c.h.node.run_background_maintenance().await;
            if n == 2 || n == 6 {
                c.snapshot().await;
            }
        }
        let at = |n: usize| point(blocks[n - 2].0);
        let immutable = c.h.node.chain_db.read().await.get_immutable_tip_point();
        assert_eq!(immutable, (retain == 4).then(|| at(4)), "{what}: control");
        let image = c.crash().await;
        for n in [2, 6] {
            let slot = blocks[n - 2].0 .0;
            assert!(!ledger_files_at(image.path(), slot).is_empty(), "control");
        }
        if gap {
            drop_from_the_log(image.path(), 5);
        }

        let copy = tempfile::tempdir().unwrap();
        copy_crash_image(image.path(), copy.path());
        let from = start(copy.path(), &storage).await.0;
        assert_eq!(from, at(if gap { 2 } else { 6 }), "{what}: the start point");

        let mut h = super::write_failure_tests::started_on(image, storage.clone()).await;
        let tip = at(if gap { 4 } else { 8 });
        assert_eq!(h.chain_db_tip_point().await, tip, "{what}");
        assert_eq!(h.ledger_tip_point().await, tip, "{what}");
        for ((_, hash), _) in &blocks[4..] {
            let stored = h.node.chain_db.read().await.has_block(hash);
            assert!(stored, "{what}: the start keeps blocks 6 to 8");
        }
        for (i, (_, cbor)) in blocks[3..].iter().enumerate() {
            h.deliver(cbor).await;
            if i == 0 {
                // Block 5 closes the gap to blocks 6 to 8.
                assert_eq!(h.chain_db_tip_point().await, at(8), "{what}: after block 5");
            }
        }
        assert_eq!(h.chain_db_tip_point().await, at(8), "{what}");
        assert_eq!(h.ledger_tip_point().await, at(8), "{what}");
        assert_eq!(h.node.ledger_halted(), None, "{what}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gap_in_the_log_below_a_snapshot_starts_from_an_older_one_lsm() {
    a_gap_in_the_log_below_a_snapshot(lsm_storage()).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn a_gap_in_the_log_below_a_snapshot_starts_from_an_older_one_in_memory() {
    a_gap_in_the_log_below_a_snapshot(in_memory()).await;
}

/// Replays from the chunk files and from the ChainDB with a liveness threshold of
/// 1 s; `step` runs for each block with its source, on the thread that replays.
/// Returns the sources of the blocks, and whether the node was alive at the end.
async fn replay_with(
    step: impl Fn(&'static str, &crate::metrics::NodeMetrics) + Send + Sync + 'static,
) -> (Vec<&'static str>, bool) {
    let mut c = Chain::new(&in_memory(), 2, 2).await;
    c.grow(2, true).await;
    c.snapshot().await;
    c.grow(6, true).await;
    let end = point(c.tip);
    let crash = c.crash().await;
    let mut node = build_node(crash.path(), in_memory());
    let metrics = node.metrics.clone();
    metrics.liveness_threshold_secs.store(1, Relaxed);
    metrics.record_progress();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (sources, watched) = (seen.clone(), metrics.clone());
    let (_tx, rx) = tokio::sync::watch::channel(false);
    super::sync::REPLAY_STEP_FOR_TEST
        .scope(
            Arc::new(move |source| {
                sources.lock().unwrap().push(source);
                step(source, &watched);
            }),
            node.replay_ledger_from_storage(rx),
        )
        .await;
    let alive = metrics.is_alive();
    assert_eq!(node.ledger_state.read().await.tip.point, end, "control");
    assert!(
        metrics.last_block_received_iso().is_none(),
        "a replayed block is not a received one"
    );
    let seen = seen.lock().unwrap().clone();
    for source in ["chunks", "ChainDB"] {
        assert!(seen.contains(&source), "control: {source} in {seen:?}");
    }
    (seen, alive)
}

/// `/live` stays 200 through a replay that takes several times the threshold.
#[tokio::test(flavor = "multi_thread")]
async fn a_replay_longer_than_the_threshold_is_alive() {
    const STEP: Duration = Duration::from_millis(800);
    let (steps, alive) = replay_with(|source, metrics| {
        std::thread::sleep(STEP);
        assert!(metrics.is_alive(), "{source}");
    })
    .await;
    assert!(alive);
    assert!(
        STEP * steps.len() as u32 > Duration::from_secs(4),
        "control"
    );
}

/// A replay that is stuck, in either source, turns `/live` to 503; it is alive
/// again once it goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_stuck_replay_is_not_alive() {
    for stuck_in in ["chunks", "ChainDB"] {
        let turned = Arc::new(AtomicBool::new(false));
        let turn = turned.clone();
        let (_, alive) = replay_with(move |source, metrics| {
            if source == stuck_in && !turn.load(Relaxed) {
                let since = Instant::now();
                while metrics.is_alive() {
                    assert!(since.elapsed() < Duration::from_secs(30), "{source}");
                    std::thread::sleep(Duration::from_millis(20));
                }
                turn.store(true, Relaxed);
            }
        })
        .await;
        assert!(turned.load(Relaxed), "control: {stuck_in}");
        assert!(alive, "{stuck_in}: it went on");
    }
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
    )
    .expect("readable");
    assert_eq!(
        label,
        Some(dugite_ledger::state::utxo_snapshot_label(&point(c.tip)))
    );
}

/// The database of a node killed after `blocks` blocks, before its first snapshot,
/// most of them in the ImmutableDB.
async fn killed_before_the_first_snapshot(
    storage: &dugite_storage::StorageConfig,
) -> (tempfile::TempDir, Point, Point) {
    // The pool is in the genesis: the next start knows only what the genesis and the blocks
    // give it, and it checks the headers of the volatile blocks against that.
    let h = Harness::new_with_genesis(PV, 2, storage.clone(), with_the_pool).await;
    let mut c = Chain::on(h, 2).await;
    c.grow(7, true).await;
    let (immutable, tip) = {
        let db = c.h.node.chain_db.read().await;
        (db.get_immutable_tip_point(), db.get_tip().point)
    };
    let crash = c.crash().await;
    assert!(
        super::start_point::ledger_snapshot_files(&db(crash.path())).is_empty(),
        "control: no snapshot"
    );
    (crash, immutable.expect("control: immutable blocks"), tip)
}

/// A first sync that is killed before its first snapshot: the next start replays the
/// stored blocks from genesis and says why. If that replay is killed too, the start
/// after it goes on from the replay's newest snapshot, not from genesis again.
async fn a_killed_genesis_replay_goes_on_from_its_snapshot(chunks: bool) {
    let _serial = super::forge_clock_tests::one_log_test_at_a_time().await;
    let storage = lsm_storage();
    let (crash, immutable, chain_tip) = killed_before_the_first_snapshot(&storage).await;
    let (logs, guard) = super::forge_clock_tests::capture_logs();
    let mut node = build_node(crash.path(), storage.clone());
    drop(guard);
    assert_eq!(node.ledger_state.read().await.tip.point, Point::Origin);
    let warned = logs.lines_with("from genesis over the stored blocks");
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(
        warned[0].contains("there is no ledger snapshot that this version can use"),
        "{warned:?}"
    );

    // What a kill right after the first, and right after the third, snapshot leaves.
    let kills = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
    let after_save: std::sync::Arc<dyn Fn(u64) + Send + Sync> = {
        let (kills, live) = (kills.clone(), crash.path().to_path_buf());
        std::sync::Arc::new(move |slot| {
            let image = tempfile::tempdir().expect("tempdir");
            super::utxo_pairing_tests::copy_image(&live, image.path());
            kills.lock().push((slot, image));
        })
    };
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    super::sync::AFTER_REPLAY_SNAPSHOT_FOR_TEST
        .scope(after_save, async {
            if chunks {
                node.replay_from_chunk_files(&db(crash.path()).join("immutable"), stopped)
                    .await;
            } else {
                let tip = node.chain_db.read().await.get_tip();
                node.replay_from_lsm(tip, stopped).await;
            }
        })
        .await;
    assert_eq!(node.ledger_halted(), None);
    // The chunks hold the ImmutableDB alone; the ChainDB has the volatile blocks too.
    let end = if chunks { &immutable } else { &chain_tip };
    assert_eq!(&node.ledger_state.read().await.tip.point, end);
    drop(node);

    let kills = std::mem::take(&mut *kills.lock());
    assert!(kills.len() >= 4, "control: {} snapshots", kills.len());
    assert_eq!(
        Some(kills.last().unwrap().0),
        immutable.slot().map(|s| s.0),
        "one after every immutable block, none after a volatile one"
    );
    for n in [0, 2] {
        let (slot, image) = &kills[n];
        let node = build_node(image.path(), storage.clone());
        let start = node.ledger_state.read().await.tip.point.clone();
        assert_eq!(start.slot(), Some(SlotNo(*slot)), "kill {n}: the snapshot");
        assert!(super::utxo_pairing_tests::store_paired(&node).await);
        let kept = super::start_point::ledger_snapshot_files(&db(image.path()));
        assert_eq!(kept.len(), (n + 1).min(2), "kill {n}: the newest two");
        assert_eq!(node.chain_db.read().await.get_tip().point, chain_tip);
        // And it ends where an uninterrupted replay of the ImmutableDB ends.
        let (_stop, stopped) = tokio::sync::watch::channel(false);
        node.replay_from_chunk_files(&db(image.path()).join("immutable"), stopped)
            .await;
        assert_eq!(node.ledger_halted(), None);
        assert_eq!(node.ledger_state.read().await.tip.point, immutable);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_killed_genesis_replay_of_the_chunks_goes_on_from_its_snapshot() {
    a_killed_genesis_replay_goes_on_from_its_snapshot(true).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn a_killed_genesis_replay_of_the_chain_db_goes_on_from_its_snapshot() {
    a_killed_genesis_replay_goes_on_from_its_snapshot(false).await;
}

/// The database of a chain over five epochs, all but its last blocks in the
/// ImmutableDB and no ledger snapshot: a genesis fund registers its account and a pool
/// and delegates to it, and is spent into two accounts later on. The replay applies the
/// ImmutableDB without the header checks, so no block needs to be a leader's.
async fn killed_over_five_epochs(storage: &dugite_storage::StorageConfig) -> tempfile::TempDir {
    use super::forge_sequence_tests::{cred, other_key, pool_registration};
    use dugite_primitives::address::{Address, BaseAddress};
    use dugite_primitives::network::NetworkId;
    use dugite_primitives::transaction::{Certificate, Transaction, TransactionInput};
    use dugite_primitives::value::Lovelace;

    const FUND: u64 = 9_000_000_000_000;
    let sk = super::mempool_capacity_tests::sk();
    let address = |stake: &_| {
        Address::Base(BaseAddress {
            network: NetworkId::Testnet,
            payment: cred(&sk),
            stake: cred(stake),
        })
    };
    let fund = hex::encode(address(&sk).to_bytes());
    let mut h = Harness::new_with_genesis(PV, 2, storage.clone(), |g| {
        let funded = g.replace(
            r#""initialFunds": {}"#,
            &format!(r#""initialFunds": {{ "{fund}": {FUND} }}"#),
        );
        assert_ne!(funded, g, "control: the fund is in the genesis");
        funded
    })
    .await;
    let tx = |input: TransactionInput, outputs: &[(Address, u64)], certificates| {
        let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
        tx.era = Era::Conway;
        tx.body.inputs = vec![input];
        tx.body.outputs = outputs
            .iter()
            .map(|(address, coin)| {
                let mut out = super::utxo_pairing_tests::out(&sk, *coin);
                out.address = address.clone();
                out
            })
            .collect();
        tx.body.fee = Lovelace(1_000_000);
        tx.body.certificates = certificates;
        let raw = dugite_serialization::encode_transaction_body(&tx.body);
        tx.hash = dugite_primitives::hash::blake2b_256(&raw);
        tx.raw_body_cbor = Some(raw);
        tx
    };
    let genesis_utxo = super::utxo_pairing_tests::sorted_utxo(&h.node).await;
    assert_eq!(genesis_utxo.len(), 1, "control: the genesis fund");
    let register = |key| Certificate::ConwayStakeRegistration {
        credential: cred(key),
        deposit: Lovelace(2_000_000),
    };
    let delegate = |key| Certificate::StakeDelegation {
        credential: cred(key),
        pool_hash: other_key().verification_key().hash(),
    };
    let left = FUND - 505_000_000;
    let first = tx(
        genesis_utxo[0].0.clone(),
        &[(address(&sk), left)],
        vec![
            register(&sk),
            register(&other_key()),
            pool_registration(&other_key(), 0x77),
            delegate(&sk),
            delegate(&other_key()),
        ],
    );
    let split = tx(
        TransactionInput {
            transaction_id: first.hash,
            index: 0,
        },
        &[
            (address(&sk), left / 3),
            (address(&other_key()), left - left / 3 - 1_000_000),
        ],
        vec![],
    );
    let mut parent = Hash32::ZERO;
    for position in 1..=16u64 {
        let txs = match position {
            2 => vec![first.clone()],
            9 => vec![split.clone()],
            _ => vec![],
        };
        let slot = position * 30;
        let cbor = super::body_binding_tests::forge_with(&mut h, slot, position, parent, txs).await;
        let b = h.decode(&cbor).expect("decodes");
        let mut db = h.node.chain_db.write().await;
        db.add_block(*b.hash(), b.slot(), b.block_number(), parent, cbor)
            .expect("store");
        parent = *b.hash();
    }
    super::utxo_pairing_tests::flush_store(&h.node).await;
    {
        let mut db = h.node.chain_db.write().await;
        assert!(
            db.shown()
                .flush_to_immutable_batch_retain(2, u64::MAX)
                .unwrap()
                >= 12
        );
        db.persist().expect("persist");
        db.sync_volatile_wal().expect("sync");
    }
    let crash = tempfile::tempdir().expect("tempdir");
    copy_crash_image(h.dir.path(), crash.path());
    crash
}

/// Everything a ledger snapshot holds, as its file has it, and the sorted UTxO set.
async fn whole_state(node: &super::Node) -> (Vec<u8>, String) {
    let utxo = super::utxo_pairing_tests::sorted_utxo(node).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("state.bin");
    let ls = node.ledger_state.read().await.clone_without_utxos();
    ls.save_snapshot(&file).expect("write");
    (std::fs::read(&file).expect("read"), format!("{utxo:?}"))
}

/// A snapshot saved in the middle of a replay, with the address index off and the
/// replay's last stake rebuild still to come, is as good as any: from every one of
/// them, over four epoch boundaries, the replay ends in the state, byte for byte, of one
/// that was never interrupted.
#[tokio::test(flavor = "multi_thread")]
async fn a_replay_from_any_of_its_snapshots_ends_in_the_same_state() {
    let storage = lsm_storage();
    let crash = killed_over_five_epochs(&storage).await;
    let replayed = |dir: std::path::PathBuf| {
        let storage = storage.clone();
        async move {
            let node = build_node(&dir, storage);
            let (_stop, stopped) = tokio::sync::watch::channel(false);
            node.replay_from_chunk_files(&db(&dir).join("immutable"), stopped)
                .await;
            assert_eq!(node.ledger_halted(), None);
            node
        }
    };
    let copy = |from: &std::path::Path| {
        let image = tempfile::tempdir().expect("tempdir");
        super::utxo_pairing_tests::copy_image(from, image.path());
        image
    };

    let uninterrupted = copy(crash.path());
    let node = replayed(uninterrupted.path().to_path_buf()).await;
    {
        let ls = node.ledger_state.read().await;
        assert!(ls.epoch.0 >= 4, "control: epoch {}", ls.epoch.0);
        for snap in [&ls.epochs.snapshots.mark, &ls.epochs.snapshots.go] {
            let snap = snap.as_ref().expect("control: a snapshot");
            assert!(snap.pool_stake.values().any(|s| s.0 > 0), "control: stake");
        }
        assert_eq!(ls.certs.delegations.len(), 2, "control: delegations");
    }
    let expected = whole_state(&node).await;
    drop(node);

    let kills = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
    let after_save: std::sync::Arc<dyn Fn(u64) + Send + Sync> = {
        let (kills, live) = (kills.clone(), crash.path().to_path_buf());
        std::sync::Arc::new(move |slot| {
            let image = tempfile::tempdir().expect("tempdir");
            super::utxo_pairing_tests::copy_image(&live, image.path());
            kills.lock().push((slot, image));
        })
    };
    let node = super::sync::AFTER_REPLAY_SNAPSHOT_FOR_TEST
        .scope(after_save, replayed(crash.path().to_path_buf()))
        .await;
    assert!(
        whole_state(&node).await == expected,
        "saving does not change the state"
    );
    drop(node);
    let kills = std::mem::take(&mut *kills.lock());
    assert!(kills.len() >= 12, "control: {} snapshots", kills.len());
    for (slot, image) in &kills {
        let start = start(copy(image.path()).path(), &storage).await.0;
        assert_eq!(start.slot(), Some(SlotNo(*slot)), "control: from there");
        let node = replayed(image.path().to_path_buf()).await;
        assert!(
            whole_state(&node).await == expected,
            "from the snapshot at slot {slot}"
        );
    }
}

/// A stop in the middle of a replay ends it at that block, with one snapshot there, and
/// the next start goes on from it to the state of a replay that was never stopped.
async fn a_stop_during_the_replay_saves_what_it_did(chunks: bool, stop_after: usize) {
    let storage = lsm_storage();
    let crash = killed_over_five_epochs(&storage).await;
    let immutable = |dir: &std::path::Path| db(dir).join("immutable");
    let whole = tempfile::tempdir().expect("tempdir");
    super::utxo_pairing_tests::copy_image(crash.path(), whole.path());
    let node = build_node(whole.path(), storage.clone());
    let (_stop, go_on) = tokio::sync::watch::channel(false);
    node.replay_from_chunk_files(&immutable(whole.path()), go_on.clone())
        .await;
    let expected = whole_state(&node).await;
    drop(node);

    let mut node = build_node(crash.path(), storage.clone());
    assert_eq!(node.ledger_state.read().await.tip.point, Point::Origin);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let steps = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let step: std::sync::Arc<dyn Fn(&'static str) + Send + Sync> = {
        let steps = steps.clone();
        // The chunk replay calls this before it applies the block, the other after.
        let last = if chunks { stop_after } else { stop_after - 1 };
        std::sync::Arc::new(move |_| {
            if steps.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == last {
                stop.send(true).expect("the replay listens");
            }
        })
    };
    super::sync::REPLAY_STEP_FOR_TEST
        .scope(step, async {
            if chunks {
                // With what follows the chunk replay at a start.
                node.replay_ledger_from_storage(stopped).await;
            } else {
                let tip = node.chain_db.read().await.get_tip();
                node.replay_from_lsm(tip, stopped).await;
            }
        })
        .await;
    assert_eq!(node.ledger_halted(), None);
    let at = node.ledger_state.read().await.tip.point.clone();
    // `killed_over_five_epochs` has a block every 30 slots.
    assert_eq!(at.slot(), Some(SlotNo(stop_after as u64 * 30)));
    close_node(node).await;
    let saved: Vec<_> = super::start_point::ledger_snapshot_files(&db(crash.path()))
        .iter()
        .map(|f| f.slot)
        .collect();
    assert_eq!(saved, [at.slot().map(|s| s.0)]);

    let node = build_node(crash.path(), storage.clone());
    assert_eq!(node.ledger_state.read().await.tip.point, at, "from there");
    node.replay_from_chunk_files(&immutable(crash.path()), go_on)
        .await;
    assert!(whole_state(&node).await == expected, "the same state");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_during_the_replay_of_the_chunks_saves_what_it_did() {
    a_stop_during_the_replay_saves_what_it_did(true, 5).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_during_the_replay_of_the_chain_db_saves_what_it_did() {
    a_stop_during_the_replay_saves_what_it_did(false, 5).await;
}

/// The fourth block, at slot 120, is the first of epoch 1: the epoch's work was done just
/// before the stop, and the stake rebuild that the replay owes is still to come.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_at_the_first_block_of_an_epoch_saves_what_it_did() {
    const { assert!(3 * 30 / EPOCH_LENGTH == 0 && 4 * 30 / EPOCH_LENGTH == 1) };
    a_stop_during_the_replay_saves_what_it_did(true, 4).await;
    a_stop_during_the_replay_saves_what_it_did(false, 4).await;
}

/// A stop among the blocks of the VolatileDB saves nothing: such a snapshot is within k
/// blocks of the tip and no start point. The next start replays to the tip of the chain.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_during_the_replay_of_the_volatile_blocks_saves_nothing() {
    let storage = lsm_storage();
    let (crash, immutable, chain_tip) = killed_before_the_first_snapshot(&storage).await;
    let mut node = build_node(crash.path(), storage.clone());
    assert_eq!(node.ledger_state.read().await.tip.point, Point::Origin);
    let (tip, last_immutable) = {
        let db = node.chain_db.read().await;
        (db.get_tip(), db.get_immutable_tip().block_number.0)
    };
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let steps = std::sync::atomic::AtomicU64::new(0);
    // Called after each block. The chain's first block has number 0, so call n (from 0)
    // is for the block with number n: stop at the first one after the ImmutableDB.
    let step: std::sync::Arc<dyn Fn(&'static str) + Send + Sync> = std::sync::Arc::new(move |_| {
        if steps.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == last_immutable + 1 {
            stop.send(true).expect("the replay listens");
        }
    });
    super::sync::REPLAY_STEP_FOR_TEST
        .scope(step, node.replay_from_lsm(tip, stopped))
        .await;
    assert_eq!(node.ledger_halted(), None);
    let at = node.ledger_state.read().await.tip.point.slot();
    assert!(
        immutable.slot() < at && at < chain_tip.slot(),
        "control: stopped among the volatile blocks, at {at:?}, after {immutable} and \
         before {chain_tip}"
    );
    close_node(node).await;
    let saved = super::start_point::ledger_snapshot_files(&db(crash.path()));
    assert!(saved.is_empty(), "{saved:?}");

    let mut node = build_node(crash.path(), storage);
    let (_stop, go_on) = tokio::sync::watch::channel(false);
    node.replay_ledger_from_storage(go_on).await;
    assert_eq!(node.ledger_halted(), None);
    assert_eq!(node.ledger_state.read().await.tip.point, chain_tip);
}

/// Without the seam no snapshot is due in a replay this short.
#[tokio::test(flavor = "multi_thread")]
async fn a_short_replay_saves_no_snapshot_on_the_way() {
    let (crash, _, _) = killed_before_the_first_snapshot(&lsm_storage()).await;
    let node = build_node(crash.path(), lsm_storage());
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    node.replay_from_chunk_files(&db(crash.path()).join("immutable"), stopped)
        .await;
    let files = super::start_point::ledger_snapshot_files(&db(crash.path()));
    assert_eq!(files.len(), 1, "the one at its end: {files:?}");
}

/// A replay from genesis is killed after it has saved snapshots, and a ledger
/// snapshot from before it, newer than all of them, is still on disk without its
/// store snapshot. The next start takes the replay's newest pair, not the old
/// snapshot, and ends in the state of a replay that was never interrupted. So does
/// a start after a kill between the two files of a save.
#[tokio::test(flavor = "multi_thread")]
async fn a_killed_replay_goes_on_from_its_own_snapshot_beside_an_old_one() {
    let storage = lsm_storage();
    let crash = killed_over_five_epochs(&storage).await;
    let replayed = |dir: std::path::PathBuf| {
        let storage = storage.clone();
        async move {
            let node = build_node(&dir, storage);
            let start = node.ledger_state.read().await.tip.point.clone();
            let (_stop, stopped) = tokio::sync::watch::channel(false);
            node.replay_from_chunk_files(&db(&dir).join("immutable"), stopped)
                .await;
            assert_eq!(node.ledger_halted(), None);
            (start, node)
        }
    };
    let whole = tempfile::tempdir().expect("tempdir");
    super::utxo_pairing_tests::copy_image(crash.path(), whole.path());
    let (_, node) = replayed(whole.path().to_path_buf()).await;
    let expected = whole_state(&node).await;
    let end = node.ledger_state.read().await.tip.point.clone();
    drop(node);
    let end = end.slot().expect("control: not genesis").0;
    let old = ledger_files_at(whole.path(), end);
    assert_eq!(old.len(), 2, "control: the ledger file and its sidecar");

    let kills = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
    let after_save: std::sync::Arc<dyn Fn(u64) + Send + Sync> = {
        let (kills, live) = (kills.clone(), crash.path().to_path_buf());
        std::sync::Arc::new(move |slot| {
            let image = tempfile::tempdir().expect("tempdir");
            super::utxo_pairing_tests::copy_image(&live, image.path());
            kills.lock().push((slot, image));
        })
    };
    let (start, node) = super::sync::AFTER_REPLAY_SNAPSHOT_FOR_TEST
        .scope(after_save, replayed(crash.path().to_path_buf()))
        .await;
    assert_eq!(start, Point::Origin, "control: from genesis");
    drop(node);
    let mut kills = std::mem::take(&mut *kills.lock());
    kills.retain(|(slot, _)| *slot < end);
    assert!(kills.len() >= 5, "control: {} kills", kills.len());

    for n in [0, 4] {
        for ledger_file_written in [true, false] {
            let (slot, image) = &kills[n];
            let dir = tempfile::tempdir().expect("tempdir");
            super::utxo_pairing_tests::copy_image(image.path(), dir.path());
            for file in &old {
                let to = db(dir.path()).join(file.file_name().unwrap());
                std::fs::copy(file, to).expect("copy");
            }
            relink_latest(dir.path(), end);
            if !ledger_file_written {
                for file in ledger_files_at(dir.path(), *slot) {
                    std::fs::remove_file(file).expect("remove");
                }
            }
            let (start, node) = replayed(dir.path().to_path_buf()).await;
            let want = match (ledger_file_written, n) {
                (true, _) => Some(*slot),
                (false, 0) => None,
                (false, _) => Some(kills[n - 1].0),
            };
            assert_eq!(start.slot().map(|s| s.0), want, "kill {n}");
            assert!(
                whole_state(&node).await == expected,
                "kill {n}, ledger file written: {ledger_file_written}"
            );
        }
    }
}
