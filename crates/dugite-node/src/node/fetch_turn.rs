//! Which BlockFetch worker may take the free fetch slot.
//!
//! cardano-node ranks the peers that have something to fetch, and asks the best
//! one if no request is in flight: a peer without a fetch suffix is declined
//! before the concurrency limit is looked at (`fetchRequestDecision`,
//! ouroboros-network 2.1.1.0 `BlockFetch/Decision.hs` L1048-1130). It decides for
//! all peers at once. Here each worker knows only of its own peer, so they take
//! turns: a worker that takes the slot and gets no blocks steps aside, and the
//! best of the others is next.
//!
//! If the slot is free, some running worker may take it. It does so within one poll
//! (10 ms), since each worker holds the slot for as long as it is away from its poll.
//! One that is stopping leaves before it waits for its peer.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The BlockFetch workers that run.
#[derive(Default)]
pub(super) struct FetchTurns(Mutex<Workers>);

#[derive(Default)]
struct Workers {
    next: u64,
    running: BTreeMap<u64, Worker>,
}

struct Worker {
    peer: SocketAddr,
    /// It had the slot, and nobody has fetched a block since.
    stepped_aside: bool,
}

impl FetchTurns {
    /// A worker for `peer` starts. It takes part until the result is dropped.
    pub(super) fn join(self: &Arc<Self>, peer: SocketAddr) -> FetchTurn {
        let mut workers = self.workers();
        let id = workers.next;
        workers.next += 1;
        workers.running.insert(
            id,
            Worker {
                peer,
                stepped_aside: false,
            },
        );
        drop(workers);
        FetchTurn {
            turns: self.clone(),
            id,
        }
    }

    fn workers(&self) -> MutexGuard<'_, Workers> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One worker's place among them.
pub(super) struct FetchTurn {
    turns: Arc<FetchTurns>,
    id: u64,
}

impl FetchTurn {
    /// Whether this worker may take the free slot. `is_best` compares its peer
    /// with the others that have not had their turn. One that has waits for them.
    pub(super) fn is_next(&self, is_best: impl FnOnce(&[SocketAddr]) -> bool) -> bool {
        let workers = self.turns.workers();
        let others: Vec<SocketAddr> = workers
            .running
            .iter()
            .filter(|(id, worker)| **id != self.id && !worker.stepped_aside)
            .map(|(_, worker)| worker.peer)
            .collect();
        let had_its_turn = workers.running[&self.id].stepped_aside;
        drop(workers);
        others.is_empty() || (!had_its_turn && is_best(&others))
    }

    /// The others go first, until one of them has fetched a block.
    pub(super) fn step_aside(&self) {
        if let Some(worker) = self.turns.workers().running.get_mut(&self.id) {
            worker.stepped_aside = true;
        }
    }

    /// Blocks have come: every worker has a turn again.
    pub(super) fn fetched(&self) {
        for worker in self.turns.workers().running.values_mut() {
            worker.stepped_aside = false;
        }
    }
}

impl Drop for FetchTurn {
    fn drop(&mut self) {
        self.turns.workers().running.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(port: u16) -> SocketAddr {
        ([10, 0, 0, 1], port).into()
    }

    /// The peer with the lowest port is the best.
    fn is_next(turn: &FetchTurn, port: u16) -> bool {
        turn.is_next(|others| others.iter().all(|other| port <= other.port()))
    }

    #[test]
    fn the_best_goes_first_and_the_others_have_their_turn() {
        let turns = Arc::new(FetchTurns::default());
        let (a, b, c) = (
            turns.join(peer(1)),
            turns.join(peer(2)),
            turns.join(peer(3)),
        );
        let next = || [is_next(&a, 1), is_next(&b, 2), is_next(&c, 3)];
        assert_eq!(next(), [true, false, false]);
        a.step_aside();
        assert_eq!(next(), [false, true, false]);
        b.step_aside();
        assert_eq!(next(), [false, false, true]);
        // Nobody had anything: whoever finds something first may fetch it.
        c.step_aside();
        assert_eq!(next(), [true, true, true]);
        c.fetched();
        assert_eq!(next(), [true, false, false]);
    }

    /// A worker that has ended keeps nobody waiting, also if its peer has another.
    #[test]
    fn a_worker_that_ends_leaves() {
        let turns = Arc::new(FetchTurns::default());
        let (old, slower) = (turns.join(peer(1)), turns.join(peer(2)));
        assert!(!is_next(&slower, 2));
        let new = turns.join(peer(1));
        drop(old);
        assert!(!is_next(&slower, 2));
        drop(new);
        assert!(is_next(&slower, 2));
        assert_eq!(turns.workers().running.len(), 1);
    }
}
