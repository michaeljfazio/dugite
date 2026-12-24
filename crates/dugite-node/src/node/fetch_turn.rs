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
//! The best is the fastest, but not while the node syncs in Genesis mode. There the
//! peers have an order that has nothing to do with speed (`peersOrder`,
//! `BlockFetch/Decision/Genesis.hs` L196-311): a new peer is last, one that has left
//! is forgotten, the one that is asked for blocks is first from then on, and one
//! that let chain selection starve is last. So it gains nothing by connecting anew.
//!
//! **If the slot is free and some worker is at its poll, one of those may take
//! it.** They all poll every 10 ms, so a free slot is taken within one poll. For
//! that a worker waits only for others that are at their poll too. One that is
//! running can be elsewhere: it has given up the slot and still receives, which
//! takes up to a minute if its peer is silent.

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
    /// `peersOrder`: those that run, the first to be asked in Genesis mode first.
    order: Vec<u64>,
}

impl Workers {
    fn leaves_the_order(&mut self, id: u64) {
        self.order.retain(|other| *other != id);
    }
}

struct Worker {
    peer: SocketAddr,
    /// It looks at the slot at its next poll. Not while it fetches, with the slot
    /// or without it, and not before its first poll.
    polls: bool,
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
                polls: false,
                stepped_aside: false,
            },
        );
        workers.order.push(id);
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
    /// Whether this worker may take the free slot. It is compared with the others at
    /// their poll that have not had their turn, and waits for them if it has had its
    /// own: by the order if the node syncs in Genesis mode, else with `is_fastest`.
    pub(super) fn is_next(
        &self,
        genesis: bool,
        is_fastest: impl FnOnce(&[SocketAddr]) -> bool,
    ) -> bool {
        let workers = self.turns.workers();
        let me = &workers.running[&self.id];
        let others: BTreeMap<u64, SocketAddr> = workers
            .running
            .iter()
            .filter(|(id, worker)| **id != self.id && worker.polls && !worker.stepped_aside)
            .map(|(id, worker)| (*id, worker.peer))
            .collect();
        if others.is_empty() {
            return true;
        }
        if me.stepped_aside {
            return false;
        }
        if genesis {
            let mut order = workers.order.iter();
            return order.find(|id| **id == self.id || others.contains_key(id)) == Some(&self.id);
        }
        drop(workers);
        is_fastest(&others.into_values().collect::<Vec<_>>())
    }

    /// This worker is done with what it fetched, or has not begun, and looks at the
    /// slot at its next poll. If it has the slot, it says so before it gives it up.
    /// Otherwise a slower one could take it in between.
    pub(super) fn polls(&self) {
        if let Some(worker) = self.turns.workers().running.get_mut(&self.id) {
            worker.polls = true;
        }
    }

    /// It has the slot, and nobody waits for it until it [`polls`](Self::polls)
    /// again. The others go first then, unless a block has been fetched.
    pub(super) fn takes_the_slot(&self) {
        if let Some(worker) = self.turns.workers().running.get_mut(&self.id) {
            worker.polls = false;
            worker.stepped_aside = true;
        }
    }

    /// Blocks have come: every worker has a turn again.
    pub(super) fn fetched(&self) {
        for worker in self.turns.workers().running.values_mut() {
            worker.stepped_aside = false;
        }
    }

    /// Its peer is asked for blocks in Genesis mode, and first in the order from now
    /// on (`setCurrentPeer`).
    pub(super) fn asked(&self) {
        let mut workers = self.turns.workers();
        workers.leaves_the_order(self.id);
        workers.order.insert(0, self.id);
    }

    /// Its peer is last from now on (`checkLastChainSelStarvation`).
    pub(super) fn starved_us(&self) {
        let mut workers = self.turns.workers();
        workers.leaves_the_order(self.id);
        workers.order.push(self.id);
    }
}

impl Drop for FetchTurn {
    fn drop(&mut self) {
        let mut workers = self.turns.workers();
        workers.running.remove(&self.id);
        workers.leaves_the_order(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_network::peer::manager::{PeerManager, PeerSource};
    use proptest::prelude::*;

    fn peer(port: u16) -> SocketAddr {
        ([10, 0, 0, 1], port).into()
    }

    /// A worker at its poll.
    fn at_poll(turns: &Arc<FetchTurns>, port: u16) -> FetchTurn {
        let turn = turns.join(peer(port));
        turn.polls();
        turn
    }

    fn three(turns: &Arc<FetchTurns>) -> [FetchTurn; 3] {
        [1, 2, 3].map(|port| at_poll(turns, port))
    }

    /// The peer with the lowest port is the fastest.
    fn is_next(turn: &FetchTurn, port: u16) -> bool {
        turn.is_next(false, |others| {
            others.iter().all(|other| port <= other.port())
        })
    }

    /// In Genesis mode.
    fn is_next_in_order(turn: &FetchTurn) -> bool {
        turn.is_next(true, |_| panic!("the speed does not matter"))
    }

    fn has_nothing(turn: &FetchTurn) {
        turn.takes_the_slot();
        turn.polls();
    }

    fn delivers(turn: &FetchTurn) {
        turn.takes_the_slot();
        turn.asked();
        turn.fetched();
        turn.polls();
    }

    /// It is done with what was in flight.
    fn starves_us(turn: &FetchTurn) {
        turn.takes_the_slot();
        turn.asked();
        turn.starved_us();
        turn.polls();
    }

    #[test]
    fn the_best_goes_first_and_the_others_have_their_turn() {
        let turns = Arc::new(FetchTurns::default());
        let [a, b, c] = three(&turns);
        let next = || [is_next(&a, 1), is_next(&b, 2), is_next(&c, 3)];
        assert_eq!(next(), [true, false, false]);
        has_nothing(&a);
        assert_eq!(next(), [false, true, false]);
        has_nothing(&b);
        assert_eq!(next(), [false, false, true]);
        // Nobody had anything: whoever finds something first may fetch it.
        has_nothing(&c);
        assert_eq!(next(), [true, true, true]);
        delivers(&c);
        assert_eq!(next(), [true, false, false]);
    }

    /// The order in Genesis mode: the new ones as they came, the one that is asked
    /// first, and one that let chain selection starve last, also when others have
    /// fetched something since.
    #[test]
    fn in_genesis_mode_the_one_that_was_asked_is_first() {
        let turns = Arc::new(FetchTurns::default());
        let [a, b, c] = three(&turns);
        let next = || [&a, &b, &c].map(is_next_in_order);
        assert_eq!(next(), [true, false, false]);
        starves_us(&a);
        assert_eq!(next(), [false, true, false]);
        delivers(&b);
        assert_eq!(next(), [false, true, false]);
        has_nothing(&b);
        assert_eq!(next(), [false, false, true]);
        delivers(&c);
        assert_eq!(next(), [false, false, true], "it goes on");
        starves_us(&c);
        delivers(&b);
        has_nothing(&b);
        assert_eq!(next(), [true, false, false], "the first of those two");
    }

    /// Leaving and coming back is no way to the front, for one that starved us or
    /// one that did not wait until it did: a new peer is last, and nothing is known
    /// of one that left (`alignPeersOrderWithActualPeers`).
    #[test]
    fn in_genesis_mode_one_that_comes_back_is_last() {
        for starves in [true, false] {
            let turns = Arc::new(FetchTurns::default());
            let [a, b, c] = three(&turns);
            if starves {
                starves_us(&a);
            } else {
                a.takes_the_slot();
                a.asked();
            }
            drop(a);
            let a = at_poll(&turns, 1);
            let next = || [&a, &b, &c].map(is_next_in_order);
            assert_eq!(next(), [false, true, false]);
            has_nothing(&b);
            assert_eq!(next(), [false, false, true]);
            starves_us(&c);
            has_nothing(&c);
            assert_eq!(next(), [true, false, false], "its turn comes");
            assert_eq!(turns.workers().order.len(), 3);
        }
    }

    /// Nobody waits for the first one while it fetches, with the slot or without it,
    /// or before its first poll.
    #[test]
    fn one_that_is_not_at_its_poll_keeps_nobody_waiting() {
        for genesis in [false, true] {
            let turns = Arc::new(FetchTurns::default());
            let a = turns.join(peer(1));
            let b = at_poll(&turns, 2);
            let b_is_next = || match genesis {
                true => is_next_in_order(&b),
                false => is_next(&b, 2),
            };
            assert!(b_is_next(), "it has not begun");
            a.polls();
            assert!(!b_is_next());
            a.takes_the_slot();
            a.asked();
            b.fetched();
            assert!(b_is_next(), "it still receives");
            a.polls();
            assert!(!b_is_next(), "it is back");
        }
    }

    /// A worker that has ended keeps nobody waiting, also if its peer has another.
    #[test]
    fn a_worker_that_ends_leaves() {
        let turns = Arc::new(FetchTurns::default());
        let (old, slower) = (at_poll(&turns, 1), at_poll(&turns, 2));
        assert!(!is_next(&slower, 2));
        let new = at_poll(&turns, 1);
        drop(old);
        assert!(!is_next(&slower, 2));
        drop(new);
        assert!(is_next(&slower, 2));
        assert_eq!(turns.workers().running.len(), 1);
    }

    /// What a worker of the node does next. The number picks one that can do it.
    #[derive(Debug, Clone, Copy)]
    enum Event {
        /// A worker for the peer with this port starts.
        Join(u16),
        FirstPoll(usize),
        /// It takes the slot if that is free and it may.
        Poll(usize),
        /// The one with the slot has nothing to fetch, or gets nothing.
        Nothing,
        /// The peer of the one with the slot is asked for blocks.
        Asked,
        /// Blocks have come to the one with the slot. It keeps it for now.
        Fetched,
        /// It is done with the batch and gives up the slot.
        Release,
        /// It gives up the slot, and still receives.
        Starve,
        /// It has received all that was in flight.
        Received(usize),
        /// It is told to stop at its poll.
        Stop(usize),
        /// Its task ends, whatever it is doing.
        Abort(usize),
        /// The node begins to sync in Genesis mode, or has caught up.
        Genesis(bool),
        /// The bandwidth of a peer is measured.
        Measure(u16, u32),
    }

    fn event() -> impl Strategy<Value = Event> {
        let n = any::<usize>;
        prop_oneof![
            3 => (0..5u16).prop_map(Event::Join),
            3 => n().prop_map(Event::FirstPoll),
            8 => n().prop_map(Event::Poll),
            2 => Just(Event::Nothing),
            4 => Just(Event::Asked),
            3 => Just(Event::Fetched),
            3 => Just(Event::Release),
            3 => Just(Event::Starve),
            2 => n().prop_map(Event::Received),
            1 => any::<bool>().prop_map(Event::Genesis),
            1 => n().prop_map(Event::Stop),
            1 => n().prop_map(Event::Abort),
            2 => (0..5u16, 1..4u32).prop_map(|(port, speed)| Event::Measure(port, speed)),
        ]
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum At {
        Start,
        Poll,
        /// It has the slot.
        Slot,
        /// It gave up the slot, and still receives.
        Receiving,
    }

    /// The workers of a node, the slot, and the node's own ranking of the peers.
    struct Net {
        turns: Arc<FetchTurns>,
        genesis: bool,
        peers: PeerManager,
        workers: Vec<(FetchTurn, SocketAddr, At)>,
    }

    impl Net {
        fn new(genesis: bool) -> Self {
            let mut peers = PeerManager::new();
            for port in 0..5 {
                peers.add_peer(peer(port), PeerSource::Topology);
            }
            Net {
                turns: Arc::default(),
                genesis,
                peers,
                workers: Vec::new(),
            }
        }

        fn those(&self, at: At) -> Vec<usize> {
            (0..self.workers.len())
                .filter(|i| self.workers[*i].2 == at)
                .collect()
        }

        fn pick(&self, at: At, n: usize) -> Option<usize> {
            let those = self.those(at);
            (!those.is_empty()).then(|| those[n % those.len()])
        }

        fn may_take(&self, i: usize) -> bool {
            let (turn, addr, _) = &self.workers[i];
            turn.is_next(self.genesis, |others| {
                self.peers.is_fastest_fetch_peer(addr, others)
            })
        }

        fn takes(&mut self, i: usize) {
            self.workers[i].0.takes_the_slot();
            self.workers[i].2 = At::Slot;
        }

        /// As the worker's loop does it.
        fn happens(&mut self, event: Event) {
            let holder = self.pick(At::Slot, 0);
            match event {
                Event::Join(port) if self.workers.len() < 6 => {
                    let turn = self.turns.join(peer(port));
                    self.workers.push((turn, peer(port), At::Start));
                }
                Event::Join(_) => {}
                Event::FirstPoll(n) => self.back_to_the_poll(self.pick(At::Start, n)),
                Event::Received(n) => self.back_to_the_poll(self.pick(At::Receiving, n)),
                Event::Nothing | Event::Release => self.back_to_the_poll(holder),
                Event::Poll(n) => {
                    if let (None, Some(i)) = (holder, self.pick(At::Poll, n)) {
                        if self.may_take(i) {
                            self.takes(i);
                        }
                    }
                }
                Event::Genesis(genesis) => self.genesis = genesis,
                Event::Asked => {
                    if let (Some(i), true) = (holder, self.genesis) {
                        self.workers[i].0.asked();
                    }
                }
                Event::Fetched => {
                    if let Some(i) = holder {
                        self.workers[i].0.fetched();
                    }
                }
                Event::Starve => {
                    if let Some(i) = holder {
                        self.workers[i].0.starved_us();
                        self.workers[i].2 = At::Receiving;
                    }
                }
                Event::Stop(n) => {
                    if let Some(i) = self.pick(At::Poll, n) {
                        self.workers.remove(i);
                    }
                }
                Event::Abort(n) => {
                    if !self.workers.is_empty() {
                        self.workers.remove(n % self.workers.len());
                    }
                }
                Event::Measure(port, speed) => {
                    self.peers.update_fetch_bandwidth(&peer(port), speed.into());
                }
            }
        }

        fn back_to_the_poll(&mut self, worker: Option<usize>) {
            if let Some(i) = worker {
                self.workers[i].0.polls();
                self.workers[i].2 = At::Poll;
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]

        /// Whatever has happened: if the slot is free and some worker is at its poll,
        /// one of those may take it. And if none of them has anything to fetch, each
        /// has the slot once before long, so the only one that has something gets it.
        #[test]
        fn a_free_slot_is_taken_within_one_poll(
            genesis in any::<bool>(),
            events in prop::collection::vec(event(), 0..60),
        ) {
            let mut net = Net::new(genesis);
            for (n, event) in events.iter().enumerate() {
                net.happens(*event);
                let at_poll = net.those(At::Poll);
                prop_assert!(
                    !net.those(At::Slot).is_empty()
                        || at_poll.is_empty()
                        || at_poll.iter().any(|i| net.may_take(*i)),
                    "nobody may take the free slot after {:?}",
                    &events[..=n]
                );
            }
            if net.those(At::Slot).is_empty() {
                let mut left = net.those(At::Poll);
                for _ in 0..=left.len() {
                    for i in net.those(At::Poll) {
                        if net.may_take(i) {
                            net.takes(i);
                            net.happens(Event::Nothing);
                            left.retain(|other| *other != i);
                        }
                    }
                }
                prop_assert!(left.is_empty(), "{left:?} never had the slot after {events:?}");
            }
        }
    }
}
