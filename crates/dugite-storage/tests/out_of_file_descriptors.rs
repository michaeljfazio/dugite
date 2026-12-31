//! How many file descriptors a lookup in the ImmutableDB needs, and what happens
//! when there is none. The limit is the process's, so this file has one test.
//!
//! A lookup that finds no descriptor stops the node, as in cardano-node, so what
//! a peer can make the node open at a time must be small and fixed.

use std::fs::File;
use std::os::fd::AsRawFd;

use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_storage::{ChainDB, ImmutableConfig};

fn hash(n: u64) -> Hash32 {
    let mut h = [0u8; 32];
    h[..8].copy_from_slice(&n.to_be_bytes());
    Hash32::from_bytes(h)
}

fn set_soft_limit(cur: libc::rlim_t) -> libc::rlim_t {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls get a valid pointer to an `rlimit` that lives on.
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
        let before = std::mem::replace(&mut limit.rlim_cur, cur);
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
        before
    }
}

type Read = fn(&ChainDB) -> bool;

/// Each lookup, on finished chunks; `true`: it found what it was asked for.
const LOOKUPS: [(&str, Read); 6] = [
    ("point, over a chunk boundary", |db| {
        db.get_next_block_after_point(SlotNo(95), &hash(19))
            .is_ok_and(|b| b.is_some())
    }),
    ("slot", |db| {
        db.get_next_block_after_slot(SlotNo(110))
            .is_ok_and(|b| b.is_some())
    }),
    ("range over three chunks", |db| {
        db.get_blocks_in_slot_range(SlotNo(5), SlotNo(290))
            .is_ok_and(|b| b.len() == 58)
    }),
    ("count", |db| {
        db.count_selected_blocks_in_slot_range(5, 290)
            .is_ok_and(|n| n == 58)
    }),
    ("hash", |db| {
        db.get_block(&hash(25)).is_ok_and(|b| b.is_some())
    }),
    ("slot of a hash", |db| {
        db.canonical_point_slot(&hash(25))
            .is_ok_and(|s| s.is_some())
    }),
];

#[test]
fn a_lookup_needs_one_descriptor_at_a_time_and_none_left_is_a_storage_failure() {
    for (what, read) in LOOKUPS {
        let dir = tempfile::tempdir().unwrap();
        let mut db =
            ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), 10).unwrap();
        for n in 1..=90 {
            let mut cbor = vec![0x82, 0x01];
            cbor.resize(500, n as u8);
            db.add_block(hash(n), SlotNo(n * 5), BlockNo(n), hash(n - 1), cbor)
                .unwrap();
        }
        assert_eq!(
            db.shown().flush_to_immutable_batch_retain(10, 100).unwrap(),
            80
        );

        // The lowest free descriptor: the next file opened gets it.
        let free = File::open(dir.path()).unwrap().as_raw_fd() as libc::rlim_t;
        let normal = set_soft_limit(free + 1);
        let with_one = read(&db);
        let noted_with_one = db.storage_failure().borrow().clone();
        set_soft_limit(free);
        let with_none = read(&db);
        set_soft_limit(normal);

        assert!(with_one, "{what}: one descriptor is enough");
        assert_eq!(noted_with_one, None, "{what}");
        assert!(!with_none, "{what}: none is left");
        let noted = db.storage_failure().borrow().clone();
        let failure = noted.as_ref().and_then(|c| c.unreadable());
        let failure = failure.unwrap_or_else(|| panic!("{what}: not noted"));
        assert!(failure.out_of_file_descriptors(), "{what}: {failure}");
    }
}
