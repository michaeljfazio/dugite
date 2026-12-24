//! The blocks that a BlockFetch worker need not ask for again.
//!
//! Haskell's `getIsFetched` (ouroboros-consensus 5.5.0.0 `Storage/ChainDB/Impl/Query.hs`)
//! says so of a block that waits for chain selection or is in the VolatileDB
//! (`memberChainSelQueue`, `getIsMember`), as it is on that very decision: a block that
//! is neither any more is fetched again. The worker asks the store itself; this is the
//! other half, the blocks on their way to it.

use dugite_primitives::hash::Hash32;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

/// How a block's way to storage ended.
#[derive(Debug, PartialEq, Eq)]
enum End {
    /// We are done with it: it is stored, or we refused it.
    Done,
    /// We did not look at it, and need it later.
    PutOff,
}

/// Held by a block on its way to storage. It is dropped with the block's
/// `FetchedBlock`, once the block is stored or refused.
#[derive(Debug, Default)]
pub(crate) struct OnItsWay(Arc<OnceLock<End>>);

/// The worker's view of an [`OnItsWay`].
#[derive(Clone)]
pub(crate) struct Followed(Arc<OnceLock<End>>);

impl OnItsWay {
    pub(crate) fn follow(&self) -> Followed {
        Followed(self.0.clone())
    }

    /// We drop the block unseen. It is to be fetched again, without a pause.
    pub(crate) fn put_off(self) {
        let _ = self.0.set(End::PutOff);
    }
}

impl Drop for OnItsWay {
    fn drop(&mut self) {
        let _ = self.0.set(End::Done);
    }
}

/// How long a block that was not stored in the end is left alone. cardano-node has no
/// such pause and needs none: it leaves the peer over a block known to be invalid
/// (`invalidBlockRejector`, ouroboros-consensus 5.5.0.0 `ChainSync/Client.hs`). We do
/// not yet, and would download such a block over and over. To be removed once we do
/// (#2082). A block that could not be written needs none: the node stops then
/// ([`dugite_storage::StopCause`]).
const REFUSED_PAUSE: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(crate) struct FetchedHashes(HashMap<[u8; 32], Fetched>);

struct Fetched {
    way: Followed,
    /// When it was found to be neither on its way nor stored.
    refused: Option<Instant>,
}

impl Fetched {
    /// We are done with it, and have not asked the store about it yet.
    fn has_arrived(&self) -> bool {
        self.refused.is_none() && self.way.0.get() == Some(&End::Done)
    }
}

impl FetchedHashes {
    pub(crate) fn insert(&mut self, hash: [u8; 32], way: Followed) {
        self.0.insert(hash, Fetched { way, refused: None });
    }

    pub(crate) fn contains(&self, hash: &[u8; 32]) -> bool {
        self.0.contains_key(hash)
    }

    /// Whether there are blocks to ask the store about ([`Self::ask_store`]).
    pub(crate) fn any_arrived(&self) -> bool {
        self.0.values().any(Fetched::has_arrived)
    }

    /// Forget the blocks that have arrived in the store, which answers for them from
    /// then on. It is asked once about each block: the others were refused.
    pub(crate) fn ask_store(&mut self, now: Instant, stored: impl Fn(&[u8; 32]) -> bool) {
        self.0.retain(|hash, block| {
            if !block.has_arrived() {
                return true;
            }
            block.refused = Some(now);
            !stored(hash)
        });
    }

    /// Forget the blocks that were put off, and those refused a while ago.
    pub(crate) fn forget(&mut self, now: Instant) {
        self.0.retain(|_, block| {
            block.way.0.get() != Some(&End::PutOff)
                && block
                    .refused
                    .is_none_or(|since| now.duration_since(since) < REFUSED_PAUSE)
        });
    }
}

/// The blocks on their way to storage, whichever peer they came from: what
/// `memberChainSelQueue` says to the decision about every peer. Without it each
/// worker whose turn comes would fetch them once more. Two peers can deliver the same
/// block: it is on its way until we are done with both copies, as in Haskell's queue,
/// which counts them (`MultiSet`).
#[derive(Default)]
pub(crate) struct OnTheWay(Mutex<HashMap<[u8; 32], Vec<Followed>>>);

impl OnTheWay {
    pub(crate) fn insert(&self, hash: [u8; 32], way: Followed) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(hash)
            .or_default()
            .push(way);
    }

    /// The blocks that we are not done with. Read it before the store: a block that is
    /// missing here because it has arrived is in the store then.
    pub(crate) fn hashes(&self) -> HashSet<[u8; 32]> {
        let mut blocks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        blocks.retain(|_, copies| {
            copies.retain(|way| way.0.get().is_none());
            !copies.is_empty()
        });
        blocks.keys().copied().collect()
    }
}

/// The latest invalid blocks that were logged, with the peer that sent them. A peer is
/// asked for such a block again and again, see [`REFUSED_PAUSE`].
#[derive(Default)]
pub(crate) struct RejectedBlocks {
    logged: HashSet<(SocketAddr, Hash32)>,
    oldest_first: VecDeque<(SocketAddr, Hash32)>,
}

impl RejectedBlocks {
    const MAX: usize = 1_024;

    /// Whether the block of this peer has not been logged yet. It counts as logged then.
    pub(crate) fn is_new(&mut self, peer: SocketAddr, block: Hash32) -> bool {
        if !self.logged.insert((peer, block)) {
            return false;
        }
        self.oldest_first.push_back((peer, block));
        if self.oldest_first.len() > Self::MAX {
            if let Some(oldest) = self.oldest_first.pop_front() {
                self.logged.remove(&oldest);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: [u8; 32] = [1; 32];

    fn one() -> (FetchedHashes, OnItsWay) {
        let block = OnItsWay::default();
        let mut fetched = FetchedHashes::default();
        fetched.insert(HASH, block.follow());
        (fetched, block)
    }

    /// What the worker does on each tick, with a store that has the block or not.
    fn tick(fetched: &mut FetchedHashes, now: Instant, stored: bool) -> bool {
        if fetched.any_arrived() {
            fetched.ask_store(now, |hash| stored && *hash == HASH);
        }
        fetched.forget(now);
        fetched.contains(&HASH)
    }

    #[test]
    fn a_block_on_its_way_is_remembered_however_long_it_takes() {
        let (mut fetched, block) = one();
        let now = Instant::now();
        for minutes in 0..10 {
            assert!(tick(
                &mut fetched,
                now + Duration::from_secs(60 * minutes),
                false
            ));
        }
        drop(block);
    }

    #[test]
    fn the_store_answers_for_a_stored_block() {
        let (mut fetched, block) = one();
        drop(block);
        assert!(!tick(&mut fetched, Instant::now(), true));
    }

    /// The pause runs from when the block was refused, not from when it was fetched.
    #[test]
    fn a_refused_block_is_left_alone_for_a_while() {
        let (mut fetched, block) = one();
        let start = Instant::now();
        tick(&mut fetched, start, false);
        drop(block);
        let refused = start + 5 * REFUSED_PAUSE;
        assert!(tick(&mut fetched, refused, false));
        assert!(!fetched.any_arrived(), "the store is asked once");
        let almost = REFUSED_PAUSE - Duration::from_millis(1);
        assert!(tick(&mut fetched, refused + almost, false));
        assert!(!tick(&mut fetched, refused + REFUSED_PAUSE, false));
    }

    #[test]
    fn all_workers_know_a_block_until_we_are_done_with_it() {
        let way = OnTheWay::default();
        let [stored, put_off, waits] = [1, 2, 3].map(|n| {
            let block = OnItsWay::default();
            way.insert([n; 32], block.follow());
            block
        });
        assert_eq!(way.hashes().len(), 3);
        drop(stored);
        put_off.put_off();
        assert_eq!(way.hashes(), HashSet::from([[3; 32]]));
        drop(waits);
        assert!(way.hashes().is_empty());
    }

    #[test]
    fn a_block_is_on_its_way_until_we_are_done_with_every_copy() {
        for last in [0, 1] {
            let way = OnTheWay::default();
            let mut copies = vec![OnItsWay::default(), OnItsWay::default()];
            for copy in &copies {
                way.insert(HASH, copy.follow());
            }
            let left = copies.remove(last);
            drop(copies);
            assert_eq!(way.hashes(), HashSet::from([HASH]), "copy {last} is left");
            drop(left);
            assert!(way.hashes().is_empty());
        }
    }

    #[test]
    fn the_blocks_that_were_logged_do_not_pile_up() {
        let mut rejected = RejectedBlocks::default();
        let peer = "192.0.2.17:3001".parse().unwrap();
        let block =
            |n: usize| Hash32::from_bytes([(n >> 8) as u8, n as u8].repeat(16).try_into().unwrap());
        for n in 0..=RejectedBlocks::MAX {
            assert!(rejected.is_new(peer, block(n)));
        }
        assert_eq!(rejected.logged.len(), RejectedBlocks::MAX);
        assert!(!rejected.is_new(peer, block(1)), "still known");
        assert!(rejected.is_new(peer, block(0)), "the oldest went");
    }

    #[test]
    fn a_block_that_was_put_off_is_forgotten_at_once() {
        let (mut fetched, block) = one();
        block.put_off();
        assert!(!tick(&mut fetched, Instant::now(), false));
    }
}
