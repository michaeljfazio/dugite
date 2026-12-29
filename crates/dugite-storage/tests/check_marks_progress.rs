//! The check of every stored block says that it gets on, for a supervisor that asks
//! `/live` during a long start.
//!
//! The mark is one per process, and every other test that opens a database sets it.
//! `cargo test` runs the tests of one file in one process, so this file has one test.

use std::time::{Duration, Instant};

use dugite_primitives::hash::Hash32;
use dugite_storage::immutable_db::ImmutableDBError;
use dugite_storage::immutable_validation::GenesisStart;
use dugite_storage::{progress, ImmutableConfig, ImmutableDB};

/// `10 * k` of preprod.
const CHUNK_SIZE: u64 = 21_600;

/// The check refuses the chain because it does not follow the genesis it is given. So
/// the open ends in the check, and the marks of the steps after it (reading the
/// indexes, building the hash index) cannot stand in for the check's own.
#[test]
fn the_check_of_the_stored_blocks_marks_its_progress() {
    const PAUSE: Duration = Duration::from_millis(500);
    let dir = tempfile::tempdir().unwrap();
    store_the_first_preprod_block(dir.path());
    // As after an unclean stop: every stored block is checked.
    std::fs::remove_file(dir.path().join("clean")).unwrap();

    progress::mark();
    std::thread::sleep(PAUSE);
    assert!(progress::idle().unwrap() >= PAUSE, "control: no other mark");
    let opened_at = Instant::now();
    let refused = ImmutableDB::open_for_writing_checked(
        dir.path(),
        &ImmutableConfig::default(),
        CHUNK_SIZE,
        &GenesisStart {
            parents: vec![Hash32::from_bytes([1; 32])],
            byron_slots: 0,
        },
        |_, _| true,
        None,
    );
    let (idle, took) = (progress::idle().unwrap(), opened_at.elapsed());
    assert!(
        matches!(refused, Err(ImmutableDBError::NotThisChain { .. })),
        "control: the check ends the open"
    );
    // Without a mark of the check, `idle` is `took` and the whole pause.
    assert!(idle < took + PAUSE / 2, "{idle:?}, the open took {took:?}");
}

fn store_the_first_preprod_block(dir: &std::path::Path) {
    let blocks = include_str!("fixtures/preprod_chunk0/blocks.txt");
    let (hash, cbor) = blocks.lines().next().unwrap().split_once(' ').unwrap();
    let cbor: Vec<u8> = (0..cbor.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&cbor[i..i + 2], 16).unwrap())
        .collect();
    let mut db = ImmutableDB::open_for_writing(dir, CHUNK_SIZE).unwrap();
    // The boundary block of epoch 0.
    db.append_block(0, 0, &Hash32::from_hex(hash).unwrap(), &cbor, true)
        .unwrap();
    db.flush().unwrap();
}
