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

fn wal_len(root: &Path) -> u64 {
    std::fs::metadata(root.join("volatile").join("volatile-wal.bin"))
        .unwrap()
        .len()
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
    let before = wal_len(dir.path());
    db.compact_volatile_wal();
    assert!(
        wal_len(dir.path()) < before,
        "the compaction must have rewritten the WAL (the hold released)"
    );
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
    let before = wal_len(dir.path());
    db.remove_volatile_blocks_durable(&[make_hash(BLOCKS)]);
    assert!(
        wal_len(dir.path()) < before,
        "the removal must have rewritten the WAL (the hold released)"
    );
    copy_dir(dir.path(), &image.path().join("db"));
    drop(db);
    // The removed tip block is gone by request; every other one must survive.
    assert_no_block_lost(&image.path().join("db"), BLOCKS - 1);
}

fn praos_header(n: u64) -> dugite_primitives::block::BlockHeader {
    use dugite_primitives::block::{
        BlockHeader, HeaderProtocol, OperationalCert, ProtocolVersion, VrfOutput,
    };
    BlockHeader {
        header_hash: make_hash(n),
        prev_hash: make_hash(n - 1),
        issuer_vkey: vec![],
        vrf_vkey: vec![],
        vrf_result: VrfOutput {
            output: vec![],
            proof: vec![],
        },
        block_number: BlockNo(n),
        slot: SlotNo(n * 10),
        epoch_nonce: Hash32::ZERO,
        body_size: 0,
        body_hash: Hash32::ZERO,
        operational_cert: OperationalCert {
            hot_vkey: vec![],
            sequence_number: 0,
            kes_period: 0,
            sigma: vec![],
        },
        protocol_version: ProtocolVersion {
            major: 10,
            minor: 0,
        },
        kes_signature: vec![],
        nonce_vrf_output: vec![],
        nonce_vrf_proof: vec![],
        header_protocol: HeaderProtocol::Praos,
        prev_nonce: None,
    }
}

/// An append that crosses the compaction slack compacts the WAL, and only after
/// the flushed blocks are durable in the ImmutableDB. `append` is the entry
/// point under test; it appends block 11.
fn append_triggered_compaction_loses_nothing(append: impl FnOnce(&mut ChainDB, Hash32, Vec<u8>)) {
    let dir = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let mut db = flushed_store(dir.path());
    // Any WAL growth now crosses the slack.
    db.set_volatile_wal_compaction_slack(0);
    let before = wal_len(dir.path());
    append(&mut db, make_hash(BLOCKS + 1), b"block-11".to_vec());
    // Compaction dropped the 7 flushed entries (and appended block 11).
    assert!(
        wal_len(dir.path()) < before,
        "the append must have compacted the WAL: {} !< {before}",
        wal_len(dir.path())
    );
    copy_dir(dir.path(), &image.path().join("db"));
    drop(db);
    assert_no_block_lost(&image.path().join("db"), BLOCKS + 1);
}

#[test]
fn append_compaction_via_add_block_loses_nothing() {
    append_triggered_compaction_loses_nothing(|db, hash, cbor| {
        db.add_block(
            hash,
            SlotNo((BLOCKS + 1) * 10),
            BlockNo(BLOCKS + 1),
            make_hash(BLOCKS),
            cbor,
        )
        .unwrap();
    });
}

#[test]
fn append_compaction_via_add_block_with_header_loses_nothing() {
    append_triggered_compaction_loses_nothing(|db, hash, cbor| {
        db.add_block_with_header(
            hash,
            SlotNo((BLOCKS + 1) * 10),
            BlockNo(BLOCKS + 1),
            make_hash(BLOCKS),
            cbor,
            praos_header(BLOCKS + 1),
        )
        .unwrap();
    });
}

#[test]
fn append_compaction_via_add_blocks_batch_loses_nothing() {
    append_triggered_compaction_loses_nothing(|db, hash, cbor| {
        db.add_blocks_batch(vec![(
            hash,
            SlotNo((BLOCKS + 1) * 10),
            BlockNo(BLOCKS + 1),
            make_hash(BLOCKS),
            cbor,
        )])
        .unwrap();
    });
}
