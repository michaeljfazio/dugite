//! A work counter for the flat decoder, compiled into this crate's own unit tests only
//! (`cfg(test)`).
//!
//! A normal build sees an empty `#[inline(always)]` function and nothing else, so the
//! decoder's code and speed are those of a build without this file. It is not behind a
//! cargo feature on purpose: feature unification would let a counting build reach the node
//! binary. `cfg(test)` is set only when this crate itself is compiled as a test harness,
//! which nothing else links.
//!
//! In a test build [`step`] counts one unit of work on the calling thread, and the crate's
//! allocator counts allocation calls on the calling thread. The decoder calls [`step`] for
//! every bit it reads, every constant value node it builds, every list element, every
//! universe-tag atom it parses and every type node a type walk ([`super::term::uni_size`],
//! [`super::term::collect_type_atoms`]) visits. A test reads both tallies with `counts`
//! (defined only in a test build) and asserts how they grow with the input, which does not vary with host load as a
//! wall-clock ratio does.

/// One unit of decoder work. A no-op outside this crate's unit tests.
#[cfg(not(test))]
#[inline(always)]
pub(crate) fn step() {}

/// One pair of type nodes compared by `TypeTag::eq`. A no-op outside this crate's unit tests.
///
/// A tally of its own, apart from [`step`]: the decoder's tallies do not count type equality
/// (see `depth_work_tests`), and a builtin's type check is asserted on this one alone.
#[cfg(not(test))]
#[inline(always)]
pub(crate) fn type_eq_step() {}

#[cfg(test)]
pub(crate) use counting::*;

#[cfg(test)]
mod counting {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static STEPS: Cell<u64> = const { Cell::new(0) };
        static ALLOCS: Cell<u64> = const { Cell::new(0) };
        static TYPE_EQ_STEPS: Cell<u64> = const { Cell::new(0) };
    }

    /// One pair of type nodes compared by `TypeTag::eq`, on the calling thread.
    #[inline]
    pub(crate) fn type_eq_step() {
        TYPE_EQ_STEPS.with(|s| s.set(s.get() + 1));
    }

    /// Pairs of type nodes `TypeTag::eq` has compared on this thread so far.
    pub(crate) fn type_eq_steps() -> u64 {
        TYPE_EQ_STEPS.with(Cell::get)
    }

    /// One unit of decoder work, on the calling thread.
    #[inline]
    pub(crate) fn step() {
        STEPS.with(|s| s.set(s.get() + 1));
    }

    /// Steps and allocation calls made on this thread so far.
    pub(crate) fn counts() -> (u64, u64) {
        (STEPS.with(Cell::get), ALLOCS.with(Cell::get))
    }

    /// The system allocator, counting allocation calls (`alloc` and `realloc`) per thread.
    struct Counting;

    // SAFETY: every call is forwarded unchanged to `System`; the counter is a thread-local
    // `Cell` with a const initialiser and no destructor, so touching it never allocates.
    #[allow(unsafe_code)]
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let _ = ALLOCS.try_with(|a| a.set(a.get() + 1));
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            let _ = ALLOCS.try_with(|a| a.set(a.get() + 1));
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }

    #[global_allocator]
    static COUNTING: Counting = Counting;
}
