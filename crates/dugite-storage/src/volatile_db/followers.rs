//! The readers that follow the visible chain: where each stands, and how a cut moves it.
//!
//! cardano-node's followers (ouroboros-consensus 12.0.1 `ChainDB/Impl/Follower.hs`). Whoever
//! changes the chain moves them in the same step (`switchTo`, `ChainDB/Impl/ChainSel.hs`). A
//! later look can be too late: once the blocks of the old branch are deleted, nothing in the
//! store tells where it left the chain.
//!
//! The states have their own lock, taken after the ChainDB's. A follower that is dropped takes
//! only that one, so a connection can end while the ChainDB is in use.

use dugite_primitives::block::Point;
use dugite_primitives::hash::Hash32;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::watch;

/// What a follower's next instruction starts from (`FollowerRollState`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RollState {
    /// The follower has everything up to this point.
    RollForwardFrom(Point),
    /// The follower has to be told to go back to this point.
    RollBackTo(Point),
}

impl RollState {
    fn point(&self) -> &Point {
        match self {
            RollState::RollForwardFrom(point) | RollState::RollBackTo(point) => point,
        }
    }
}

#[derive(Debug, Default)]
struct States {
    next_id: u64,
    of: HashMap<u64, RollState>,
    /// How many of them are the node's own.
    own: usize,
}

#[derive(Debug)]
struct Registry {
    states: Mutex<States>,
    changed: watch::Sender<()>,
}

impl Registry {
    fn states(&self) -> MutexGuard<'_, States> {
        // Each change is a single assignment, so a panic elsewhere leaves nothing half done.
        self.states.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// All followers of one visible chain.
#[derive(Debug, Clone)]
pub struct Followers(Arc<Registry>);

impl Default for Followers {
    fn default() -> Self {
        Followers(Arc::new(Registry {
            states: Mutex::default(),
            changed: watch::Sender::new(()),
        }))
    }
}

impl Followers {
    /// A follower that has nothing yet: its first instruction is to roll back to the origin
    /// (`FollowerInit`).
    pub fn follow(&self) -> Follower {
        self.add(false)
    }

    /// The same for a part of the node, which [`Self::clients`] leaves out.
    pub fn follow_within(&self) -> Follower {
        self.add(true)
    }

    fn add(&self, own: bool) -> Follower {
        let mut states = self.0.states();
        let id = states.next_id;
        states.next_id += 1;
        states.own += usize::from(own);
        states.of.insert(id, RollState::RollBackTo(Point::Origin));
        Follower {
            id,
            own,
            registry: self.0.clone(),
        }
    }

    /// How many followers there are.
    pub fn count(&self) -> usize {
        self.0.states().of.len()
    }

    /// How many peers and local clients follow the chain.
    pub fn clients(&self) -> usize {
        let states = self.0.states();
        states.of.len() - states.own
    }

    /// The blocks `dropped` are no longer on the chain, which now goes on from `to`: a follower
    /// that stands on one of them, whichever way it was to go from there, has to roll back to
    /// `to` (`switchFork`). All others stay as they are.
    pub(super) fn cut(&self, dropped: &HashSet<Hash32>, to: &Point) {
        for state in self.0.states().of.values_mut() {
            if state.point().hash().is_some_and(|at| dropped.contains(at)) {
                *state = RollState::RollBackTo(to.clone());
            }
        }
    }

    /// Fires on every change of the visible chain.
    pub fn changes(&self) -> watch::Receiver<()> {
        self.0.changed.subscribe()
    }

    /// Wake the followers that wait at the end of the chain.
    pub(super) fn wake(&self) {
        self.0.changed.send_replace(());
    }
}

/// A place on the visible chain that is kept on it. See `ChainDB::instruction`.
#[derive(Debug)]
pub struct Follower {
    id: u64,
    own: bool,
    registry: Arc<Registry>,
}

impl Follower {
    /// Marked as changed whenever the visible chain is.
    pub fn changes(&self) -> watch::Receiver<()> {
        self.registry.changed.subscribe()
    }

    pub(crate) fn state(&self) -> RollState {
        self.registry.states().of[&self.id].clone()
    }

    pub(crate) fn set(&mut self, state: RollState) {
        self.registry.states().of.insert(self.id, state);
    }
}

impl Drop for Follower {
    fn drop(&mut self) {
        let mut states = self.registry.states();
        states.of.remove(&self.id);
        states.own -= usize::from(self.own);
    }
}
