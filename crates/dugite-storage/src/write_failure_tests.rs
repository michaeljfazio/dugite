//! A write of the VolatileDB or the ImmutableDB that fails is not a verdict on the
//! block, is the last write, and leaves files the next start reads whole.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use dugite_consensus::SelectView;
use dugite_primitives::block::Point;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};

use crate::chain_db::{ChainDB, ChainDBError, SharedChainDb};
use crate::chain_sel_queue::{AddBlockResult, ChainSelHandle};
use crate::praos_fixtures::{numbered_at, Fixture};
use crate::stop::StopCause;
use crate::volatile_db::{Durability, VolatileDB};
use crate::write_failure::fault::{self, Step};
use crate::write_failure::WriteFailure;

fn h(n: u8) -> Hash32 {
    Hash32::from_bytes([n; 32])
}

fn open(dir: &Path) -> VolatileDB {
    VolatileDB::open(dir, Durability::NoImmutableStore).unwrap()
}

fn store(db: &mut VolatileDB, n: u8) -> Result<bool, StopCause> {
    let (slot, prev) = (u64::from(n), h(n - 1));
    db.store_block(h(n), slot, slot, prev, vec![n; 50], None, true)
}

/// Blocks 1 to `n`, and the log's path.
fn chain(dir: &Path, n: u8) -> (VolatileDB, PathBuf) {
    let mut db = open(dir);
    for n in 1..=n {
        assert_eq!(store(&mut db, n), Ok(true));
    }
    (db, dir.join("volatile-wal.bin"))
}

/// The block whose write fails is not stored in memory either, nothing is
/// written after the failure, even when the cause has passed, and the next start
/// goes on from the block before.
#[test]
fn a_block_that_cannot_be_written_is_not_stored_and_nothing_is_written_after_it() {
    for step in [Step::Append, Step::AppendSync] {
        for errno in [libc::ENOSPC, libc::EIO] {
            let dir = tempfile::tempdir().unwrap();
            let (mut db, wal) = chain(dir.path(), 2);
            let before = std::fs::read(&wal).unwrap();
            assert_eq!(db.stop_cause(), None, "control");

            fault::arm(step, errno);
            let cause = store(&mut db, 3).expect_err("the write fails");
            fault::disarm();
            let failed = cause.write_failure().expect("a write");
            assert_eq!(failed.operation, "appended to");
            assert_eq!(failed.os_error, Some(errno));
            assert_eq!(failed.disk_full(), errno == libc::ENOSPC);
            assert_eq!(db.stop_cause(), Some(cause.clone()));
            assert!(db.get_block(&h(3)).is_none(), "{step:?}");
            assert_eq!(db.get_tip(), Some((2, h(2), 2)), "{step:?}");
            assert_eq!(std::fs::read(&wal).unwrap(), before, "{step:?}: cut off");

            assert_eq!(store(&mut db, 3), Err(cause.clone()), "the first cause");
            assert!(db.sync_wal().is_err());
            db.compact_wal();
            db.clear();
            drop(db);
            assert_eq!(std::fs::read(&wal).unwrap(), before, "nothing after it");

            let mut db = open(dir.path());
            assert_eq!(db.get_tip(), Some((2, h(2), 2)));
            for n in 3..=4 {
                assert_eq!(store(&mut db, n), Ok(true));
            }
            drop(db);
            assert_eq!(open(dir.path()).get_tip(), Some((4, h(4), 4)), "{step:?}");
        }
    }
}

/// When even the cut fails, the start still has every block before it.
#[test]
fn an_unfinished_entry_that_cannot_be_cut_off_hides_no_earlier_block() {
    let dir = tempfile::tempdir().unwrap();
    let (mut db, wal) = chain(dir.path(), 2);
    let before = std::fs::read(&wal).unwrap();
    fault::arm(Step::Append, libc::EIO);
    fault::arm_cut();
    let failed = store(&mut db, 3).expect_err("the write fails");
    fault::disarm();
    assert_eq!(failed.write_failure().unwrap().os_error, Some(libc::EIO));
    drop(db);
    let after = std::fs::read(&wal).unwrap();
    assert!(after.len() > before.len() && after.starts_with(&before));
    assert_eq!(open(dir.path()).get_tip(), Some((2, h(2), 2)));
}

/// Every other write of the log: the compaction before an append and after a
/// flush, the removals, GC, a rollback, the emptying and the periodic sync.
#[test]
fn every_other_write_of_the_log_is_noted_and_loses_nothing() {
    type Op = fn(&mut VolatileDB);
    let ops: [(&str, Step, Op); 9] = [
        ("rewritten", Step::Rewrite, |db| db.compact_wal()),
        ("rewritten", Step::Rewrite, |db| {
            db.set_wal_compaction_slack(0);
            assert!(store(db, 4).is_err(), "no append after it");
        }),
        ("rewritten", Step::Rewrite, |db| {
            db.set_wal_compaction_slack(0);
            // Not marked as copied, so that only the rewrite can fail.
            db.remove_flushed_blocks(&[]);
        }),
        ("rewritten", Step::Rewrite, |db| {
            db.remove_blocks_up_to_slot(1);
        }),
        ("rewritten", Step::Rewrite, |db| {
            db.rollback_and_prune(1, None);
        }),
        ("rewritten", Step::Rewrite, |db| {
            assert!(db.remove_blocks_by_hashes(&[h(3)]).is_err());
        }),
        ("rewritten", Step::Rewrite, |db| {
            db.set_wal_compaction_slack(0);
            db.schedule_gc(2);
            db.expire_gc_schedule_for_test();
            assert_eq!(db.collect_garbage(), 1);
        }),
        ("emptied", Step::Truncate, |db| db.clear()),
        ("synced", Step::Sync, |db| assert!(db.sync_wal().is_err())),
    ];
    for (i, (operation, step, op)) in ops.into_iter().enumerate() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, wal) = chain(dir.path(), 3);
        let before = std::fs::read(&wal).unwrap();
        fault::arm(step, libc::EIO);
        op(&mut db);
        fault::disarm();
        let noted = db.stop_cause().expect("noted");
        let noted = noted.write_failure().expect("a write").clone();
        assert_eq!(
            (noted.operation, noted.path),
            (operation, wal.clone()),
            "{i}"
        );
        assert!(store(&mut db, 4).is_err(), "{i}: nothing after it");
        drop(db);
        assert_eq!(std::fs::read(&wal).unwrap(), before, "{i}");
        assert_eq!(open(dir.path()).get_tip(), Some((3, h(3), 3)), "{i}");
    }
}

/// A refused rewrite is no failure of the file system when there is no
/// ImmutableDB to sync, so it is not noted as one.
#[test]
fn a_refusal_without_an_immutable_db_is_not_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let (mut db, _) = chain(dir.path(), 3);
    db.remove_flushed_blocks(&[h(1)]);
    db.compact_wal();
    assert_eq!(db.stop_cause(), None);
    assert_eq!(store(&mut db, 4), Ok(true));
}

struct Net {
    db: Arc<SharedChainDb>,
    handle: ChainSelHandle,
}

impl Net {
    fn on(dir: &Path) -> Self {
        let db = Arc::new(SharedChainDb::new(ChainDB::open(dir).expect("open")));
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&db));
        tokio::spawn(runner);
        Net { db, handle }
    }

    async fn submit(&self, (n, no, prev): (u8, u64, u8)) -> AddBlockResult {
        self.handle
            .submit_block(h(n), SlotNo(n.into()), BlockNo(no), h(prev), vec![n; 50])
            .await
            .expect("runner alive")
    }

    async fn tip(&self) -> Hash32 {
        self.db.read().await.get_tip_info().expect("a tip").1
    }
}

/// Through the queue, for a block that extends the chain and one that would
/// switch it: not `Invalid`, not remembered as invalid, and the selection stays.
/// The next start takes the same block.
#[tokio::test]
async fn the_queue_answers_a_failed_write_with_its_own_result() {
    // 1 <- 2 <- 3, and the fork 1 <- 10 <- 11 <- 12.
    let stored = [(1, 1, 0), (2, 2, 1), (3, 3, 2), (10, 2, 1), (11, 3, 10)];
    for (block, switch) in [((4, 4, 3), false), ((12, 4, 11), true)] {
        let dir = tempfile::tempdir().unwrap();
        let net = Net::on(dir.path());
        for b in stored {
            net.submit(b).await;
        }
        assert_eq!(net.tip().await, h(3), "control");

        fault::arm(Step::Append, libc::ENOSPC);
        let answer = net.submit(block).await;
        fault::disarm();
        let AddBlockResult::StorageFailed(reason) = &answer else {
            panic!("{answer:?}");
        };
        assert!(reason.contains("cannot be appended to"), "{reason}");
        assert_eq!(net.tip().await, h(3));
        assert!(!net.db.read().await.has_block(&h(block.0)));
        assert!(net.handle.invalid_cache.write().await.is_empty());
        // Asked again it is still the storage that fails, not the block.
        assert_eq!(net.submit(block).await, answer);
        assert!(net.db.read().await.storage_failure().borrow().is_some());

        // The next start, on what this one left.
        let image = tempfile::tempdir().unwrap();
        std::fs::create_dir(image.path().join("volatile")).unwrap();
        let log = "volatile/volatile-wal.bin";
        std::fs::copy(dir.path().join(log), image.path().join(log)).unwrap();
        let net = Net::on(image.path());
        for b in stored {
            assert_eq!(net.submit(b).await, AddBlockResult::AlreadyKnown);
        }
        // The two chains have the same length, so a start may select either.
        let switched = match net.submit(block).await {
            AddBlockResult::TriggeredFork { .. } => true,
            AddBlockResult::AddedAsTip { .. } => false,
            other => panic!("{other:?}"),
        };
        assert_eq!(net.tip().await, h(block.0), "switch {switch} {switched}");
    }
}

/// Real blocks that follow each other: an ImmutableDB checks what it holds at every
/// start. 1 to 9 are a chain, 19 to 21 a fork of it after 7, and 22 one after 8.
fn block(n: u8) -> Fixture {
    static BLOCKS: OnceLock<BTreeMap<u8, Fixture>> = OnceLock::new();
    let all = BLOCKS.get_or_init(|| {
        let mut all: BTreeMap<u8, Fixture> = BTreeMap::new();
        let chain = (1..=9).map(|n| (n, n, n, n - 1));
        let forks = [
            (19, 10, 8, 7),
            (20, 11, 9, 19),
            (21, 12, 10, 20),
            (22, 13, 9, 8),
        ];
        for (n, slot, block_no, prev) in chain.chain(forks) {
            let parent = all.get(&prev).map_or(Hash32::ZERO, |b| b.hash);
            all.insert(n, numbered_at(block_no.into(), slot.into(), parent));
        }
        all
    });
    all[&n].clone()
}

fn add(db: &mut ChainDB, n: u8) -> Result<bool, ChainDBError> {
    put(db, &block(n))
}

fn put(db: &mut ChainDB, b: &Fixture) -> Result<bool, ChainDBError> {
    let decoded = dugite_serialization::decode_block_minimal(&b.cbor).unwrap();
    let prev = decoded.header.prev_hash;
    db.add_block(
        b.hash,
        SlotNo(b.slot),
        BlockNo(b.block_no),
        prev,
        b.cbor.clone(),
    )
}

/// A start that cannot use the VolatileDB fails, as cardano-node's does. It used
/// to go on without a log: every block of that run was lost with the process.
#[test]
fn a_volatile_db_that_cannot_be_opened_or_pruned_ends_the_start() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("volatile"), b"no directory").unwrap();
    let e = ChainDB::open(dir.path()).err().expect("no fallback");
    assert!(matches!(e, ChainDBError::VolatileOpen { .. }), "{e}");
    assert!(e.to_string().starts_with("cannot open the VolatileDB in "));

    let dir = tempfile::tempdir().unwrap();
    let mut db = ChainDB::open_with_config(dir.path(), &Default::default(), 2).unwrap();
    for n in 1..=5u8 {
        add(&mut db, n).unwrap();
    }
    assert_eq!(db.shown().flush_to_immutable().unwrap(), 3);
    db.persist().unwrap();
    drop(db);
    let reopen = || ChainDB::open_with_config(dir.path(), &Default::default(), 2);
    fault::arm(Step::Rewrite, libc::EIO);
    let e = reopen().err().expect("the prune cannot be written");
    fault::disarm();
    assert!(
        matches!(e, ChainDBError::Stopped(StopCause::WriteFailed(_))),
        "{e}"
    );
    assert_eq!(reopen().unwrap().get_tip_info().unwrap().1, block(5).hash);
}

/// The clean-shutdown marker vouches for the files of the database. It stays for
/// a full disk and missing permissions, as cardano-node's does, and for no other
/// error.
#[test]
fn only_a_harmless_cause_leaves_the_clean_marker() {
    for (errno, marked) in [
        (None, true),
        (Some(libc::ENOSPC), true),
        (Some(libc::EACCES), true),
        (Some(libc::EIO), false),
        (Some(libc::EMFILE), false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();
        if let Some(errno) = errno {
            fault::arm(Step::Sync, errno);
            assert!(db.sync_volatile_wal().is_err());
            fault::disarm();
        }
        assert_eq!(db.persist().is_ok(), marked, "{errno:?}");
        let marker = dir.path().join("immutable").join("clean");
        assert_eq!(marker.exists(), marked, "{errno:?}");
    }
}

/// A panic after a full disk: the full disk stays the cause, but it does not make
/// the change that was cut off harmless.
#[tokio::test]
async fn a_panic_after_a_full_disk_leaves_no_clean_marker() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(SharedChainDb::new(chain_db(dir.path(), 5)));
    fault::arm(Step::Sync, libc::ENOSPC);
    assert!(db.write().await.sync_volatile_wal().is_err());
    fault::disarm();
    let cause = db.read().await.storage_failure().borrow().clone().unwrap();
    assert!(cause.write_failure().unwrap().disk_full());

    let changing = Arc::clone(&db);
    tokio::spawn(async move {
        let _guard = changing.write().await;
        panic!("test: while it changes the ChainDB");
    })
    .await
    .expect_err("it panics");

    let mut db = db.write().await;
    assert_eq!(db.storage_failure().borrow().clone(), Some(cause.clone()));
    assert!(matches!(db.persist(), Err(ChainDBError::Stopped(c)) if c == cause));
    assert!(!dir.path().join("immutable/clean").exists());
}

/// A full disk cuts a write in the middle, at every file the ChainDB writes. Where
/// the clean marker is written afterwards, nothing of the cut write is left; where
/// something may be left, there is no marker. The next start has every block.
#[test]
fn a_write_cut_by_a_full_disk_is_undone_or_leaves_no_clean_marker() {
    type Fail = fn(&mut ChainDB);
    let log: Fail = |db| {
        fault::arm(Step::Append, libc::ENOSPC);
        let e = add(db, 9);
        assert!(e.is_err());
        fault::disarm();
    };
    let log_uncut: Fail = |db| {
        fault::arm(Step::Append, libc::ENOSPC);
        fault::arm_cut();
        let e = add(db, 9);
        assert!(e.is_err());
        fault::disarm();
    };
    let log_rewrite: Fail = |db| {
        fault::arm(Step::Rewrite, libc::ENOSPC);
        assert!(db.remove_volatile_blocks_durable(&[h(200)]).is_err());
        fault::disarm();
    };
    let copy: Fail = |db| {
        fault::arm(Step::ImmutableAppend, libc::ENOSPC);
        assert!(db.shown().flush_to_immutable().is_err());
        fault::disarm();
    };
    // The chunk is cut when it is persisted, or it is not.
    let copy_cut_late: Fail = |db| {
        fault::arm(Step::ImmutableAppend, libc::ENOSPC);
        fault::arm_cut();
        assert!(db.shown().flush_to_immutable().is_err());
        fault::disarm();
    };
    let copy_uncut: Fail = |db| {
        fault::arm(Step::ImmutableAppend, libc::ENOSPC);
        fault::arm_cut();
        assert!(db.shown().flush_to_immutable().is_err());
    };
    let sync: Fail = |db| {
        assert_eq!(db.shown().flush_to_immutable().unwrap(), 3);
        fault::arm(Step::ImmutableSync, libc::ENOSPC);
        db.compact_volatile_wal();
        fault::disarm();
    };
    let primary: Fail = |_| fault::arm(Step::PrimaryIndex, libc::ENOSPC);
    let tip_meta: Fail = |_| fault::arm(Step::TipMeta, libc::ENOSPC);

    for (what, fail, marked) in [
        ("the log", log, true),
        ("the log, not cut", log_uncut, false),
        ("the log's rewrite", log_rewrite, true),
        ("the chunk", copy, true),
        ("the chunk, cut late", copy_cut_late, true),
        ("the chunk, not cut", copy_uncut, false),
        ("the chunk's sync", sync, false),
        ("the primary index", primary, false),
        ("tip.meta", tip_meta, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let immutable = dir.path().join("immutable");
        let mut db = chain_db(dir.path(), 5);
        assert_eq!(db.shown().flush_to_immutable().unwrap(), 3, "{what}");
        db.persist().unwrap();
        std::fs::remove_file(immutable.join("clean")).unwrap();
        for n in 6..=8 {
            add(&mut db, n).unwrap();
        }
        let whole: Vec<_> = files(dir.path());
        let cut_files = |now: Vec<(PathBuf, Vec<u8>)>| -> Vec<PathBuf> {
            now.into_iter()
                .filter(|file| {
                    let name = file.0.file_name().unwrap().to_string_lossy().into_owned();
                    // Never read: written anew under this name before it is used.
                    !name.ends_with("tmp") && !whole.contains(file)
                })
                .map(|(path, _)| path)
                .collect()
        };

        fail(&mut db);
        assert_eq!(db.persist().is_ok(), marked, "{what}");
        fault::disarm();
        let cause = db.storage_failure().borrow().clone().expect(what);
        assert!(
            cause.write_failure().unwrap().disk_full(),
            "{what}: {cause}"
        );
        // Without the fault it would succeed now. It does not become harmless by that.
        assert_eq!(db.persist().is_ok(), marked, "{what}");
        assert_eq!(immutable.join("clean").exists(), marked, "{what}");
        let after = files(dir.path());
        if marked {
            assert_eq!(cut_files(after.clone()), Vec::<PathBuf>::new(), "{what}");
            // It is changed in place, so after a failed write of the ImmutableDB
            // nothing says whether it is whole. The log has no part in it.
            let kept = cause.write_failure().unwrap().database == WriteFailure::VOLATILE_DB;
            assert_eq!(what.starts_with("the log"), kept, "{what}: control");
            let index = immutable.join("hash_index.dat");
            assert_eq!(index.exists(), kept, "{what}");
        }
        drop(db);

        let mut db = ChainDB::open_with_config(dir.path(), &Default::default(), 2).unwrap();
        for n in 1..=8 {
            assert_eq!(
                db.get_block(&block(n).hash).unwrap(),
                Some(block(n).cbor),
                "{what} {n}"
            );
        }
        assert_eq!(db.get_tip_info().unwrap().1, block(8).hash, "{what}");
        db.shown().flush_to_immutable().unwrap();
        db.persist().unwrap();
        assert!(immutable.join("clean").exists(), "{what}");
    }
}

/// `n` blocks, k = 2.
fn chain_db(dir: &Path, n: u8) -> ChainDB {
    let mut db = ChainDB::open_with_config(dir, &Default::default(), 2).unwrap();
    for n in 1..=n {
        add(&mut db, n).unwrap();
    }
    db
}

/// The copy to the ImmutableDB fails at its first or at its third block. The
/// blocks before the failure have moved, and the failed one and those after it
/// have not: they stay in the VolatileDB, the immutable tip stays below them, and
/// nothing is copied or stored afterwards. The next start has every block and
/// copies the rest.
#[test]
fn a_failed_copy_to_the_immutable_db_loses_no_block_and_is_the_last_write() {
    for moved in [0u8, 2] {
        for errno in [libc::ENOSPC, libc::EIO] {
            let dir = tempfile::tempdir().unwrap();
            let mut db = chain_db(dir.path(), 8);
            let log = dir.path().join("volatile/volatile-wal.bin");
            let before = std::fs::read(&log).unwrap();
            fault::arm_after(Step::ImmutableAppend, errno, moved.into());
            let e = db
                .shown()
                .flush_to_immutable_batch(50)
                .expect_err("it fails");
            fault::disarm();
            assert_eq!(
                matches!(e, ChainDBError::PartlyFlushed { moved: 2, .. }),
                moved == 2,
                "{e}"
            );

            let check = |db: &ChainDB| {
                assert_eq!(db.get_tip_info().unwrap().1, block(8).hash);
                let tip = db.get_immutable_tip_point().and_then(|p| p.hash().copied());
                assert_eq!(tip, (moved > 0).then(|| block(moved).hash));
                for n in 1..=8 {
                    assert_eq!(
                        db.get_block(&block(n).hash).unwrap(),
                        Some(block(n).cbor),
                        "{n}"
                    );
                }
            };
            check(&db);
            assert_eq!(db.volatile_block_count(), usize::from(8 - moved));
            let noted = db.storage_failure().borrow().clone().expect("noted");
            let noted = noted.write_failure().expect("a write").clone();
            assert_eq!(
                (noted.database, noted.os_error),
                ("ImmutableDB", Some(errno))
            );

            // The cause has passed, and still nothing is written.
            assert!(db.shown().flush_to_immutable().is_err());
            assert!(db.shown().flush_to_immutable_batch(50).is_err());
            assert!(add(&mut db, 9).is_err());
            db.compact_volatile_wal();
            db.gc_volatile();
            check(&db);
            assert_eq!(std::fs::read(&log).unwrap(), before);
            assert_eq!(db.persist().is_ok(), errno == libc::ENOSPC);
            let marker = dir.path().join("immutable").join("clean");
            assert_eq!(marker.exists(), errno == libc::ENOSPC);
            drop(db);

            let mut db = ChainDB::open_with_config(dir.path(), &Default::default(), 2).unwrap();
            check(&db);
            assert_eq!(
                db.shown().flush_to_immutable().unwrap(),
                u64::from(6 - moved)
            );
            add(&mut db, 9).unwrap();
            db.persist().unwrap();
            drop(db);
            let db = ChainDB::open_with_config(dir.path(), &Default::default(), 2).unwrap();
            assert_eq!(db.get_tip_info().unwrap().1, block(9).hash);
            for n in 1..=9 {
                assert!(db.get_block(&block(n).hash).unwrap().is_some(), "{n}");
            }
        }
    }
}

/// Without the orderly stop after it: the process is gone right after the failure.
#[test]
fn a_kill_after_a_failed_copy_loses_no_block() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = chain_db(dir.path(), 8);
    fault::arm_after(Step::ImmutableAppend, libc::EIO, 2);
    assert!(db.shown().flush_to_immutable().is_err());
    fault::disarm();
    drop(db);
    let mut db = ChainDB::open_with_config(dir.path(), &Default::default(), 2).unwrap();
    assert_eq!(db.get_tip_info().unwrap().1, block(8).hash);
    assert_eq!(db.shown().flush_to_immutable().unwrap(), 4);
}

/// Every file below `dir`, but the clean marker.
fn files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut all = Vec::new();
    for name in ["immutable", "volatile"] {
        for entry in std::fs::read_dir(dir.join(name)).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() && !path.ends_with("clean") {
                all.push((path.clone(), std::fs::read(&path).unwrap()));
            }
        }
    }
    all.sort();
    all
}

/// Whatever stops the ChainDB, it refuses every change from then on, on disk and in
/// memory, keeps the first cause and gets no clean marker. The next start has every
/// block.
#[tokio::test]
async fn whatever_stops_the_chain_db_nothing_changes_it_afterwards() {
    type Cause = fn(&mut ChainDB, &Path);
    let write: Cause = |db, _| {
        fault::arm(Step::Append, libc::EIO);
        let e = add(db, 21);
        assert!(matches!(e, Err(ChainDBError::Stopped(_))), "{e:?}");
    };
    let rewrite: Cause = |db, _| {
        fault::arm(Step::Rewrite, libc::EIO);
        db.compact_volatile_wal();
    };
    let removal: Cause = |db, _| {
        fault::arm(Step::Rewrite, libc::EIO);
        assert!(db.remove_volatile_blocks_durable(&[h(200)]).is_err());
    };
    let sync: Cause = |db, _| {
        fault::arm(Step::Sync, libc::EIO);
        assert!(db.sync_volatile_wal().is_err());
    };
    let copy: Cause = |db, _| {
        fault::arm(Step::ImmutableAppend, libc::EIO);
        assert!(db.shown().flush_to_immutable().is_err());
    };
    let import: Cause = |db, _| {
        fault::arm(Step::ImmutableAppend, libc::EIO);
        let b4 = block(4);
        let block = (SlotNo(4), &b4.hash, BlockNo(4), &b4.cbor[..], false);
        assert!(db.put_blocks_batch(&[block]).is_err());
    };
    let flush: Cause = |db, dir| {
        assert_eq!(db.shown().flush_to_immutable_batch(1).unwrap(), 1);
        let meta = dir.join("immutable/tip.meta");
        let was = std::fs::read(&meta).unwrap();
        std::fs::remove_file(&meta).unwrap();
        std::fs::create_dir(&meta).unwrap();
        assert!(db.persist().is_err());
        std::fs::remove_dir(&meta).unwrap();
        std::fs::write(&meta, was).unwrap();
    };
    let read: Cause = |db, dir| {
        let path = dir.join("immutable/00000.chunk");
        let whole = std::fs::read(&path).unwrap();
        let mut damaged = whole.clone();
        damaged[0] ^= 1;
        std::fs::write(&path, damaged).unwrap();
        let _ = db.get_block(&block(1).hash);
        std::fs::write(&path, whole).unwrap();
    };
    let panic: Cause = |_, _| panic!("test: while it changes the ChainDB");

    for (what, cause, says) in [
        ("an append", write, "cannot be appended to"),
        ("a rewrite", rewrite, "cannot be rewritten"),
        ("a removal", removal, "cannot be rewritten"),
        ("a sync", sync, "cannot be synced"),
        ("a copy", copy, "the ImmutableDB "),
        ("an import", import, "the ImmutableDB "),
        ("a flush", flush, "cannot be flushed"),
        ("a read", read, "cannot read chunk 00000"),
        ("a panic", panic, "cut off by a panic"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        // 1 to 3 are copied, 4 to 8 and the longer fork 7, 19, 20 are not.
        let mut db = chain_db(dir.path(), 5);
        assert_eq!(db.shown().flush_to_immutable().unwrap(), 3);
        db.persist().unwrap();
        drop(db);
        let mut db = chain_db(dir.path(), 0);
        for n in [6, 7, 8, 19, 20] {
            add(&mut db, n).unwrap();
        }
        // An old marker, which must not survive.
        let marker = dir.path().join("immutable/clean");
        std::fs::write(&marker, b"2").unwrap();
        let watch = db.storage_failure();
        let db = Arc::new(SharedChainDb::new(db));

        let (task, path) = (db.clone(), dir.path().to_path_buf());
        let ended = tokio::spawn(async move { cause(&mut *task.write().await, &path) }).await;
        fault::disarm();
        assert_eq!(ended.is_err(), what == "a panic");
        // Read without the lock.
        let first = watch.borrow().clone().unwrap_or_else(|| panic!("{what}"));
        assert!(first.to_string().contains(says), "{what}: {first}");

        let mut db = db.write().await;
        let state = |db: &ChainDB| {
            let tips = (db.get_tip_info(), db.get_immutable_tip_point());
            (
                tips,
                db.volatile_block_count(),
                db.volatile_selected_points(),
            )
        };
        let (before, on_disk) = (state(&db), files(dir.path()));
        let new = block(22);
        let (slot, no, body) = (SlotNo(new.slot), BlockNo(new.block_no), new.cbor);
        let refused = |what_else: &str, e: Option<ChainDBError>| match e {
            Some(ChainDBError::Stopped(cause)) => assert_eq!(cause, first, "{what_else}"),
            other => panic!("{what}, then {what_else}: {other:?}"),
        };
        let view = SelectView::of_byron(BlockNo(9), false);
        refused(
            "add_block",
            db.add_block(new.hash, slot, no, block(8).hash, body.clone())
                .err(),
        );
        refused(
            "add_block_with_view",
            db.add_block_with_view(new.hash, slot, no, block(8).hash, body.clone(), view)
                .err(),
        );
        let batch = vec![(new.hash, slot, no, block(8).hash, body.clone())];
        refused("add_blocks_batch", db.add_blocks_batch(batch).err());
        let b4 = block(4);
        let copy = (SlotNo(4), &b4.hash, BlockNo(4), &b4.cbor[..], false);
        refused("put_blocks_batch", db.put_blocks_batch(&[copy]).err());
        let to = Point::Specific(SlotNo(7), block(7).hash);
        refused("rollback_to_point", db.rollback_to_point(&to).err());
        refused(
            "remove_volatile_blocks_durable",
            db.remove_volatile_blocks_durable(&[block(20).hash]).err(),
        );
        refused("flush_to_immutable", db.shown().flush_to_immutable().err());
        let result = db.shown().flush_to_immutable_batch(50);
        refused("flush_to_immutable_batch", result.err());
        refused("persist", db.persist().err());
        assert!(db.sync_volatile_wal().is_err(), "{what}");
        assert!(
            db.switch_to_fork(&block(20).hash, false).is_none(),
            "{what}"
        );
        assert_eq!(db.gc_volatile(), 0, "{what}");
        db.compact_volatile_wal();
        db.clear_volatile();
        assert_eq!(state(&db), before, "{what}: memory");
        assert!(files(dir.path()) == on_disk, "{what}: files");
        assert!(!marker.exists(), "{what}: no clean marker");
        assert_eq!(*watch.borrow(), Some(first.clone()), "{what}: the first");

        let image = tempfile::tempdir().unwrap();
        for name in ["immutable", "volatile"] {
            std::fs::create_dir(image.path().join(name)).unwrap();
        }
        for (path, bytes) in files(dir.path()) {
            let to = path.strip_prefix(dir.path()).unwrap();
            std::fs::write(image.path().join(to), bytes).unwrap();
        }
        let mut db = chain_db(image.path(), 0);
        for n in (1..=8).chain([19, 20]) {
            assert_eq!(
                db.get_block(&block(n).hash).unwrap(),
                Some(block(n).cbor),
                "{what} {n}"
            );
        }
        assert!(
            db.shown().flush_to_immutable().unwrap() > 0,
            "{what}: it goes on"
        );
        db.persist().unwrap();
    }
}

/// The first append of a session writes the primary index of the chunk that a killed
/// session left. If that fails, the block is not stored and the ChainDB is stopped, as
/// after any other write, and the next start does both.
#[test]
fn a_failed_index_of_the_chunk_before_refuses_the_first_append() {
    for errno in [libc::ENOSPC, libc::EIO] {
        let dir = tempfile::tempdir().unwrap();
        // 20 slots per chunk.
        let b1 = numbered_at(1, 5, Hash32::ZERO);
        let b2 = numbered_at(2, 25, b1.hash);
        let copy = |db: &mut ChainDB, b: &Fixture| {
            let (slot, no) = (SlotNo(b.slot), BlockNo(b.block_no));
            db.put_blocks_batch(&[(slot, &b.hash, no, &b.cbor[..], false)])
        };
        let mut db = chain_db(dir.path(), 0);
        copy(&mut db, &b1).unwrap();
        drop(db);
        let index = dir.path().join("immutable/00000.primary");
        assert!(!index.exists(), "control");

        let mut db = chain_db(dir.path(), 0);
        let tip = db.get_immutable_tip_point();
        fault::arm(Step::PrimaryIndex, errno);
        let refused = copy(&mut db, &b2);
        fault::disarm();
        assert!(refused.is_err());
        let cause = db.storage_failure().borrow().clone().expect("stopped");
        let failure = cause.write_failure().expect("a write");
        assert_eq!(failure.database, WriteFailure::IMMUTABLE_DB);
        assert_eq!(failure.os_error, Some(errno));
        assert!(!db.has_block(&b2.hash));
        assert_eq!(db.get_immutable_tip_point(), tip);
        assert!(!index.exists());
        assert!(!dir.path().join("immutable/00001.chunk").exists());
        let again = copy(&mut db, &b2);
        assert!(matches!(again, Err(ChainDBError::Stopped(c)) if c == cause));
        drop(db);

        let mut db = chain_db(dir.path(), 0);
        copy(&mut db, &b2).unwrap();
        assert!(db.has_block(&b1.hash) && db.has_block(&b2.hash));
        // The version, and an offset for each slot, the EBB slot and the end.
        let len = std::fs::metadata(&index).unwrap().len();
        assert_eq!(len, 1 + 4 * 22, "errno {errno}");
    }
}

/// A disk that fills up, or fails, while the chunks without a block before the next one
/// are written, with and without an orderly stop after it: nothing of them is left at the
/// next start, which then stores the block. The files are those of a database that never
/// had a failure.
#[test]
fn a_failure_among_empty_chunks_is_repaired_by_the_next_start() {
    let b1 = numbered_at(1, 5, Hash32::ZERO);
    // 20 slots per chunk: the chunks 1 to 5 are empty.
    let b2 = numbered_at(2, 125, b1.hash);
    let copy = |db: &mut ChainDB, b: &Fixture| {
        let (slot, no) = (SlotNo(b.slot), BlockNo(b.block_no));
        db.put_blocks_batch(&[(slot, &b.hash, no, &b.cbor[..], false)])
    };
    let whole = tempfile::tempdir().unwrap();
    let mut db = chain_db(whole.path(), 0);
    copy(&mut db, &b1).unwrap();
    copy(&mut db, &b2).unwrap();
    db.persist().unwrap();
    drop(db);
    let names = |dir: &Path| -> Vec<_> {
        let relative = |(p, bytes): (PathBuf, _)| (p.strip_prefix(dir).unwrap().to_owned(), bytes);
        files(dir).into_iter().map(relative).collect()
    };

    for errno in [libc::ENOSPC, libc::EIO] {
        for after in [0, 3] {
            for killed in [false, true] {
                let what = format!("errno {errno} after {after} chunks, killed {killed}");
                let dir = tempfile::tempdir().unwrap();
                let begun = dir
                    .path()
                    .join(format!("immutable/{:05}.primary", after + 1));
                let mut db = chain_db(dir.path(), 0);
                copy(&mut db, &b1).unwrap();
                fault::arm_after(Step::EmptyChunk, errno, after);
                assert!(copy(&mut db, &b2).is_err(), "{what}");
                fault::disarm();
                assert_eq!(
                    std::fs::metadata(&begun).unwrap().len(),
                    1,
                    "{what}: control"
                );
                let cause = db.storage_failure().borrow().clone().expect(&what);
                assert_eq!(
                    cause.write_failure().unwrap().os_error,
                    Some(errno),
                    "{what}"
                );
                if !killed {
                    let _ = db.persist();
                }
                drop(db);

                let mut db = chain_db(dir.path(), 0);
                assert!(!begun.exists(), "{what}");
                assert_eq!(db.get_block(&b1.hash).unwrap(), Some(b1.cbor.clone()));
                copy(&mut db, &b2).unwrap_or_else(|e| panic!("{what}: {e}"));
                db.persist().unwrap();
                drop(db);
                assert!(names(dir.path()) == names(whole.path()), "{what}");
            }
        }
    }
}

/// A block that the ImmutableDB does not take, without any failure of the disk: the
/// ChainDB is stopped with that reason. The files are whole, so the marker comes back.
///
/// One such block is a Byron boundary block in a database from v2.7.1 or older: it is
/// stored under the number of its epoch. Here the last chunk, of epoch 0, has the number
/// 1, which is the one of the block. In that chunk its index entry would be read as a
/// block in slot 1.
#[test]
fn a_block_without_a_place_stops_the_chain_db_as_no_failure_of_the_disk() {
    let b1 = block(5);
    let boundary = numbered_at(5, 20, b1.hash);
    for (what, next, old) in [
        ("not after the tip", block(4), false),
        ("a boundary block", boundary, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let immutable = dir.path().join("immutable");
        let marker = immutable.join("clean");
        let mut db = chain_db(dir.path(), 0);
        let copy = |db: &mut ChainDB, b: &Fixture, ebb| {
            let (slot, no) = (SlotNo(b.slot), BlockNo(b.block_no));
            db.put_blocks_batch(&[(slot, &b.hash, no, &b.cbor[..], ebb)])
        };
        copy(&mut db, &b1, false).unwrap();
        if old {
            db.persist().unwrap();
            drop(db);
            for extension in ["chunk", "secondary", "primary"] {
                let file = |n| immutable.join(format!("{n:05}.{extension}"));
                std::fs::rename(file(0), file(1)).unwrap();
            }
            db = chain_db(dir.path(), 0);
        }
        let refused = copy(&mut db, &next, old).unwrap_err().to_string();
        assert_eq!(refused.contains("boundary block"), old, "{what}: {refused}");
        let cause = db.storage_failure().borrow().clone().expect(what);
        assert!(matches!(cause, StopCause::Refused(_)), "{what}: {cause}");
        assert!(!cause.requires_recovery(), "{what}");
        assert!(!marker.exists(), "{what}: control");
        db.persist().unwrap();
        assert!(marker.exists(), "{what}");
        drop(db);
        let db = chain_db(dir.path(), 0);
        assert_eq!(db.get_block(&b1.hash).unwrap(), Some(b1.cbor.clone()));
        assert!(!db.has_block(&next.hash), "{what}");
    }
}

/// A collection that deletes block 1 and compacts the log is due.
fn make_a_collection_due(db: &mut ChainDB) {
    db.set_volatile_wal_compaction_slack(0);
    db.schedule_gc_for_test(SlotNo(2));
    db.expire_gc_schedule_for_test();
}

/// A garbage collection that is due deletes nothing once the ChainDB is stopped, not in
/// memory either. In the test above none is due.
#[test]
fn a_stopped_chain_db_collects_no_garbage() {
    for stopped in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("volatile/volatile-wal.bin");
        let mut db = chain_db(dir.path(), 8);
        make_a_collection_due(&mut db);
        if stopped {
            fault::arm(Step::Sync, libc::EIO);
            assert!(db.sync_volatile_wal().is_err());
            fault::disarm();
        }
        assert!(db.gc_volatile_is_due(), "control");
        let (blocks, bytes) = (db.volatile_block_count(), std::fs::read(&log).unwrap());

        assert_eq!(db.gc_volatile(), usize::from(!stopped), "stopped {stopped}");
        assert_eq!(db.has_block(&block(1).hash), stopped, "stopped {stopped}");
        let deleted = blocks - db.volatile_block_count();
        assert_eq!(deleted, usize::from(!stopped), "stopped {stopped}");
        let unchanged = std::fs::read(&log).unwrap() == bytes;
        assert_eq!(unchanged, stopped, "the log, stopped {stopped}");
    }
}

/// Control for the test above: without a cause each of those changes is made.
#[test]
fn a_chain_db_that_is_not_stopped_takes_the_same_changes() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = chain_db(dir.path(), 7);
    for n in [8, 19, 20] {
        add(&mut db, n).unwrap();
    }
    assert!(db.switch_to_fork(&block(20).hash, false).is_some());
    let removed = db
        .rollback_to_point(&Point::Specific(SlotNo(7), block(7).hash))
        .unwrap();
    assert_eq!(removed.len(), 2);
    db.remove_volatile_blocks_durable(&[block(20).hash])
        .unwrap();
    assert!(!db.has_block(&block(20).hash));
    assert!(db.shown().flush_to_immutable().unwrap() > 0);
    db.persist().unwrap();
    assert!(dir.path().join("immutable/clean").exists());
}

/// 12 blocks in two chunks of 20 slots and the begin of a third, k = 2, and the first
/// 10 of them copied.
fn three_chunks(dir: &Path) -> (ChainDB, Vec<Fixture>) {
    let mut chain: Vec<Fixture> = Vec::new();
    let mut db = chain_db(dir, 0);
    for n in 1..=12 {
        let parent = chain.last().map_or(Hash32::ZERO, |b| b.hash);
        chain.push(numbered_at(n, n * 5, parent));
        put(&mut db, &chain[chain.len() - 1]).unwrap();
    }
    assert_eq!(db.shown().flush_to_immutable().unwrap(), 10);
    (db, chain)
}

/// Whether the next start checks every chunk: it is given damage in one that only the
/// full check reads, and cuts the chain there, after the first block. `copied` blocks
/// are in the ImmutableDB.
fn next_start_checks_everything(dir: &Path, chain: &[Fixture], copied: usize) -> bool {
    let path = dir.join("immutable/00000.chunk");
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[chain[0].cbor.len() + 100] ^= 1;
    std::fs::write(&path, bytes).unwrap();
    let tip = chain_db(dir, 0).get_immutable_tip_point();
    let at = |b: &Fixture| Some(Point::Specific(SlotNo(b.slot), b.hash));
    let checked = tip == at(&chain[0]);
    assert!(checked || tip == at(&chain[copied - 1]), "{tip:?}");
    checked
}

/// A cause that requires recovery takes the marker with it, and not only at the orderly
/// stop, which may never come. A harmless one leaves the marker of the last stop, which
/// is true until something is appended. Killed right after it, the next start checks
/// every chunk unless that marker is still there.
#[tokio::test]
async fn a_kill_after_a_cause_leaves_a_marker_only_where_it_is_true() {
    type Cause = fn(&mut ChainDB);
    fn sync(db: &mut ChainDB, errno: i32) {
        fault::arm(Step::Sync, errno);
        assert!(db.sync_volatile_wal().is_err());
        fault::disarm();
    }
    let causes: [(&str, Option<Cause>, bool); 5] = [
        ("nothing", None, true),
        ("a full disk", Some(|db| sync(db, libc::ENOSPC)), true),
        ("no permission", Some(|db| sync(db, libc::EACCES)), true),
        ("an I/O error", Some(|db| sync(db, libc::EIO)), false),
        (
            "a panic",
            Some(|_| panic!("test: while it changes it")),
            false,
        ),
    ];
    for (what, cause, harmless) in causes {
        for appended in [false, true] {
            let what = format!("{what}, appended {appended}");
            let dir = tempfile::tempdir().unwrap();
            let (mut db, mut chain) = three_chunks(dir.path());
            db.persist().unwrap();
            drop(db);

            let marker = dir.path().join("immutable/clean");
            let mut db = chain_db(dir.path(), 0);
            assert!(marker.exists(), "{what}: control, nothing is appended");
            if appended {
                chain.push(numbered_at(13, 65, chain[11].hash));
                put(&mut db, &chain[12]).unwrap();
                assert_eq!(db.shown().flush_to_immutable().unwrap(), 1);
            }
            let db = Arc::new(SharedChainDb::new(db));
            if let Some(cause) = cause {
                let task = Arc::clone(&db);
                let ended = tokio::spawn(async move { cause(&mut *task.write().await) }).await;
                assert_eq!(ended.is_err(), what.starts_with("a panic"));
            }
            let marked = harmless && !appended;
            assert_eq!(marker.exists(), marked, "{what}: at once");
            drop(db);

            let copied = if appended { 11 } else { 10 };
            let checked = next_start_checks_everything(dir.path(), &chain, copied);
            assert_eq!(checked, !marked, "{what}");
        }
    }
}

/// A stop on a full disk, and a restart while it is still full: the open cannot prune
/// the log, so there is no orderly stop that could write the marker again. The start
/// after the space is back does not check everything for that. After an I/O error in
/// the same place it does.
#[test]
fn a_start_on_a_disk_that_is_still_full_keeps_the_clean_marker() {
    for (errno, kept) in [(libc::ENOSPC, true), (libc::EIO, false)] {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("immutable/clean");
        let (mut db, chain) = three_chunks(dir.path());
        fault::arm(Step::Sync, libc::ENOSPC);
        assert!(db.sync_volatile_wal().is_err());
        assert!(!marker.exists(), "control, blocks were appended");
        db.persist().unwrap();
        drop(db);
        assert!(marker.exists(), "control, an orderly stop");

        fault::arm(Step::Rewrite, errno);
        let e = ChainDB::open_with_config(dir.path(), &Default::default(), 2).err();
        fault::disarm();
        let Some(ChainDBError::Stopped(StopCause::WriteFailed(failure))) = e else {
            panic!("the prune cannot be written: {e:?}");
        };
        assert_eq!(failure.os_error, Some(errno));
        assert_eq!(marker.exists(), kept, "errno {errno}");

        let checked = next_start_checks_everything(dir.path(), &chain, 10);
        assert_eq!(checked, !kept, "errno {errno}");
    }
}

/// An entry of the log that was written in part and could not be cut off again: the
/// next start cuts it, so that the blocks stored after it are there at the start after
/// that one. With an orderly stop in between, and without.
#[test]
fn blocks_stored_after_a_torn_entry_survive_the_second_start() {
    for errno in [libc::ENOSPC, libc::EIO] {
        for killed in [false, true] {
            let what = format!("errno {errno}, killed {killed}");
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("volatile/volatile-wal.bin");
            let mut db = chain_db(dir.path(), 5);
            let whole = std::fs::metadata(&log).unwrap().len();
            fault::arm(Step::Append, errno);
            fault::arm_cut();
            assert!(add(&mut db, 6).is_err());
            if !killed {
                assert!(db.persist().is_err(), "{what}");
            }
            fault::disarm();
            drop(db);
            let torn = std::fs::metadata(&log).unwrap().len();
            assert!(torn > whole, "{what}: control, a part of block 6");

            let mut db = chain_db(dir.path(), 0);
            assert_eq!(db.get_tip_info().unwrap().1, block(5).hash, "{what}");
            for n in 6..=8 {
                add(&mut db, n).unwrap();
            }
            drop(db);
            let db = chain_db(dir.path(), 0);
            assert_eq!(db.get_tip_info().unwrap().1, block(8).hash, "{what}");
            for n in 1..=8 {
                let stored = db.get_block(&block(n).hash).unwrap();
                assert_eq!(stored, Some(block(n).cbor), "{what}: {n}");
            }
        }
    }
}
