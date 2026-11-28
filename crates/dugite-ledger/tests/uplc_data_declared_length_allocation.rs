//! A deeply nested `Data` payload whose every level declares a huge length but holds a
//! single item must not make the decoder reserve memory per declared length (one `Vec`
//! per open level times "the bytes left in the input" is depth x input). See the
//! matching test in `dugite-serialization`. This binary holds ONE test because it
//! installs a counting global allocator.

use dugite_uplc::data::Data;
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

#[test]
fn nested_levels_declaring_huge_lengths_do_not_reserve_per_declared_length() {
    const DEPTH: usize = 16_000;
    let mut bytes = Vec::new();
    for _ in 0..DEPTH {
        bytes.extend_from_slice(&[0x9a, 0xff, 0xff, 0xff, 0xff]); // array(2^32 - 1)
    }
    bytes.push(0x00);
    let mut map_bytes = Vec::new();
    for _ in 0..DEPTH {
        map_bytes.extend_from_slice(&[0xba, 0xff, 0xff, 0xff, 0xff, 0x00]); // map(2^32 - 1), key 0
    }
    map_bytes.push(0x00);

    for (name, input) in [("arrays", bytes), ("maps", map_bytes)] {
        let base = LIVE.load(Ordering::SeqCst);
        PEAK.store(base, Ordering::SeqCst);
        let err = Data::from_cbor(&input).is_err();
        let peak = PEAK.load(Ordering::SeqCst).saturating_sub(base);
        assert!(err, "{name}: truncated payload must be rejected");
        assert!(
            peak <= 150 * input.len(),
            "{name}: peak allocation {peak} bytes for a {}-byte payload: \
             reservations are not bounded by the input",
            input.len()
        );
    }
}
