//! When this process last got on with opening its database.
//!
//! Opening can take hours on a slow disk. A supervisor that asks whether the
//! node is alive must be able to tell that from a node that is stuck, so every
//! long step says here when it has done a piece of work. Never call [`mark`]
//! from a timer.
//!
//! The clock is the monotonic one: setting the system's clock must neither make a
//! node that works look stuck nor hide one that is.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

static BASE: OnceLock<Instant> = OnceLock::new();
/// Milliseconds after `BASE`, plus one; 0: no mark yet.
static LAST: AtomicU64 = AtomicU64::new(0);

/// A piece of work was done just now.
pub fn mark() {
    let since_base = BASE.get_or_init(Instant::now).elapsed();
    LAST.store(since_base.as_millis() as u64 + 1, Ordering::Relaxed);
}

/// The time since the last [`mark`]; `None`: there was none.
pub fn idle() -> Option<Duration> {
    let last = LAST.load(Ordering::Relaxed).checked_sub(1)?;
    let since_base = BASE.get()?.elapsed();
    Some(since_base.saturating_sub(Duration::from_millis(last)))
}

/// A step that takes this long is logged, see [`Steps`].
const LONG_STEP: Duration = Duration::from_secs(1);

/// Logs every step of a start that took a second or more, so that a slow start says
/// where its time went.
#[derive(Debug)]
pub struct Steps {
    since: Instant,
}

impl Steps {
    /// The first step begins now.
    pub fn begin() -> Self {
        Self {
            since: Instant::now(),
        }
    }

    /// The step that began with the last call, or with [`Self::begin`], is done.
    pub fn done(&mut self, step: &'static str) {
        mark();
        let took = self.since.elapsed();
        if took >= LONG_STEP {
            tracing::info!(took_ms = took.as_millis() as u64, "Start: {step} done");
        }
        self.since = Instant::now();
    }
}
