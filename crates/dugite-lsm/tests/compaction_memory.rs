//! What a compaction holds in memory, counted in bytes allocated and not yet
//! freed by the thread that runs it. That is the same on every machine, which
//! the resident set size is not.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use dugite_lsm::{Key, LsmConfig, LsmTree, Value};

struct Counting;

thread_local! {
    static HELD: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

fn count(bytes: isize) {
    // Not when the thread is ending.
    let _ = HELD.try_with(|held| {
        held.set(held.get() + bytes);
        let _ = PEAK.try_with(|peak| peak.set(peak.get().max(held.get())));
    });
}

// SAFETY: every call is passed on to the system allocator unchanged. Counting
// allocates nothing: the thread locals are constants without a destructor.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size() as isize);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count(-(layout.size() as isize));
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The most that `f` holds beyond what is held when it starts.
fn peak_of(f: impl FnOnce()) -> usize {
    let before = HELD.get();
    PEAK.set(before);
    f();
    (PEAK.get() - before) as usize
}

const VALUE: usize = 500;

/// The peak of a compaction of `entries` entries in four runs, with the flush of
/// a single entry that sets it off.
fn peak_of_a_compaction(entries: u32) -> usize {
    let dir = tempfile::tempdir().unwrap();
    let config = LsmConfig {
        memtable_size: usize::MAX,
        fsync: false,
        ..LsmConfig::default()
    };
    let mut tree = LsmTree::open(dir.path(), config).unwrap();
    // As the UTxO store's keys: 36 bytes. The runs overlap in their key ranges.
    let key = |n: u32| {
        let mut key = [0u8; 36];
        key[..4].copy_from_slice(&n.to_be_bytes());
        Key::from(key)
    };
    for run in 0..3 {
        for n in (run..entries).step_by(3) {
            tree.insert(&key(n), &Value::from([run as u8; VALUE]))
                .unwrap();
        }
        tree.flush().unwrap();
    }
    tree.insert(&key(entries), &Value::from([9; VALUE]))
        .unwrap();
    let compactions = || tree.timings().compaction.read().count;
    assert_eq!(compactions(), 0);
    let peak = peak_of(|| tree.flush().unwrap());
    assert_eq!(tree.timings().compaction.read().count, 1);
    assert!(tree.get(&key(entries / 2)).unwrap().is_some());
    peak
}

/// A compaction holds a few pages, and for each entry the 16 bytes that the
/// bloom filter is built from and the filter itself, but no keys and values.
#[test]
fn a_compaction_does_not_hold_its_entries() {
    const PAGES: usize = 2 * 1024 * 1024;
    // 16 bytes of hash, the 10 bits of the filter, and a share of the output's index: a
    // page of 7 entries has an index entry of 24 bytes, in a `Vec` with room for up to
    // twice as many, and a first key of 52. That is up to 32 bytes; a key for every entry
    // would be 52 more.
    const PER_ENTRY: usize = 40;
    let (few, many) = (10_000, 60_000);
    let (small, large) = (peak_of_a_compaction(few), peak_of_a_compaction(many));
    let data = many as usize * VALUE;
    assert!(
        large < PAGES + many as usize * PER_ENTRY,
        "a compaction of {data} bytes held {large}"
    );
    let more = large.saturating_sub(small);
    assert!(
        more < (many - few) as usize * PER_ENTRY,
        "{few} entries: {small} bytes, {many} entries: {large}"
    );
}
