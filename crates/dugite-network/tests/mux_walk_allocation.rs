//! The mux boundary walk over a peer-controlled buffer must use bounded memory.
//!
//! A BlockFetch channel accepts up to 48 MiB of reassembly buffer from an
//! unauthenticated peer, and the walk is repeated whenever another chunk arrives. A
//! buffer of nested-array headers (`0x81`) or tags (`0xc0`) must not make the walk
//! keep a work-stack frame per byte. This binary installs a counting global
//! allocator and therefore holds ONE test.

use dugite_network::codec::try_decode_cbor_boundary;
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
fn walking_48_mib_of_nesting_headers_allocates_a_bounded_amount() {
    const LEN: usize = 48 * 1024 * 1024;
    for byte in [0x81u8, 0xC0, 0x9f, 0xa1] {
        let buf = vec![byte; LEN];
        let base = LIVE.load(Ordering::SeqCst);
        PEAK.store(base, Ordering::SeqCst);
        let start = std::time::Instant::now();
        let boundary = try_decode_cbor_boundary(&buf);
        let elapsed = start.elapsed();
        let peak = PEAK.load(Ordering::SeqCst).saturating_sub(base);
        assert_eq!(boundary, None, "byte {byte:#04x}");
        assert!(
            peak <= 64 * 1024,
            "byte {byte:#04x}: the walk allocated {peak} bytes for a {LEN}-byte buffer"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "byte {byte:#04x}: the walk took {elapsed:?}"
        );
    }
}
