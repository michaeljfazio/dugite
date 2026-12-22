//! Applying a certificate transaction must cost what the transaction touches, not what the
//! chain holds: a block full of cheap ones took up to 19 seconds on a mainnet-sized ledger,
//! because every registry was collected again after each of them (#1898).
//!
//! Counted in bytes allocated by `apply_block(ValidateAll)` itself, not in time. A persistent
//! map copies one path per change, a few KiB that grow with the logarithm of its size; a copied
//! or rebuilt registry of 100 000 entries is megabytes, whoever copies it (a shared `Arc` that
//! is still held copies too). This file is its own binary because it replaces the global
//! allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

#[path = "common/cert_block.rs"]
mod cert_block;
use cert_block::*;
use dugite_ledger::LedgerState;

struct Counting;

static BYTES: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is forwarded to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Bytes allocated per tx of `kind`: a block of five less a block of one, over the four more, so
/// that what a block allocates once is not in it. A block with the kind's first tx goes first,
/// for the copies that a cloned ledger makes on its first change.
///
/// Each block's count is the smallest of three, each on its own clone of the ledger. The witness
/// checks run on rayon's global pool, which the process's first block starts. Its threads
/// allocate about 4 KiB each as they come up, on a loaded machine still while the next block is
/// counted, and a dozen of them outweigh the four txs. Each starts once, so they cannot weigh on
/// all three counts; what applying a block costs is in every one.
fn bytes_per_tx(ls: &LedgerState, kind: Kind) -> usize {
    let (mut one, mut five) = (usize::MAX, usize::MAX);
    for _ in 0..3 {
        let mut ls = ls.clone();
        apply(&mut ls, vec![kind.1(0)]).unwrap_or_else(|e| panic!("{}: {e}", kind.0));
        let mut block = |submitters: std::ops::Range<u32>| {
            let txs = submitters.map(kind.1).collect();
            let before = BYTES.load(Ordering::Relaxed);
            apply(&mut ls, txs).unwrap_or_else(|e| panic!("{}: {e}", kind.0));
            BYTES.load(Ordering::Relaxed) - before
        };
        one = one.min(block(1..2));
        five = five.min(block(2..7));
    }
    five.saturating_sub(one) / 4
}

#[test]
fn a_tx_of_a_block_costs_as_much_with_1k_as_with_100k_of_everything() {
    // Less than one byte per entry of the large ledger, and room for the extra levels of the
    // persistent maps.
    const EXTRA: usize = 64 * 1024;
    let (small, large) = (ledger(Size::uniform(1_000)), ledger(Size::uniform(100_000)));
    let mut over = Vec::new();
    for kind in KINDS {
        let at_1k = bytes_per_tx(&small, kind);
        let at_100k = bytes_per_tx(&large, kind);
        println!("{}: {at_1k} B with 1k, {at_100k} B with 100k", kind.0);
        assert!(at_1k > 0, "{} is measured", kind.0);
        if at_100k > at_1k + EXTRA {
            over.push(format!("{}: {at_1k} B -> {at_100k} B", kind.0));
        }
    }
    assert!(over.is_empty(), "work grows with the chain: {over:#?}");
}
