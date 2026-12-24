//! Which peers deliver headers and blocks first: ouroboros-network 2.1.1.0
//! `Ouroboros/Network/PeerSelection/PeerMetric.hs`.
//!
//! Two boards hold, for each of the last slots, the peer that delivered the
//! header of the slot first (`upstreamyness`) and the one we had its block from
//! first (`fetchynessBlocks`). At the tip a hot peer is demoted by its places on
//! both ([`super::selection::hot_demotion_order`]).
//!
//! The boards go by address, not by [`super::manager::PeerInfo`]: a peer that is
//! forgotten and comes back finds its places again, as in cardano-node.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;

/// Slots on each board: `maxEntriesToTrack` (`Diffusion/Policies.hs` L56-62),
/// about an hour of blocks on mainnet.
pub const MAX_ENTRIES_TO_TRACK: usize = 180;

/// Peers whose arrival on the boards is remembered. cardano-node has no such
/// bound: it forgets a peer when both boards have moved past its last delivery,
/// which keeps the number small, except while one of the boards is empty or
/// stands still. The bound is far above the peers a node has at once.
const MAX_PEERS: usize = 1_000;

/// What a peer is ranked by for demotion: its deliveries, and the slot at which
/// it came onto the boards. A peer without that slot goes before one with it, and
/// one that came earlier before a newer one, whose result is less certain
/// (`mkHotDemotionPolicy`, `Diffusion/Policies.hs` L131-137).
pub type HotScore = (u64, Option<u64>);

/// One entry a slot, for the earliest arrival (`metricsTracer`, L363-396).
#[derive(Default)]
struct Board(BTreeMap<u64, (Instant, SocketAddr)>);

impl Board {
    fn record(&mut self, peer: SocketAddr, slot: u64, arrived: Instant) {
        if let Some(first) = self.0.get_mut(&slot) {
            if arrived < first.0 {
                *first = (arrived, peer);
            }
            return;
        }
        self.0.insert(slot, (arrived, peer));
        // The lowest slot goes, which can be the new one.
        if self.0.len() > MAX_ENTRIES_TO_TRACK {
            self.0.pop_first();
        }
    }

    fn oldest(&self) -> Option<u64> {
        self.0.first_key_value().map(|(slot, _)| *slot)
    }
}

#[derive(Default)]
struct Boards {
    headers: Board,
    blocks: Board,
    /// The slot at which a peer came onto the boards (`peerRegistry`).
    joined: HashMap<SocketAddr, u64>,
    /// The slot of a peer's last delivery, first or not (`lastSeenRegistry`).
    last_seen: HashMap<SocketAddr, u64>,
    /// No slot in `joined` or `last_seen` is lower.
    lowest: u64,
}

impl Boards {
    /// Forget what is not above the oldest slot of the boards (`afterSlot`, L330-345).
    /// cardano-node looks at the front of a queue by slot; here every entry is looked
    /// at, so only when one of them can be that old. Returns whether they were.
    fn prune(&mut self) -> bool {
        // `min` on `Maybe`: an empty board is below every slot.
        let oldest = self.headers.oldest().min(self.blocks.oldest()).unwrap_or(0);
        if self.lowest > oldest {
            return false;
        }
        self.joined.retain(|_, joined| *joined > oldest);
        self.last_seen.retain(|_, seen| *seen > oldest);
        let left = self.joined.values().chain(self.last_seen.values());
        self.lowest = left.copied().min().unwrap_or(u64::MAX);
        true
    }

    /// `peerRegistryTracer` (L311-358), which runs before the board is written.
    fn witness(&mut self, peer: SocketAddr, slot: u64) {
        self.prune();
        self.lowest = self.lowest.min(slot);
        if !self.last_seen.contains_key(&peer) {
            self.joined.entry(peer).or_insert(slot);
        }
        self.last_seen.insert(peer, slot);
        for registry in [&mut self.joined, &mut self.last_seen] {
            if registry.len() > MAX_PEERS {
                let longest_ago = registry.iter().min_by_key(|(_, slot)| **slot);
                if let Some(peer) = longest_ago.map(|(peer, _)| *peer) {
                    registry.remove(&peer);
                }
            }
        }
    }
}

/// `PeerMetrics`. Clones share the boards: the ChainSync clients write a line for
/// every header and do not wait for the lock on the peer table to do so.
#[derive(Clone, Default)]
pub struct PeerMetrics(Arc<Mutex<Boards>>);

impl PeerMetrics {
    /// `peer` sent the header of `slot`, which has passed every check, at
    /// `arrived` (`headerMetricTracer`).
    pub fn header_delivered(&self, peer: SocketAddr, slot: u64, arrived: Instant) {
        let mut boards = self.0.lock();
        boards.witness(peer, slot);
        boards.headers.record(peer, slot, arrived);
    }

    /// `peer` sent the block of `slot`, which is the one we asked for, at `arrived`
    /// (`fetchedMetricTracer`).
    pub fn block_delivered(&self, peer: SocketAddr, slot: u64, arrived: Instant) {
        let mut boards = self.0.lock();
        boards.witness(peer, slot);
        boards.blocks.record(peer, slot, arrived);
    }

    /// `deadlineHotScores` (`Diffusion/Policies.hs` L104-111): the headers and the
    /// blocks each peer delivered first. A peer that is not in the map never
    /// delivered any.
    pub fn deadline_scores(&self) -> HashMap<SocketAddr, HotScore> {
        let boards = self.0.lock();
        let mut scores: HashMap<SocketAddr, HotScore> = boards
            .joined
            .iter()
            .map(|(peer, slot)| (*peer, (0, Some(*slot))))
            .collect();
        for (_, peer) in boards.headers.0.values().chain(boards.blocks.0.values()) {
            scores.entry(*peer).or_default().0 += 1;
        }
        scores
    }

    /// `joinedPeerMetricAt`: the slot at which each peer came onto the boards.
    pub fn joined_at(&self) -> HashMap<SocketAddr, u64> {
        self.0.lock().joined.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn peer(port: u16) -> SocketAddr {
        ([10, 0, 0, 1], port).into()
    }

    /// The first to arrive has the slot, in whatever order the two are reported.
    #[test]
    fn a_slot_belongs_to_the_earliest_arrival() {
        let early = Instant::now();
        let late = early + Duration::from_millis(1);
        for reports in [
            [(peer(1), early), (peer(2), late)],
            [(peer(2), late), (peer(1), early)],
        ] {
            let metrics = PeerMetrics::default();
            // A peer that came at the oldest slot of the boards is forgotten (`afterSlot`),
            // so that is an older one.
            metrics.header_delivered(peer(4), 6, early);
            metrics.block_delivered(peer(4), 6, early);
            for (peer, arrived) in reports {
                metrics.header_delivered(peer, 7, arrived);
                metrics.block_delivered(peer, 7, arrived);
            }
            let scores = metrics.deadline_scores();
            assert_eq!(scores[&peer(1)], (2, Some(7)));
            // It delivered, though never first: not the same as a peer that is silent.
            assert_eq!(scores[&peer(2)], (0, Some(7)));
            assert!(!scores.contains_key(&peer(3)));
        }
    }

    #[test]
    fn headers_and_blocks_count_the_same() {
        let (metrics, now) = (PeerMetrics::default(), Instant::now());
        metrics.header_delivered(peer(1), 1, now);
        metrics.header_delivered(peer(1), 2, now);
        metrics.block_delivered(peer(2), 1, now);
        let scores = metrics.deadline_scores();
        assert_eq!((scores[&peer(1)].0, scores[&peer(2)].0), (2, 1));
    }

    /// The oldest slot makes room, a slot older than all of a full board is not
    /// taken, and a peer leaves with the last slot that shows it.
    #[test]
    fn a_board_holds_180_slots() {
        let (metrics, now) = (PeerMetrics::default(), Instant::now());
        let last = 1_000 + MAX_ENTRIES_TO_TRACK as u64;
        metrics.header_delivered(peer(1), 1_000, now);
        metrics.block_delivered(peer(1), 1_000, now);
        for slot in 1_001..=last {
            metrics.header_delivered(peer(2), slot, now);
            metrics.block_delivered(peer(2), slot, now);
        }
        assert_eq!(metrics.0.lock().headers.0.len(), MAX_ENTRIES_TO_TRACK);
        assert_eq!(metrics.0.lock().blocks.0.len(), MAX_ENTRIES_TO_TRACK);
        metrics.header_delivered(peer(3), 5, now);
        assert_eq!(metrics.0.lock().headers.oldest(), Some(1_001));

        metrics.header_delivered(peer(2), last + 1, now);
        let scores = metrics.deadline_scores();
        assert_eq!(scores[&peer(2)].0, 2 * MAX_ENTRIES_TO_TRACK as u64);
        assert!(!scores.contains_key(&peer(1)), "gone with its slot");
        assert!(!scores.contains_key(&peer(3)));
    }

    /// Pruning only when an entry can be too old forgets the same as pruning at every
    /// delivery, wherever the oldest slot goes, and nothing at or below it stays.
    #[test]
    fn nothing_older_than_the_boards_survives() {
        use rand::{rngs::StdRng, Rng, SeedableRng};
        let (metrics, now) = (PeerMetrics::default(), Instant::now());
        let mut rng = StdRng::seed_from_u64(1);
        let (mut joined, mut last_seen) = (HashMap::new(), HashMap::new());
        let mut forgotten = 0;
        for step in 0..20_000u64 {
            let peer = peer(rng.random_range(1..40));
            // Mostly forward, at times far back: another fork, or a peer that lags.
            let back = if rng.random_ratio(1, 20) { 400 } else { 5 };
            let slot = 1_000 + (step / 4).saturating_sub(rng.random_range(0..back));
            {
                let boards = metrics.0.lock();
                let oldest = boards.headers.oldest().min(boards.blocks.oldest());
                let oldest = oldest.unwrap_or(0);
                joined.retain(|_, joined| *joined > oldest);
                let before = last_seen.len();
                last_seen.retain(|_, seen| *seen > oldest);
                forgotten += before - last_seen.len();
            }
            if !last_seen.contains_key(&peer) {
                joined.entry(peer).or_insert(slot);
            }
            last_seen.insert(peer, slot);
            if rng.random_ratio(1, 2) {
                metrics.header_delivered(peer, slot, now);
            } else {
                metrics.block_delivered(peer, slot, now);
            }
            let boards = metrics.0.lock();
            assert_eq!(boards.joined, joined, "step {step}");
            assert_eq!(boards.last_seen, last_seen, "step {step}");
        }
        assert!(forgotten > 100, "forgot {forgotten} times");
    }

    /// With both boards full the oldest slot moves with every block, and still the
    /// entries are looked at about once in 180 slots.
    #[test]
    fn a_delivery_seldom_looks_at_every_peer() {
        let (metrics, now) = (PeerMetrics::default(), Instant::now());
        let mut looked = 0;
        for slot in 1..=18_000 {
            for port in 1..=5 {
                looked += u32::from(metrics.0.lock().prune());
                metrics.header_delivered(peer(port), slot, now);
            }
            looked += u32::from(metrics.0.lock().prune());
            metrics.block_delivered(peer(1), slot, now);
        }
        // 100 times 180 slots, 108,000 deliveries.
        assert!((50..=250).contains(&looked), "looked {looked} times");
    }

    /// Addresses that come, deliver and go do not add up, not even while no block
    /// arrives and the boards forget nobody.
    #[test]
    fn addresses_that_are_gone_do_not_pile_up() {
        let (metrics, now) = (PeerMetrics::default(), Instant::now());
        for n in 1..=3 * MAX_PEERS as u32 {
            let gone = SocketAddr::from((std::net::Ipv4Addr::from(n), 3001));
            metrics.header_delivered(gone, u64::from(n), now);
        }
        let boards = metrics.0.lock();
        assert_eq!(boards.joined.len(), MAX_PEERS);
        assert_eq!(boards.last_seen.len(), MAX_PEERS);
        assert_eq!(boards.headers.0.len(), MAX_ENTRIES_TO_TRACK);
    }
}
