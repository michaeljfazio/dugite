//! Every block appended to the ImmutableDB is visible to every lookup at once,
//! in chain order, whether its chunk is still being written or not (#1966).
//!
//! Haskell has one source for both: the index cache always holds the current
//! chunk, "by appending to the current chunk through the cache, we are sure the
//! current chunk info is never stale" (ouroboros-consensus 5.5.0.0
//! `ImmutableDB/Impl/Index/Cache.hs`), and a follower leaves the ImmutableDB for
//! the in-memory chain only when its point IS the ImmutableDB tip
//! (`ChainDB/Impl/Follower.hs`, `rollForwardImmutableDB`).
//!
//! No test here calls `persist()` before a lookup: a running node calls it at
//! shutdown only.

use std::path::Path;
use std::sync::{Arc, RwLock};

use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_storage::chain_db::ChainDBError;
use dugite_storage::{ChainDB, ImmutableConfig};

/// One block of the test chain.
#[derive(Clone, Debug, PartialEq, Eq)]
struct B {
    hash: Hash32,
    slot: u64,
    no: u64,
    cbor: Vec<u8>,
}

fn hash(n: u64) -> Hash32 {
    let mut h = [0u8; 32];
    h[..8].copy_from_slice(&n.to_be_bytes());
    Hash32::from_bytes(h)
}

/// Main block `no` at `slot`. Sizes differ so that some blocks end inside the
/// chunk writer's 8 KiB buffer and some do not.
fn main_block(no: u64, slot: u64) -> B {
    let mut cbor = vec![0x82, 0x01];
    cbor.extend(std::iter::repeat_n(no as u8, 40 + (no as usize % 7) * 700));
    B {
        hash: hash(no),
        slot,
        no,
        cbor,
    }
}

fn open(dir: &Path, k: usize) -> ChainDB {
    ChainDB::open_with_config(dir, &ImmutableConfig::default(), k).unwrap()
}

fn add(db: &mut ChainDB, b: &B, prev: Hash32) {
    db.add_block(b.hash, SlotNo(b.slot), BlockNo(b.no), prev, b.cbor.clone())
        .unwrap();
}

/// Add `blocks` on top of `prev`.
fn add_all(db: &mut ChainDB, mut prev: Hash32, blocks: &[B]) {
    for b in blocks {
        add(db, b, prev);
        prev = b.hash;
    }
}

fn got(r: (SlotNo, Hash32, Vec<u8>)) -> (u64, Hash32, Vec<u8>) {
    (r.0 .0, r.1, r.2)
}

fn want(b: &B) -> (u64, Hash32, Vec<u8>) {
    (b.slot, b.hash, b.cbor.clone())
}

/// Every lookup, over the whole of `chain`, which `db` must hold in this order.
fn assert_whole_chain_visible(db: &ChainDB, chain: &[B], when: &str) {
    // From genesis to the tip by point, as a ChainSync follower steps.
    let mut next = db.get_block_at_or_after_slot(SlotNo(0)).unwrap();
    for (i, b) in chain.iter().enumerate() {
        let n = got(next.unwrap_or_else(|| panic!("{when}: by point: block {i} missing")));
        assert_eq!((n.0, n.1), (b.slot, b.hash), "{when}: by point: block {i}");
        assert_eq!(n.2, b.cbor, "{when}: by point: bytes of block {i}");
        next = db
            .get_next_block_after_point(SlotNo(b.slot), &b.hash)
            .unwrap();
    }
    assert!(next.is_none(), "{when}: nothing follows the tip");

    for (i, b) in chain.iter().enumerate() {
        // The first block of each slot, and the first one after it.
        let first = chain.iter().find(|x| x.slot == b.slot).unwrap();
        let at = db
            .get_block_at_or_after_slot(SlotNo(b.slot))
            .unwrap()
            .map(got);
        assert_eq!(at, Some(want(first)), "{when}: at slot of block {i}");
        let after = chain.iter().find(|x| x.slot > b.slot).map(want);
        assert_eq!(
            db.get_next_block_after_slot(SlotNo(b.slot))
                .unwrap()
                .map(got),
            after,
            "{when}: after slot of block {i}"
        );
        assert_eq!(
            db.get_block(&b.hash).unwrap().as_ref(),
            Some(&b.cbor),
            "{when}: by hash: block {i}"
        );
    }

    // Slot ranges, among them ones that start and end inside the open chunk.
    let last = chain.len() - 1;
    for (from, to) in [(0, last), (last / 3, last / 2), (last / 2, last)] {
        let bytes: Vec<Vec<u8>> = chain
            .iter()
            .filter(|b| (chain[from].slot..=chain[to].slot).contains(&b.slot))
            .map(|b| b.cbor.clone())
            .collect();
        assert_eq!(
            db.get_blocks_in_slot_range(SlotNo(chain[from].slot), SlotNo(chain[to].slot))
                .unwrap(),
            bytes,
            "{when}: range {from}..={to}"
        );
    }
}

/// The case of the issue: 100 blocks, 60 of them flushed as a running node
/// flushes them, all in one chunk (k = 40, so 400 slots).
#[test]
fn flushed_blocks_are_visible_while_their_chunk_is_open() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path(), 40);
    let chain: Vec<B> = (1..=100).map(|n| main_block(n, n * 3)).collect();
    add_all(&mut db, hash(0), &chain);
    assert_eq!(
        db.shown().flush_to_immutable_batch_retain(40, 60).unwrap(),
        60
    );
    assert_eq!(db.volatile_block_count(), 40, "60 blocks left the volatile");
    assert_whole_chain_visible(&db, &chain, "one open chunk");
}

/// Flushed in batches over several chunks: at every step, including the ones
/// where a batch has just rolled to the next chunk.
#[test]
fn flushed_blocks_are_visible_at_every_step_over_chunk_rolls() {
    let dir = tempfile::tempdir().unwrap();
    // 100 slots a chunk, 25 blocks each, and one chunk without any block.
    let mut db = open(dir.path(), 10);
    let chain: Vec<B> = (1..=90)
        .map(|n| main_block(n, if n < 60 { n * 4 } else { n * 4 + 150 }))
        .collect();
    let mut prev = hash(0);
    for (i, b) in chain.iter().enumerate() {
        add(&mut db, b, prev);
        prev = b.hash;
        if i % 3 == 2 {
            db.shown().flush_to_immutable_batch_retain(10, 50).unwrap();
            assert_whole_chain_visible(&db, &chain[..=i], &format!("{} blocks", i + 1));
        }
    }
    assert!(dir.path().join("immutable/00004.chunk").exists());
}

/// Reopened in the middle of a chunk: what the last session wrote, before and
/// after this session appends to the same chunk and then rolls out of it.
#[test]
fn a_reopened_chunk_is_visible_before_and_after_appends() {
    let dir = tempfile::tempdir().unwrap();
    let chain: Vec<B> = (1..=90).map(|n| main_block(n, n * 2)).collect();
    {
        let mut db = open(dir.path(), 10);
        add_all(&mut db, hash(0), &chain[..30]);
        db.shown().flush_to_immutable_batch_retain(10, 50).unwrap();
        // A clean stop. The lookups below run in the next session.
        db.persist().unwrap();
    }
    let mut db = open(dir.path(), 10);
    assert_whole_chain_visible(&db, &chain[..30], "reopened");
    let mut prev = chain[29].hash;
    for (i, b) in chain.iter().enumerate().skip(30) {
        add(&mut db, b, prev);
        prev = b.hash;
        db.shown().flush_to_immutable_batch_retain(10, 50).unwrap();
        assert_whole_chain_visible(&db, &chain[..=i], &format!("{} blocks", i + 1));
    }
}

/// A Byron chain: an EBB opens every chunk and shares its slot with the first
/// main block, chunk 0 included. Reopened at every length, so also when the EBB
/// is the only block of the last chunk.
#[test]
fn a_chunk_that_starts_with_an_ebb_is_visible() {
    let mut chain = Vec::new();
    for epoch in 0..3u64 {
        chain.push(B {
            hash: hash(1_000 + epoch),
            slot: epoch * 20,
            no: epoch * 7,
            cbor: vec![0x82, 0x00, epoch as u8],
        });
        for i in 0..7 {
            chain.push(main_block(epoch * 7 + i + 1, epoch * 20 + i * 2));
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut prev = hash(0);
    for (i, b) in chain.iter().enumerate() {
        // k = 2, so 20 slots a chunk.
        let mut db = open(dir.path(), 2);
        assert_eq!(
            db.get_tip().point.hash().copied(),
            i.checked_sub(1).map(|p| chain[p].hash),
            "the tip after reopening at length {i}"
        );
        add(&mut db, b, prev);
        prev = b.hash;
        // Move everything, one block at a time.
        while db.shown().flush_to_immutable_batch_retain(0, 1).unwrap() > 0 {
            assert_whole_chain_visible(&db, &chain[..=i], &format!("length {}", i + 1));
        }
        db.persist().unwrap();
        drop(db);
        let db = open(dir.path(), 2);
        assert_whole_chain_visible(&db, &chain[..=i], &format!("reopened at {}", i + 1));
    }
}

/// A follower steps by point while another thread adds and flushes: each block
/// it is given is the child of the one before, up to the last.
#[test]
fn a_follower_sees_no_hole_while_blocks_are_flushed() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(RwLock::new(open(dir.path(), 10)));
    let chain: Vec<B> = (1..=1_500).map(|n| main_block(n, n * 2)).collect();
    let writer = {
        let (db, chain) = (db.clone(), chain.clone());
        std::thread::spawn(move || {
            let mut prev = hash(0);
            for b in &chain {
                {
                    let mut db = db.write().unwrap();
                    add(&mut db, b, prev);
                    db.shown().flush_to_immutable_batch_retain(10, 50).unwrap();
                }
                prev = b.hash;
                std::thread::yield_now();
            }
        })
    };
    let followers: Vec<_> = (0..3)
        .map(|_| {
            let (db, chain) = (db.clone(), chain.clone());
            std::thread::spawn(move || {
                let mut at: Option<usize> = None;
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
                while at != Some(chain.len() - 1) {
                    assert!(std::time::Instant::now() < deadline, "stuck at {at:?}");
                    let next = {
                        let db = db.read().unwrap();
                        match at {
                            None => db.get_block_at_or_after_slot(SlotNo(0)),
                            Some(i) => {
                                db.get_next_block_after_point(SlotNo(chain[i].slot), &chain[i].hash)
                            }
                        }
                        .unwrap()
                    };
                    let expected = at.map_or(0, |i| i + 1);
                    match next {
                        Some(n) => {
                            assert_eq!(got(n), want(&chain[expected]), "after {at:?}");
                            at = Some(expected);
                        }
                        None => std::thread::yield_now(),
                    }
                }
            })
        })
        .collect();
    writer.join().unwrap();
    for f in followers {
        f.join().unwrap();
    }
}

/// A chunk that cannot be read is an error for the lookups that need it, not a
/// hole in the chain they return.
#[test]
fn an_unreadable_chunk_is_an_error_not_a_hole() {
    for ext in ["secondary", "chunk"] {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open(dir.path(), 10);
        let chain: Vec<B> = (1..=70).map(|n| main_block(n, n * 5)).collect();
        add_all(&mut db, hash(0), &chain);
        assert_eq!(
            db.shown().flush_to_immutable_batch_retain(10, 60).unwrap(),
            60
        );
        // Blocks 20..=39 (slots 100..200) are in chunk 1.
        std::fs::remove_file(dir.path().join(format!("immutable/00001.{ext}"))).unwrap();

        let (b19, b39) = (&chain[18], &chain[38]);
        let what = format!("no .{ext}");
        assert!(
            db.get_next_block_after_point(SlotNo(b19.slot), &b19.hash)
                .is_err(),
            "{what}: the block after 19 by point"
        );
        assert!(
            db.get_next_block_after_slot(SlotNo(b19.slot)).is_err(),
            "{what}: the block after 19 by slot"
        );
        assert!(
            db.get_block_at_or_after_slot(SlotNo(b19.slot + 1)).is_err(),
            "{what}: the block at or after slot 96"
        );
        assert!(
            db.get_blocks_in_slot_range(SlotNo(0), SlotNo(1_000))
                .is_err(),
            "{what}: a range over the chunk"
        );
        assert!(
            db.count_selected_blocks_in_slot_range(0, 1_000).is_err(),
            "{what}: a count over the chunk"
        );
        // What does not need the chunk is still served.
        assert_eq!(
            db.get_next_block_after_slot(SlotNo(b39.slot))
                .unwrap()
                .map(got),
            Some(want(&chain[39])),
            "{what}: block 40"
        );
    }
}

/// "No successor in the ImmutableDB" means the ImmutableDB tip only when the
/// cursor is that tip. A stored block that the slot index does not have at the
/// cursor's slot is an error, not the oldest volatile block.
#[test]
fn a_cursor_that_is_not_the_immutable_tip_never_jumps_to_the_volatile_chain() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path(), 10);
    let chain: Vec<B> = (1..=30).map(|n| main_block(n, n * 2)).collect();
    add_all(&mut db, hash(0), &chain);
    assert_eq!(
        db.shown().flush_to_immutable_batch_retain(10, 50).unwrap(),
        20
    );
    // Block 5 with the slot of block 10, of the ImmutableDB tip and of one past it.
    for slot in [chain[9].slot, chain[19].slot, chain[19].slot + 1] {
        assert!(
            db.get_next_block_after_point(SlotNo(slot), &chain[4].hash)
                .is_err(),
            "slot {slot}"
        );
    }
    // The tip itself leads to the oldest volatile block.
    assert_eq!(
        db.get_next_block_after_point(SlotNo(chain[19].slot), &chain[19].hash)
            .unwrap()
            .map(got),
        Some(want(&chain[20]))
    );
}

/// The points offered for a deep intersection are the last blocks of the
/// finished chunks, nearest first; the chunk being written is not one of them
/// (its last block is the ImmutableDB tip, which is offered separately).
#[test]
fn historical_points_start_at_the_newest_finished_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path(), 10);
    let chain: Vec<B> = (1..=90).map(|n| main_block(n, n * 5)).collect();
    add_all(&mut db, hash(0), &chain);
    assert_eq!(
        db.shown().flush_to_immutable_batch_retain(10, 80).unwrap(),
        80
    );
    // The tip, block 80 at slot 400, opens chunk 4; chunks 3, 2 and 1 end with
    // blocks 79, 59 and 39.
    let points = db.get_immutable_historical_points(10);
    assert_eq!(
        points,
        [79usize, 59, 39]
            .map(|n| (chain[n - 1].slot, chain[n - 1].hash))
            .to_vec()
    );
}

/// Finalising a chunk fails while its primary index is written (#1751): the
/// chunk stays the one being written, every block in it stays visible, and nothing
/// is appended any more. The next start finalises it with the first append, so that
/// no chunk is left without its index.
#[test]
fn a_failed_primary_index_write_loses_no_block_and_the_next_start_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path(), 10);
    let chain: Vec<B> = (1..=25).map(|n| main_block(n, n * 5)).collect();
    let put = |db: &mut ChainDB, b: &B| {
        db.put_blocks_batch(&[(SlotNo(b.slot), &b.hash, BlockNo(b.no), &b.cbor, false)])
    };
    // Blocks 1..=19 are in chunk 0; block 20, at slot 100, opens chunk 1.
    for b in &chain[..19] {
        put(&mut db, b).unwrap();
    }
    // A directory in the place of the primary index makes its write fail.
    let primary = dir.path().join("immutable/00000.primary");
    std::fs::create_dir(&primary).unwrap();
    for attempt in 1..=2 {
        assert!(put(&mut db, &chain[19]).is_err(), "attempt {attempt}");
        assert_whole_chain_visible(&db, &chain[..19], &format!("failed roll {attempt}"));
    }
    std::fs::remove_dir(&primary).unwrap();
    assert!(put(&mut db, &chain[19]).is_err(), "the cause has passed");
    drop(db);
    let mut db = open(dir.path(), 10);
    assert_whole_chain_visible(&db, &chain[..19], "after the next start");
    for b in &chain[19..] {
        put(&mut db, b).unwrap();
    }
    assert_whole_chain_visible(&db, &chain, "after the rest");
    // Version byte, then one offset per slot of the chunk, the EBB slot and the
    // end: 4 bytes each.
    assert_eq!(std::fs::metadata(&primary).unwrap().len(), 1 + 4 * 102);
    db.persist().unwrap();
    drop(db);
    assert_whole_chain_visible(&open(dir.path(), 10), &chain, "reopened");
}

/// A chunk whose index lost its last entry, or whose bytes changed, is an error
/// as well: the lookups must not step over the block that is missing.
#[test]
fn a_damaged_chunk_is_an_error_not_a_hole() {
    for damage in ["index", "bytes"] {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open(dir.path(), 10);
        let chain: Vec<B> = (1..=70).map(|n| main_block(n, n * 5)).collect();
        add_all(&mut db, hash(0), &chain);
        assert_eq!(
            db.shown().flush_to_immutable_batch_retain(10, 60).unwrap(),
            60
        );
        // Blocks 20..=39 are in chunk 1; block 39 is its last one.
        let (b38, b39) = (&chain[37], &chain[38]);
        if damage == "index" {
            let path = dir.path().join("immutable/00001.secondary");
            let len = std::fs::metadata(&path).unwrap().len();
            let file = std::fs::OpenOptions::new().write(true).open(&path);
            file.unwrap().set_len(len - 56).unwrap();
        } else {
            let path = dir.path().join("immutable/00001.chunk");
            let mut bytes = std::fs::read(&path).unwrap();
            *bytes.last_mut().unwrap() ^= 1;
            std::fs::write(&path, bytes).unwrap();
        }
        assert!(
            db.get_next_block_after_point(SlotNo(b38.slot), &b38.hash)
                .is_err(),
            "{damage}: the block after 38 by point"
        );
        assert!(
            db.get_next_block_after_slot(SlotNo(b38.slot)).is_err(),
            "{damage}: the block after 38 by slot"
        );
        assert!(
            db.get_blocks_in_slot_range(SlotNo(b38.slot), SlotNo(b39.slot))
                .is_err(),
            "{damage}: a range over the block"
        );
    }
}

/// A flush that fails half-way moves the blocks before the failure and no other:
/// every lookup returns each block once, and the next start goes on from there.
#[test]
fn a_flush_that_failed_half_way_leaves_each_block_in_one_store() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path(), 10);
    let chain: Vec<B> = (1..=40).map(|n| main_block(n, n * 5)).collect();
    add_all(&mut db, hash(0), &chain);
    // Block 20, at slot 100, needs chunk 0 finalised, which fails.
    let primary = dir.path().join("immutable/00000.primary");
    std::fs::create_dir(&primary).unwrap();
    for attempt in 1..=2 {
        let err = db
            .shown()
            .flush_to_immutable_batch_retain(10, 50)
            .unwrap_err();
        match err {
            ChainDBError::PartlyFlushed { moved, .. } => assert_eq!((attempt, moved), (1, 19)),
            _ => assert_eq!(attempt, 2, "{err}"),
        }
        assert_whole_chain_visible(&db, &chain, &format!("failed flush {attempt}"));
        assert_eq!(db.volatile_block_count(), 21);
        assert_eq!(
            db.count_selected_blocks_in_slot_range(0, 1_000).unwrap(),
            chain.len()
        );
    }
    std::fs::remove_dir(&primary).unwrap();
    assert!(db.shown().flush_to_immutable_batch_retain(10, 50).is_err());
    drop(db);
    let mut db = open(dir.path(), 10);
    assert_whole_chain_visible(&db, &chain, "after the next start");
    assert_eq!(
        db.shown().flush_to_immutable_batch_retain(10, 50).unwrap(),
        11
    );
    assert_eq!(db.volatile_block_count(), 10);
    assert_whole_chain_visible(&db, &chain, "after the next flush");
}

/// A block of the chunk being written that an earlier session stored is read
/// from the file, and checked like any other.
#[test]
fn a_damaged_block_in_a_reopened_open_chunk_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let chain: Vec<B> = (1..=40).map(|n| main_block(n, n * 2)).collect();
    {
        let mut db = open(dir.path(), 10);
        add_all(&mut db, hash(0), &chain[..30]);
        assert_eq!(
            db.shown().flush_to_immutable_batch_retain(10, 50).unwrap(),
            20
        );
        db.persist().unwrap();
    }
    let mut db = open(dir.path(), 10);
    add_all(&mut db, chain[29].hash, &chain[30..]);
    assert_eq!(
        db.shown().flush_to_immutable_batch_retain(10, 50).unwrap(),
        10
    );
    let path = dir.path().join("immutable/00000.chunk");
    let mut bytes = std::fs::read(&path).unwrap();
    // The last byte of block 5.
    let end: usize = chain[..5].iter().map(|b| b.cbor.len()).sum();
    bytes[end - 1] ^= 1;
    std::fs::write(&path, bytes).unwrap();

    let failure = db.storage_failure();
    assert!(db
        .get_next_block_after_point(SlotNo(chain[2].slot), &chain[2].hash)
        .unwrap()
        .is_some());
    assert!(failure.borrow().is_none(), "control: block 4 is whole");
    let err = db
        .get_next_block_after_point(SlotNo(chain[3].slot), &chain[3].hash)
        .unwrap_err();
    assert!(err.to_string().contains("CRC32"), "{err}");
    let failure = failure.borrow().clone().expect("a storage failure");
    let failure = failure.unreadable().expect("unreadable");
    assert_eq!(Some(failure), err.storage_failure());
    let slot = chain[4].slot;
    assert_eq!(
        (failure.chunk, failure.first_slot, failure.last_slot),
        (0, slot, slot)
    );
}

type Read = fn(&ChainDB, &[B]);

/// Whatever reader meets the damage, it is noted, and the clean-shutdown marker
/// is not written: the next start must not trust the files.
#[test]
fn every_reader_notes_damage_and_no_clean_marker_follows() {
    let reads: [(&str, Read); 7] = [
        ("hash", |db, c| {
            assert!(db.get_block(&c[24].hash).unwrap().is_none())
        }),
        ("slot of a hash", |db, c| {
            assert!(db.canonical_point_slot(&c[24].hash).is_err())
        }),
        ("point", |db, c| {
            assert!(db
                .get_next_block_after_point(SlotNo(c[18].slot), &c[18].hash)
                .is_err())
        }),
        ("slot", |db, _| {
            assert!(db.get_next_block_after_slot(SlotNo(110)).is_err())
        }),
        ("range", |db, _| {
            assert!(db
                .get_blocks_in_slot_range(SlotNo(110), SlotNo(120))
                .is_err())
        }),
        ("count", |db, _| {
            assert!(db.count_selected_blocks_in_slot_range(110, 120).is_err())
        }),
        ("intersection points", |db, _| {
            db.get_immutable_historical_points(5);
        }),
    ];
    for (what, read) in reads {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open(dir.path(), 10);
        let chain: Vec<B> = (1..=70).map(|n| main_block(n, n * 5)).collect();
        add_all(&mut db, hash(0), &chain);
        assert_eq!(
            db.shown().flush_to_immutable_batch_retain(10, 60).unwrap(),
            60
        );
        let marker = dir.path().join("immutable/clean");

        // Neither a hash nor a point that is not stored is damage.
        let unknown = hash(1_000);
        assert!(db.get_block(&unknown).unwrap().is_none());
        assert!(db.canonical_point_slot(&unknown).unwrap().is_none());
        db.get_next_block_after_point(SlotNo(110), &unknown)
            .unwrap();
        db.get_next_block_after_point(SlotNo(111), &chain[21].hash)
            .unwrap_err();
        assert!(db.storage_failure().borrow().is_none(), "{what}: control");
        db.persist().unwrap();
        assert!(marker.exists(), "{what}: control: a clean stop");
        std::fs::remove_file(&marker).unwrap();

        for ext in ["secondary", "chunk"] {
            std::fs::remove_file(dir.path().join(format!("immutable/00001.{ext}"))).unwrap();
        }
        read(&db, &chain);
        let failure = db.storage_failure().borrow().clone();
        let chunk = failure.and_then(|f| f.unreadable().map(|f| f.chunk));
        assert_eq!(chunk, Some(1), "{what}");
        assert!(db.persist().is_err(), "{what}: nothing is written");
        assert!(!marker.exists(), "{what}: no clean marker");
    }
}

/// A chunk whose blocks are not in slot order cannot be searched by slot. It
/// opens, as it always did, and is an error to read from.
#[test]
fn a_chunk_out_of_slot_order_is_an_error_to_read_from() {
    let dir = tempfile::tempdir().unwrap();
    let chain: Vec<B> = (1..=70).map(|n| main_block(n, n * 5)).collect();
    {
        let mut db = open(dir.path(), 10);
        add_all(&mut db, hash(0), &chain);
        assert_eq!(
            db.shown().flush_to_immutable_batch_retain(10, 60).unwrap(),
            60
        );
        db.persist().unwrap();
    }
    // Swap the slots of the 3rd and the 4th block of chunk 1.
    let path = dir.path().join("immutable/00001.secondary");
    let mut index = std::fs::read(&path).unwrap();
    let slot = |i: usize| i * 56 + 48..i * 56 + 56;
    let third = index[slot(2)].to_vec();
    index.copy_within(slot(3), slot(2).start);
    index[slot(3)].copy_from_slice(&third);
    std::fs::write(&path, index).unwrap();

    let db = open(dir.path(), 10);
    let err = db.get_next_block_after_slot(SlotNo(120)).unwrap_err();
    assert!(err.to_string().contains("not in slot order"), "{err}");
    assert_eq!(err.storage_failure().map(|f| f.chunk), Some(1));
    // The chunks around it are still served.
    for i in [3, 45] {
        assert_eq!(
            db.get_next_block_after_slot(SlotNo(chain[i].slot))
                .unwrap()
                .map(got),
            Some(want(&chain[i + 1]))
        );
    }
}
