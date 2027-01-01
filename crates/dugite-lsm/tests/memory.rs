//! What a compaction, and opening a store, hold in memory, counted in bytes
//! allocated and not yet freed by the thread that does it. That is the same on
//! every machine, which the resident set size is not.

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

/// A store of `entries` entries in one run, which a compaction of four runs has
/// just written, and the peak of that compaction with the flush of a single entry
/// that set it off.
fn compacted(entries: u32) -> (tempfile::TempDir, LsmTree, usize) {
    let dir = tempfile::tempdir().unwrap();
    let config = LsmConfig {
        memtable_size: usize::MAX,
        ..config()
    };
    let mut tree = LsmTree::open(dir.path(), config).unwrap();
    // As the UTxO store's keys: 36 bytes. The runs overlap in their key ranges.
    let key = |n: u32| {
        let mut key = [0u8; 36];
        key[..4].copy_from_slice(&n.to_be_bytes());
        Key::from(key)
    };
    for run in 0..3 {
        for n in (run..entries - 1).step_by(3) {
            tree.insert(&key(n), &Value::from([run as u8; VALUE]))
                .unwrap();
        }
        tree.flush().unwrap();
    }
    tree.insert(&key(entries - 1), &Value::from([9; VALUE]))
        .unwrap();
    assert_eq!(tree.timings().compaction.read().count, 0);
    let peak = peak_of(|| tree.flush().unwrap());
    assert_eq!(tree.timings().compaction.read().count, 1);
    assert!(tree.get(&key(entries / 2)).unwrap().is_some());
    (dir, tree, peak)
}

fn config() -> LsmConfig {
    LsmConfig {
        fsync: false,
        // The flush that sets a compaction off does all of it.
        merge_work_per_write: usize::MAX,
        ..LsmConfig::default()
    }
}

/// Room for a few decoded pages of each run.
const PAGES: usize = 2 * 1024 * 1024;
/// For each entry, a compaction holds the 16 bytes of hash that it builds the bloom
/// filter from, the filter's 10 bits, and its share of the output's index: a page of
/// 7 entries has an index entry of 24 bytes, in a `Vec` with room for up to twice as
/// many, and a first key of 52. That is up to 32 bytes; a key for every entry would
/// be 52 more.
const PER_COMPACTED_ENTRY: usize = 40;
/// Opening a run needs no hashes, but holds the index and the filter twice while it
/// decodes their files: about 20 bytes.
const PER_OPENED_ENTRY: usize = 32;
/// The least there can be for `MANY` entries: the hashes for a compaction, and the
/// filter, at 10 bits for each entry, for an open run.
const LEAST_COMPACTED: usize = MANY as usize * 16;
const LEAST_OPENED: usize = MANY as usize * 10 / 8;
const FEW: u32 = 10_000;
const MANY: u32 = 60_000;

/// `small` and `large` are the peaks with `FEW` and `MANY` entries. `least` is what
/// `large` cannot be below: only this thread is counted, so work that moved to
/// another one, or a counter that counts nothing, would keep every upper bound.
fn assert_no_entries_are_held(
    what: &str,
    least: usize,
    per_entry: usize,
    small: usize,
    large: usize,
) {
    let data = MANY as usize * VALUE;
    println!("{what}: {FEW} entries: {small} bytes, {MANY} entries: {large}");
    assert!(
        large >= least,
        "{what}: only {large} bytes counted, and it must hold {least}"
    );
    assert!(
        large < PAGES + MANY as usize * per_entry,
        "{what}: {large} bytes held for {data} bytes of values"
    );
    assert!(
        large.saturating_sub(small) < (MANY - FEW) as usize * per_entry,
        "{what}: {FEW} entries: {small} bytes, {MANY} entries: {large}"
    );
}

/// A compaction holds a few pages, and a few bytes for each entry, but no keys
/// and values.
#[test]
fn a_compaction_does_not_hold_its_entries() {
    let [small, large] = [FEW, MANY].map(|n| compacted(n).2);
    assert_no_entries_are_held(
        "compaction",
        LEAST_COMPACTED,
        PER_COMPACTED_ENTRY,
        small,
        large,
    );
}

/// Nor does opening a store, which reads all of every run: whichever way it is
/// opened or restored.
///
/// Not noticed here: an open that keeps the filter on this thread and only reads the
/// pages on another one. What that thread holds would not be counted.
#[test]
fn opening_a_store_does_not_hold_its_entries() {
    let peaks = [FEW, MANY].map(|n| {
        let (dir, mut tree, _) = compacted(n);
        tree.save_snapshot("s", "").unwrap();
        drop(tree);
        let dir = dir.path();
        let mut open = None;
        let plain = peak_of(|| open = Some(LsmTree::open(dir, config()).unwrap()));
        let mut open = open.unwrap();
        let restore = peak_of(|| open.restore_from_snapshot("s").unwrap());
        drop(open);
        [
            ("open", plain),
            ("restore_from_snapshot", restore),
            (
                "open_snapshot_read_only",
                peak_of(|| drop(LsmTree::open_snapshot_read_only(dir, "s").unwrap())),
            ),
            (
                "open_snapshot",
                peak_of(|| drop(LsmTree::open_snapshot(dir, "s").unwrap())),
            ),
        ]
    });
    for ((what, small), (_, large)) in peaks[0].into_iter().zip(peaks[1]) {
        assert_no_entries_are_held(what, LEAST_OPENED, PER_OPENED_ENTRY, small, large);
    }
}
