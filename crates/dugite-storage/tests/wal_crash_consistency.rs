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
    db.remove_volatile_blocks_durable(&[make_hash(BLOCKS)])
        .unwrap();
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

/// A chunk roll between the first flush and the compaction: the second flush
/// appends into new chunks (a chunk is `10 * k` = 30 slots here), then the WAL
/// is compacted. The blocks of both flushes must survive a crash image.
#[test]
fn chunk_roll_between_flush_and_compaction_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let mut db = flushed_store(dir.path());
    for i in BLOCKS + 1..=BLOCKS + 3 {
        db.add_block(
            make_hash(i),
            SlotNo(i * 10),
            BlockNo(i),
            make_hash(i - 1),
            format!("block-{i}").into_bytes(),
        )
        .unwrap();
    }
    assert_eq!(db.flush_to_immutable().unwrap(), 3);
    let before = wal_len(dir.path());
    db.compact_volatile_wal();
    assert!(wal_len(dir.path()) < before);
    copy_dir(dir.path(), &image.path().join("db"));
    drop(db);
    assert_no_block_lost(&image.path().join("db"), BLOCKS + 3);
}

/// EVERY public `ChainDB` method that appends a block to the volatile store
/// (`grep -n "pub fn add_" crates/dugite-storage/src/chain_db.rs`: add_block,
/// add_block_with_header, add_self_forged_block,
/// add_self_forged_block_with_header, add_blocks_batch; `put_blocks_batch`
/// writes the ImmutableDB directly and never touches the WAL). A method added
/// there must be added here.
const APPEND_ENTRY_POINTS: [&str; 5] = [
    "add_block",
    "add_block_with_header",
    "add_self_forged_block",
    "add_self_forged_block_with_header",
    "add_blocks_batch",
];

/// Append block 11 (on top of block 10) through the named entry point.
fn append_block_11(db: &mut ChainDB, entry_point: &str) {
    let hash = make_hash(BLOCKS + 1);
    let slot = SlotNo((BLOCKS + 1) * 10);
    let number = BlockNo(BLOCKS + 1);
    let prev = make_hash(BLOCKS);
    let cbor = b"block-11".to_vec();
    let header = praos_header(BLOCKS + 1);
    match entry_point {
        "add_block" => {
            db.add_block(hash, slot, number, prev, cbor).unwrap();
        }
        "add_block_with_header" => {
            db.add_block_with_header(hash, slot, number, prev, cbor, header)
                .unwrap();
        }
        "add_self_forged_block" => {
            db.add_self_forged_block(hash, slot, number, prev, cbor)
                .unwrap();
        }
        "add_self_forged_block_with_header" => {
            db.add_self_forged_block_with_header(hash, slot, number, prev, cbor, header)
                .unwrap();
        }
        "add_blocks_batch" => {
            db.add_blocks_batch(vec![(hash, slot, number, prev, cbor)])
                .unwrap();
        }
        other => panic!("unknown append entry point {other}"),
    }
}

/// An append that crosses the compaction slack compacts the WAL, and only after
/// the flushed blocks are durable in the ImmutableDB: for each entry point,
/// compaction happens (the WAL shrinks) and a crash image loses nothing.
#[test]
fn every_append_entry_point_compacts_without_losing_blocks() {
    for name in APPEND_ENTRY_POINTS {
        let dir = tempfile::tempdir().unwrap();
        let image = tempfile::tempdir().unwrap();
        let mut db = flushed_store(dir.path());
        // Any WAL growth now crosses the slack.
        db.set_volatile_wal_compaction_slack(0);
        let before = wal_len(dir.path());
        append_block_11(&mut db, name);
        // Compaction dropped the 7 flushed entries (and appended block 11).
        assert!(
            wal_len(dir.path()) < before,
            "{name}: the append must have compacted the WAL: {} !< {before}",
            wal_len(dir.path())
        );
        copy_dir(dir.path(), &image.path().join("db"));
        drop(db);
        let reopened =
            ChainDB::open_with_config(&image.path().join("db"), &ImmutableConfig::default(), K)
                .unwrap();
        let missing: Vec<u64> = (1..=BLOCKS + 1)
            .filter(|i| reopened.get_block(&make_hash(*i)).unwrap().is_none())
            .collect();
        assert!(missing.is_empty(), "{name}: blocks lost: {missing:?}");
    }
}
