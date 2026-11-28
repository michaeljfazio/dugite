//! A deeply nested payload whose every level DECLARES a huge length but holds a single
//! item must not make the decoder reserve memory per declared length.
//!
//! The decoders keep one `Vec` per open nesting level. If each one reserved up to the
//! number of bytes left in the input (a harmless-looking hint for a flat decode),
//! 16,000 levels would reserve 16,000 times the input from an 80 KB transaction. The
//! initial capacity must be a small constant, so the live allocation is linear in the
//! items actually read, i.e. O(input).
//!
//! This binary installs a counting global allocator and therefore holds ONE test.

use dugite_serialization::decode_transaction;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let now = LIVE.fetch_add(l.size(), Ordering::SeqCst) + l.size();
        PEAK.fetch_max(now, Ordering::SeqCst);
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Ordering::SeqCst);
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        if new >= l.size() {
            let now = LIVE.fetch_add(new - l.size(), Ordering::SeqCst) + (new - l.size());
            PEAK.fetch_max(now, Ordering::SeqCst);
        } else {
            LIVE.fetch_sub(l.size() - new, Ordering::SeqCst);
        }
        System.realloc(p, l, new)
    }
}

#[global_allocator]
static A: Counting = Counting;

const DEPTH: usize = 16_000;

/// `DEPTH` nested `array(2^32 - 1)` headers, each holding only the next level, and a
/// leaf. Each level declares four billion items and supplies one.
fn nested_declared_arrays() -> Vec<u8> {
    let mut v = Vec::with_capacity(DEPTH * 5 + 1);
    for _ in 0..DEPTH {
        v.extend_from_slice(&[0x9a, 0xff, 0xff, 0xff, 0xff]);
    }
    v.push(0x00);
    v
}

/// Same shape with maps: `map(2^32 - 1)` whose first key is `0` and whose value is the
/// next level.
fn nested_declared_maps() -> Vec<u8> {
    let mut v = Vec::with_capacity(DEPTH * 6 + 1);
    for _ in 0..DEPTH {
        v.extend_from_slice(&[0xba, 0xff, 0xff, 0xff, 0xff, 0x00]);
    }
    v.push(0x00);
    v
}

/// Conway tx `[body, witness_set, true, aux]` with the given witness-set and aux CBOR.
fn tx(witness: &[u8], aux: &[u8]) -> Vec<u8> {
    let mut v = vec![0x84];
    // body: {0: [], 1: [], 2: 0}
    v.extend_from_slice(&[0xa3, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00]);
    v.extend_from_slice(witness);
    v.push(0xf5);
    v.extend_from_slice(aux);
    v
}

/// Peak live bytes above the start while `f` runs.
fn peak_during(f: impl FnOnce()) -> usize {
    let base = LIVE.load(Ordering::SeqCst);
    PEAK.store(base, Ordering::SeqCst);
    f();
    PEAK.load(Ordering::SeqCst).saturating_sub(base)
}

#[test]
fn nested_levels_declaring_huge_lengths_do_not_reserve_per_declared_length() {
    // Each case: (name, tx bytes). Every decode fails (the input ends before the
    // declared items arrive); the allocation measured is the work done on the way.
    let arrays = nested_declared_arrays();
    let maps = nested_declared_maps();
    let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();
    // Metadata `{1: <payload>}`.
    for (n, p) in [("metadata arrays", &arrays), ("metadata maps", &maps)] {
        let mut aux = vec![0xa1, 0x01];
        aux.extend_from_slice(p);
        cases.push((n, tx(&[0xa0], &aux)));
    }
    // Witness-set plutus data `{4: [<payload>]}` and a redeemer `{5: [[0,0,<payload>,[1,1]]]}`.
    for (n, p) in [("datum arrays", &arrays), ("datum maps", &maps)] {
        let mut ws = vec![0xa1, 0x04, 0x81];
        ws.extend_from_slice(p);
        cases.push((n, tx(&ws, &[0xf6])));
    }
    let mut ws = vec![0xa1, 0x05, 0x81, 0x84, 0x00, 0x00];
    ws.extend_from_slice(&arrays);
    cases.push(("redeemer arrays", tx(&ws, &[0xf6])));

    for (name, bytes) in cases {
        let input_len = bytes.len();
        let mut result_is_err = false;
        let peak = peak_during(|| {
            result_is_err = decode_transaction(6, &bytes).is_err();
        });
        assert!(result_is_err, "{name}: truncated payload must be rejected");
        // A generous constant factor for the per-level frame and its Vec; a reservation
        // per declared length would be thousands of times the input.
        assert!(
            peak <= 150 * input_len,
            "{name}: peak allocation {peak} bytes for a {input_len}-byte transaction \
             ({}x): reservations are not bounded by the input",
            peak / input_len
        );
    }
}
