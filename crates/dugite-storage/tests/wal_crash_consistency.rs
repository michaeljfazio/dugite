//! Crash consistency of the VolatileDB WAL against the ImmutableDB.
//!
//! A block copied to the ImmutableDB sits in the active chunk's write buffer
//! until the chunk is synced. Haskell copies to the ImmutableDB and only then
//! garbage-collects the VolatileDB (ouroboros-consensus 5.4.0.1,
//! `ChainDB/Impl/Background.hs`: `copyToImmutableDB`, then
//! `garbageCollect`), so a block dropped from the volatile store is never in
//! neither store. These tests copy the store directory at the point the WAL is
//! rewritten (the state a `kill -9` leaves: file contents as the OS has them,
//! the process's buffers lost) and reopen it.

use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_storage::{ChainDB, ImmutableConfig};
use std::path::Path;

const K: usize = 3;
const BLOCKS: u64 = 10;

fn make_hash(n: u64) -> Hash32 {
    let mut bytes = [0u8; 32];
    bytes[0..8].copy_from_slice(&n.to_be_bytes());
    Hash32::from_bytes(bytes)
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), dest).unwrap();
        }
    }
}

/// k = 3, blocks 1..=10, blocks 1..=7 flushed to the ImmutableDB.
fn flushed_store(path: &Path) -> ChainDB {
    let mut db = ChainDB::open_with_config(path, &ImmutableConfig::default(), K).unwrap();
    for i in 1..=BLOCKS {
        db.add_block(
            make_hash(i),
            SlotNo(i * 10),
            BlockNo(i),
            make_hash(i - 1),
            format!("block-{i}").into_bytes(),
        )
        .unwrap();
    }
    assert_eq!(db.flush_to_immutable().unwrap(), BLOCKS - K as u64);
    db
}

/// Reopen the crash image; blocks `1..=up_to` must all be readable.
fn assert_no_block_lost(image: &Path, up_to: u64) {
    let db = ChainDB::open_with_config(image, &ImmutableConfig::default(), K).unwrap();
    let missing: Vec<u64> = (1..=up_to)
        .filter(|i| db.get_block(&make_hash(*i)).unwrap().is_none())
        .collect();
    assert!(
        missing.is_empty(),
        "blocks lost across the crash: {missing:?}"
    );
}

/// Control: without a WAL rewrite every block survives.
#[test]
fn crash_after_flush_without_compaction_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let db = flushed_store(dir.path());
    copy_dir(dir.path(), &image.path().join("db"));
    drop(db);
    assert_no_block_lost(&image.path().join("db"), BLOCKS);
}

/// The WAL is compacted right after the flush, with the flushed blocks still
/// unsynced in the chunk's write buffer.
#[test]
fn crash_after_wal_compaction_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let mut db = flushed_store(dir.path());
    db.compact_volatile_wal();
    copy_dir(dir.path(), &image.path().join("db"));
    drop(db);
    assert_no_block_lost(&image.path().join("db"), BLOCKS);
}

/// A durable removal of a block rewrites the WAL: another path that drops the
/// flushed blocks' entries.
#[test]
fn crash_after_durable_volatile_removal_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let mut db = flushed_store(dir.path());
    db.remove_volatile_blocks_durable(&[make_hash(BLOCKS)]);
    copy_dir(dir.path(), &image.path().join("db"));
    drop(db);
    // The removed tip block is gone by request; every other one must survive.
    assert_no_block_lost(&image.path().join("db"), BLOCKS - 1);
}
