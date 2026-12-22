//! When this process last got on with opening its database.
//!
//! Opening can take hours on a slow disk. A supervisor that asks whether the
//! node is alive must be able to tell that from a node that is stuck, so every
//! long step says here when it has done a piece of work. Never call [`mark`]
//! from a timer.

use std::sync::atomic::{AtomicU64, Ordering};

static LAST_MS: AtomicU64 = AtomicU64::new(0);

/// A piece of work was done just now.
pub fn mark() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    LAST_MS.store(now.as_millis() as u64, Ordering::Relaxed);
}

/// The time of the last [`mark`], in Unix milliseconds; 0: there was none.
pub fn last_ms() -> u64 {
    LAST_MS.load(Ordering::Relaxed)
}
