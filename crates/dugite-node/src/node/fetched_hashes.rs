//! The blocks that a BlockFetch worker need not ask for again.
//!
//! Haskell's `getIsFetched` (ouroboros-consensus 5.5.0.0 `Storage/ChainDB/Impl/Query.hs`)
//! says so of a block that waits for chain selection or is in the VolatileDB
//! (`memberChainSelQueue`, `getIsMember`), as it is on that very decision: a block that
//! is neither any more is fetched again. The worker asks the store itself; this is the
//! other half, the blocks on their way to it.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

/// Held by a block on its way to storage. It is dropped with the block's
/// `FetchedBlock`, once the block is stored or refused.
pub(crate) type OnItsWay = Arc<()>;

/// How long a block that was not stored in the end is left alone. cardano-node has no
/// such pause and needs none: it leaves the peer over a block known to be invalid
/// (`invalidBlockRejector`, ouroboros-consensus 5.5.0.0 `ChainSync/Client.hs`), and a
/// store that cannot be written ends the node (`addBlockRunner`,
/// `Storage/ChainDB/Impl/Background.hs`). We do neither yet, and would download such a
/// block over and over. To be removed once we do both (#2082, #2094).
const REFUSED_PAUSE: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(crate) struct FetchedHashes(HashMap<[u8; 32], Fetched>);

struct Fetched {
    on_its_way: Weak<()>,
    /// When it was found to be neither on its way nor stored.
    refused: Option<Instant>,
}

impl FetchedHashes {
    pub(crate) fn insert(&mut self, hash: [u8; 32], on_its_way: Weak<()>) {
        let fetched = Fetched {
            on_its_way,
            refused: None,
        };
        self.0.insert(hash, fetched);
    }

    pub(crate) fn contains(&self, hash: &[u8; 32]) -> bool {
        self.0.contains_key(hash)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Forget the blocks that have arrived in the store, which answers for them from
    /// then on, and those refused a while ago.
    pub(crate) fn update(&mut self, now: Instant, stored: impl Fn(&[u8; 32]) -> bool) {
        self.0.retain(|hash, block| {
            if block.on_its_way.strong_count() > 0 {
                return true;
            }
            if stored(hash) {
                return false;
            }
            let since = *block.refused.get_or_insert(now);
            now.duration_since(since) < REFUSED_PAUSE
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: [u8; 32] = [1; 32];

    fn one() -> (FetchedHashes, OnItsWay) {
        let block = OnItsWay::default();
        let mut fetched = FetchedHashes::default();
        fetched.insert(HASH, Arc::downgrade(&block));
        (fetched, block)
    }

    #[test]
    fn a_block_on_its_way_is_remembered_however_long_it_takes() {
        let (mut fetched, block) = one();
        let now = Instant::now();
        for minutes in 0..10 {
            fetched.update(now + Duration::from_secs(60 * minutes), |_| false);
            assert!(fetched.contains(&HASH));
        }
        drop(block);
    }

    #[test]
    fn the_store_answers_for_a_stored_block() {
        let (mut fetched, block) = one();
        drop(block);
        fetched.update(Instant::now(), |hash| *hash == HASH);
        assert!(!fetched.contains(&HASH));
        assert!(fetched.is_empty());
    }

    /// The pause runs from when the block was refused, not from when it was fetched.
    #[test]
    fn a_refused_block_is_left_alone_for_a_while() {
        let (mut fetched, block) = one();
        let start = Instant::now();
        fetched.update(start, |_| false);
        drop(block);
        let refused = start + 5 * REFUSED_PAUSE;
        fetched.update(refused, |_| false);
        assert!(fetched.contains(&HASH));
        let almost = REFUSED_PAUSE - Duration::from_millis(1);
        fetched.update(refused + almost, |_| false);
        assert!(fetched.contains(&HASH));
        fetched.update(refused + REFUSED_PAUSE, |_| false);
        assert!(!fetched.contains(&HASH));
    }
}
