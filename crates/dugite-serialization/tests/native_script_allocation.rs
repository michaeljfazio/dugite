//! A deeply nested native script whose every level DECLARES a huge child count but
//! holds a single child must not make the decoder reserve memory per declared length.
//!
//! The decoder keeps one `Vec` per open nesting level. The recursive decoder it
//! replaced reserved `min(declared, bytes left in the input)` slots per level (a
//! harmless-looking hint for a flat decode), so a 2,816-byte transaction at depth 400
//! peaked at 22.4 MB, and one that fits `maxTxSize` reserved hundreds of megabytes.
//! The initial capacity must be a small constant, so the live allocation is linear in
//! the items actually read, i.e. O(input).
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

const DEPTH: usize = 1_000;

/// `DEPTH` nested `[1, array(2^32 - 1) [ ..` (`all` with four billion declared children
/// and one supplied), then one leaf. The input ends before the declared children
/// arrive, so every decode fails; the allocation measured is the work done on the way.
fn nested_declared_scripts(variant: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(DEPTH * 8 + 8);
    for _ in 0..DEPTH {
        match variant {
            // `[1, [<4e9 children>`
            0 => v.extend_from_slice(&[0x82, 0x01, 0x9a, 0xff, 0xff, 0xff, 0xff]),
            // `[3, 1, [<4e9 children>`
            _ => v.extend_from_slice(&[0x83, 0x03, 0x01, 0x9a, 0xff, 0xff, 0xff, 0xff]),
        }
    }
    v.extend_from_slice(&[0x82, 0x05, 0x01]);
    v
}

/// Tx `[body, witness_set{1: [script]}, ..]` for the era's wire shape.
fn tx(era_id: u16, script: &[u8]) -> Vec<u8> {
    // Alonzo .. Conway standalone txs are `[body, witness_set, is_valid, aux]`; Shelley..Mary
    // have no `isValid` (`ShelleyTx`).
    let has_is_valid = (4..=6).contains(&era_id);
    let mut v = vec![if has_is_valid { 0x84 } else { 0x83 }];
    v.extend_from_slice(&[0xa4, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x03, 0x00]);
    v.extend_from_slice(&[0xa1, 0x01, 0x81]);
    v.extend_from_slice(script);
    if has_is_valid {
        v.push(0xf5);
    }
    v.push(0xf6);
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
fn native_script_levels_declaring_huge_lengths_do_not_reserve_per_declared_length() {
    for era_id in [1u16, 4, 5, 6] {
        for variant in 0..2 {
            let bytes = tx(era_id, &nested_declared_scripts(variant));
            let input_len = bytes.len();
            let mut error = None;
            let peak = peak_during(|| {
                error = decode_transaction(era_id, &bytes).err();
            });
            let error = error.unwrap_or_else(|| {
                panic!("era {era_id} variant {variant}: truncated script must be rejected")
            });
            eprintln!("era {era_id} variant {variant}: peak {peak} for {input_len} bytes: {error}");
            // The decode must have got as far as opening the script levels (each open
            // level allocates a frame), or the bound below would hold vacuously.
            assert!(
                peak >= 8 * input_len,
                "era {era_id} variant {variant}: decode failed before reaching the script \
                 ({peak} bytes peak): {error}"
            );
            // A generous constant factor for the per-level frame and its Vec; a
            // reservation per declared length would be thousands of times the input.
            assert!(
                peak <= 150 * input_len,
                "era {era_id} variant {variant}: peak allocation {peak} bytes for a \
                 {input_len}-byte transaction ({}x): reservations are not bounded by \
                 the input",
                peak / input_len
            );
        }
    }
}
