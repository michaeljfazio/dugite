//! How long flushes and compactions take.
//!
//! Both run inside a write to the tree: the caller of `insert`, `delete`,
//! `apply_batch`, `flush` or `save_snapshot` waits for them, and so does
//! whoever waits for a lock that caller holds. Nothing here changes what the
//! tree does; it only measures.
//!
//! Not measured: the time a writer waits for a lock before it reaches the tree,
//! and a flush or compaction that fails.
//!
//! Each tree has its own [`Timings`]; every tree of the process also adds to
//! [`PROCESS`], which a metrics page can read without holding a tree.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// A write that waited at least this long for a flush and its part of a compaction is
/// logged at INFO.
pub const SLOW: Duration = Duration::from_secs(1);

/// A write that did only a part of a compaction counts as a stall from this long on.
/// One that flushed always does.
pub const STALL: Duration = Duration::from_millis(100);

static RUN_BYTES: AtomicU64 = AtomicU64::new(0);

/// The bytes of whole runs that every tree of the process has written, or read for a
/// compaction or an open, page by page. A flush or a compaction that is still going on
/// is counted as far as it has got: while this grows, it gets on.
pub fn run_bytes_moved() -> u64 {
    RUN_BYTES.load(Ordering::Relaxed)
}

/// Count a page of a run.
pub(crate) fn moved(bytes: usize) {
    RUN_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
}

/// Count and durations of one kind of work, in microseconds.
#[derive(Debug, Default)]
pub struct Timing {
    /// How many were completed.
    pub count: AtomicU64,
    /// The sum of their durations.
    pub total_us: AtomicU64,
    /// The longest one.
    pub max_us: AtomicU64,
    /// The most recent one.
    pub last_us: AtomicU64,
}

impl Timing {
    /// A timing that has seen nothing.
    pub const fn new() -> Self {
        Timing {
            count: AtomicU64::new(0),
            total_us: AtomicU64::new(0),
            max_us: AtomicU64::new(0),
            last_us: AtomicU64::new(0),
        }
    }

    /// Count one piece of work that took `took`.
    pub fn record(&self, took: Duration) {
        let us = u64::try_from(took.as_micros()).unwrap_or(u64::MAX);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.total_us.fetch_add(us, Ordering::Relaxed);
        self.max_us.fetch_max(us, Ordering::Relaxed);
        self.last_us.store(us, Ordering::Relaxed);
    }

    /// The values as they are now.
    pub fn read(&self) -> TimingValues {
        TimingValues {
            count: self.count.load(Ordering::Relaxed),
            total_us: self.total_us.load(Ordering::Relaxed),
            max_us: self.max_us.load(Ordering::Relaxed),
            last_us: self.last_us.load(Ordering::Relaxed),
        }
    }
}

/// The values of a [`Timing`] at one moment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TimingValues {
    /// How many were completed.
    pub count: u64,
    /// The sum of their durations, in microseconds.
    pub total_us: u64,
    /// The longest one, in microseconds.
    pub max_us: u64,
    /// The most recent one, in microseconds.
    pub last_us: u64,
}

/// The timings of a tree, or of all trees of the process.
#[derive(Debug, Default)]
pub struct Timings {
    /// Writing the memtable as a run and making it durable. A compaction the
    /// flush sets off is not part of it.
    pub flush: Timing,
    /// One compaction: reading its input runs, merging, writing the merged
    /// run, making it durable and deleting the inputs. The sum of the parts that
    /// many writes did of it, counted after the last one.
    pub compaction: Timing,
    /// What one write waited for: a flush and its part of a compaction, or such a
    /// part alone that took [`STALL`] or longer. This, and not the longest flush or
    /// compaction, is the longest time a write was held up.
    pub stall: Timing,
}

impl Timings {
    /// Timings that have seen nothing.
    pub const fn new() -> Self {
        Timings {
            flush: Timing::new(),
            compaction: Timing::new(),
            stall: Timing::new(),
        }
    }
}

/// The flushes and compactions of every tree of this process.
pub static PROCESS: Timings = Timings::new();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timing_keeps_count_sum_longest_and_last() {
        let timing = Timing::new();
        assert_eq!(timing.read(), TimingValues::default());
        timing.record(Duration::from_micros(300));
        timing.record(Duration::from_micros(700));
        timing.record(Duration::from_micros(200));
        assert_eq!(
            timing.read(),
            TimingValues {
                count: 3,
                total_us: 1200,
                max_us: 700,
                last_us: 200,
            }
        );
    }
}
