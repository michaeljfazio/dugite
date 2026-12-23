//! The identity of one connection.

use std::sync::atomic::{AtomicU64, Ordering};

/// Tells one connection from every other of this run. A `ConnectionId` does not:
/// a peer that dials from its listening port connects again with the same
/// addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnectionNumber(u64);

impl ConnectionNumber {
    /// Of nothing that a connection brought. Tests only.
    pub const NONE: Self = Self(0);

    /// A number that no connection had yet.
    // The library has it for its tests' connections only.
    #[allow(dead_code)]
    pub(crate) fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}
