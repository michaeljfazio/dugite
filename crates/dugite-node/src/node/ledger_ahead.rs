//! The watchdog over a ledger that is ahead of the store.
//!
//! The ChainDB gets a block before the ledger does, so the ledger's tip is ahead of the ChainDB's
//! only after a start from a snapshot that is newer than the store: one from a Mithril import, or
//! of a database that lost its last blocks. The blocks in between come from peers. Until they are
//! there nobody is served a block after the store's, and the node forges none. cardano-node cannot
//! be in that state: it takes no snapshot that is newer than its ImmutableDB.
//!
//! While no block arrives, that is only logged: it can be the network, and pass. The node halts
//! when blocks from after the gap keep arriving ([`OverTheGap`]) and those in the gap do not.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dugite_primitives::block::Block;
use dugite_primitives::hash::Hash32;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::warn;

use super::{halt_for_ledger, Node};

/// How long neither tip may move while blocks from after the gap arrive, and how often a state
/// that lasts is logged. Long enough for a gap that fills slowly.
pub(super) const STALL: Duration = Duration::from_secs(300);

/// The blocks that arrived from after the gap. They show that the network goes on over our
/// ledger's tip, so that the node is not just without connections.
///
/// A peer can invent blocks, so one counts only if it follows our ledger's tip, over others that
/// count, and its header passes the full check against our ledger: a pool that leads the slot has
/// signed it. A Byron block has no such header and never counts.
#[derive(Default)]
pub(super) struct OverTheGap {
    /// The ledger's tip, and the blocks after it that count.
    chain: (Option<Hash32>, HashSet<Hash32>),
    count: Arc<AtomicU64>,
}

/// What one look at the tips says.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Nothing is wrong, or it has been said.
    Quiet,
    /// To be logged. Neither tip has moved for this long.
    Say(Duration),
    /// The node is to halt.
    Halt(Duration),
}

struct LedgerAhead {
    /// See [`STALL`].
    stall: Duration,
    ledger: u64,
    store: u64,
    over_the_gap: u64,
    /// When a tip last advanced, or the ledger was not ahead.
    since: Instant,
    said: Instant,
}

impl LedgerAhead {
    fn new(now: Instant, stall: Duration) -> Self {
        Self {
            stall,
            ledger: 0,
            store: 0,
            over_the_gap: 0,
            since: now,
            said: now,
        }
    }

    /// The slots of the two tips, and how many blocks have come from after the gap so far.
    fn look(&mut self, now: Instant, ledger: u64, store: u64, over_the_gap: u64) -> Verdict {
        let moved = ledger > self.ledger || store > self.store;
        let arriving = over_the_gap > self.over_the_gap;
        (self.ledger, self.store, self.over_the_gap) = (ledger, store, over_the_gap);
        // During a switch the ledger can be ahead for a moment, after any time of quiet.
        if moved || ledger <= store {
            (self.since, self.said) = (now, now);
            return Verdict::Quiet;
        }
        let stood = now - self.since;
        if arriving && stood >= self.stall {
            return Verdict::Halt(stood);
        }
        if now - self.said >= self.stall {
            self.said = now;
            return Verdict::Say(stood);
        }
        Verdict::Quiet
    }
}

impl Node {
    /// Count `block`, which a peer sent and which is on no chain of ours, if it is from after the
    /// gap between the store and the ledger (see [`OverTheGap`]).
    pub(super) async fn count_a_block_over_the_gap(&mut self, block: &Block) {
        let tip = self.ledger_state.read().await.tip.point.clone();
        let store = self.chain_db.read().await.get_tip().point;
        let Some(tip_hash) = tip.hash().filter(|_| tip.slot() > store.slot()) else {
            return;
        };
        let (from, chain) = &mut self.over_the_gap.chain;
        if from.as_ref() != Some(tip_hash) {
            *from = Some(*tip_hash);
            chain.clear();
        }
        let prev = block.prev_hash();
        if !block.era.is_shelley_based() || (prev != tip_hash && !chain.contains(prev)) {
            return;
        }
        let now = self.wall_clock_slot_for_header_arrival().await;
        if self.judge_header(block, now, false).await.is_err() {
            return;
        }
        self.over_the_gap.chain.1.insert(*block.hash());
        self.over_the_gap.count.fetch_add(1, Ordering::Relaxed);
        self.metrics
            .fetched_blocks_not_connecting
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn spawn_ledger_ahead_watchdog(
        &self,
        interval: Duration,
        stall: Duration,
        mut stopped: watch::Receiver<bool>,
    ) {
        let chain_db = Arc::clone(&self.chain_db);
        let ledger = Arc::clone(&self.ledger_state);
        let over_the_gap = Arc::clone(&self.over_the_gap.count);
        let halt = self.ledger_halt.clone();
        // It ends once it has halted the node.
        let tasks = &self.linked_tasks;
        tasks.spawn_may_end("apply watchdog", async move {
            let mut interval = tokio::time::interval(interval);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut ahead = LedgerAhead::new(Instant::now(), stall);
            loop {
                tokio::select! {
                    _ = interval.tick() => {}
                    _ = stopped.changed() => return,
                }
                let store_tip = chain_db.read().await.get_tip().point;
                let ledger_tip = ledger.read().await.tip.point.clone();
                let slot = |tip: &dugite_primitives::block::Point| tip.slot().map_or(0, |s| s.0);
                let (ledger_slot, store_slot) = (slot(&ledger_tip), slot(&store_tip));
                let arrived = over_the_gap.load(Ordering::Relaxed);
                match ahead.look(Instant::now(), ledger_slot, store_slot, arrived) {
                    Verdict::Quiet => {}
                    Verdict::Say(stood) => warn!(
                        %ledger_tip,
                        %store_tip,
                        for_secs = stood.as_secs(),
                        "The ledger is ahead of the stored blocks, and the blocks in between do \
                         not come. The node serves none after the stored ones, and forges none. \
                         Check the connections to peers. If there are some, restart the node"
                    ),
                    Verdict::Halt(stood) => {
                        let reason = format!(
                            "The ledger is at {ledger_tip}, and the stored blocks end before it, \
                             at {store_tip}. For {} s blocks from after the ledger's have come, \
                             and none of those in between.",
                            stood.as_secs()
                        );
                        let remedy = "Restart the node: it takes a ledger snapshot that is on the \
                                      stored chain, or replays that chain, and fetches the blocks \
                                      from there. If it halts for this reason again, import the \
                                      database again with `dugite-node mithril-import`.";
                        halt_for_ledger(&halt, &reason, remedy);
                        return;
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::client_error_tests::Log;
    use super::super::era_tag_tests::Harness;
    use super::*;
    use dugite_primitives::block::Point;
    use dugite_primitives::era::Era;
    use dugite_primitives::time::SlotNo;

    const MINUTE: Duration = Duration::from_secs(60);

    /// A look every 30 s until the verdict is to halt, or for three hours. What it said, with the
    /// minutes that have passed.
    fn looks(at: impl Fn(u64) -> (u64, u64, u64)) -> Vec<(u64, Verdict)> {
        let start = Instant::now();
        let mut ahead = LedgerAhead::new(start, STALL);
        let mut said = vec![];
        for look in 0..=360 {
            let now = start + MINUTE * look / 2;
            let (ledger, store, arrived) = at(u64::from(look));
            match ahead.look(now, ledger, store, arrived) {
                Verdict::Quiet => {}
                verdict => {
                    let halt = matches!(verdict, Verdict::Halt(_));
                    said.push((u64::from(look) / 2, verdict));
                    if halt {
                        break;
                    }
                }
            }
        }
        said
    }

    #[test]
    fn blocks_from_after_the_gap_halt_the_node_after_five_minutes() {
        let halt = |after| [(after, Verdict::Halt(5 * MINUTE))];
        assert_eq!(looks(|look| (534, 524, look)), halt(5));
        // From the last block that did connect.
        assert_eq!(looks(|look| (534, 500 + look.min(8), look)), halt(9));
    }

    #[test]
    fn without_blocks_it_is_said_again_and_again() {
        let expected: Vec<_> = (1..=36)
            .map(|n| (5 * n, Verdict::Say(5 * n as u32 * MINUTE)))
            .collect();
        assert_eq!(looks(|_| (534, 524, 3)), expected);
        // Also if some came at first.
        assert_eq!(looks(|look| (534, 524, look.min(9))), expected);
    }

    #[test]
    fn a_healthy_node_hears_nothing() {
        // Nothing happens at all, blocks are stored and not applied yet, a gap fills slowly.
        assert_eq!(looks(|look| (524, 524, look)), []);
        assert_eq!(looks(|look| (524, 534, look)), []);
        assert_eq!(looks(|look| (534, 100 + look / 9, look)), []);
        // A switch to a chain with a lower slot, long after the last block.
        let switch = |look| (534, if look == 300 { 533 } else { 534 }, look);
        assert_eq!(looks(switch), []);
    }

    /// [`STALL`] in the tests with a node.
    const LIMIT: Duration = Duration::from_millis(400);

    /// What arrives while the ledger is ahead of the store.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Arrives {
        /// The next blocks of the network's chain.
        TheChain,
        /// Blocks that no pool that leads the slot has signed: on our ledger's tip, and on a
        /// real block that is on it.
        Invented,
        /// The network's chain from its second block after our ledger's tip on.
        WithoutTheFirst,
    }

    /// The store has lost the ledger's last block. The blocks go the way of all that peers send.
    /// Returns the node, and after how long it halted, if it did in eight times [`LIMIT`].
    async fn with_a_gap(arrives: Arrives) -> (Harness, Option<Duration>) {
        let mut h = Harness::new(10).await;
        let a = h.bootstrap(Era::Conway, 10).await;
        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, 10, a.0 + 1, a.0 + 100, 2, a.1)
            .await;
        let b = *h.deliver(&cbor).await.hash();
        h.node.consensus.set_strict_verification(true);
        let store_tip = Point::Specific(SlotNo(a.0), a.1);
        h.node.unstore_block(b, &store_tip).await;
        let ahead = h.ledger_tip_point().await;
        assert_eq!(ahead.hash(), Some(&b), "control");
        assert_eq!(h.chain_db_tip_point().await.hash(), Some(&a.1), "control");

        let mut blocks = vec![];
        let (mut slot, mut prev) = (slot, b);
        for n in 0..10 {
            let honest = match arrives {
                Arrives::Invented => n == 0,
                Arrives::TheChain | Arrives::WithoutTheFirst => true,
            };
            let (from, number) = (slot + 1, 3 + n);
            let cbor = match honest {
                true => {
                    let found =
                        h.honest_leader_block(Era::Conway, 10, from, from + 100, number, prev);
                    let (at, cbor) = found.await;
                    slot = at;
                    cbor
                }
                false => {
                    // In a slot that the pool does not lead.
                    let mut at = from;
                    loop {
                        let cbor = h.forge_at(Era::Conway, 10, at, number, prev).await;
                        let block = h.decode(&cbor).unwrap();
                        h.node.skip_block_no_check_for_test = true;
                        let verdict = h.validate_strict(&block).await;
                        h.node.skip_block_no_check_for_test = false;
                        if verdict.is_err() {
                            slot = at;
                            break cbor;
                        }
                        at += 1;
                    }
                }
            };
            let hash = *h.decode(&cbor).unwrap().hash();
            if arrives != Arrives::Invented || n > 0 {
                prev = hash;
            }
            blocks.push(cbor);
        }
        if arrives == Arrives::WithoutTheFirst {
            blocks.remove(0);
        }

        let (_stop, stopped) = watch::channel(false);
        h.node
            .spawn_ledger_ahead_watchdog(LIMIT / 20, LIMIT, stopped);
        let start = Instant::now();
        let mut halted = None;
        let mut blocks = blocks.into_iter();
        while start.elapsed() < 8 * LIMIT && halted.is_none() {
            if let Some(cbor) = blocks.next() {
                h.deliver(&cbor).await;
            }
            tokio::time::sleep(LIMIT / 4).await;
            halted = h.node.ledger_halted().map(|_| start.elapsed());
        }
        assert_eq!(h.ledger_tip_point().await, ahead);
        assert_eq!(h.chain_db_tip_point().await.hash(), Some(&a.1));
        h.node.check_visible_chain().await;
        if halted.is_none() {
            h.node.visible_chain.assert_not_stored();
        }
        (h, halted)
    }

    /// The network's chain goes on over the ledger's tip, and the blocks before that do not come:
    /// the node halts, so that the process ends with an error and is started again.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_node_halts_when_only_blocks_from_after_the_gap_come() {
        let (h, halted) = with_a_gap(Arrives::TheChain).await;
        let halted = halted.expect("it halts");
        assert!(halted >= LIMIT, "{halted:?}");
        let why = h.node.ledger_halted().unwrap();
        assert!(why.contains("mithril-import"), "{why}");
        let count = &h.node.metrics.fetched_blocks_not_connecting;
        assert!(count.load(Ordering::Relaxed) >= 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn blocks_that_a_peer_invents_do_not_stop_the_node() {
        for (arrives, counted) in [(Arrives::Invented, 1), (Arrives::WithoutTheFirst, 0)] {
            let (h, halted) = with_a_gap(arrives).await;
            assert_eq!(halted, None, "{arrives:?}");
            let count = h.node.over_the_gap.count.load(Ordering::Relaxed);
            assert_eq!(count, counted, "{arrives:?}");
        }
    }

    /// The network can be gone for any time. The node says so and goes on.
    #[tokio::test(start_paused = true)]
    async fn the_node_goes_on_without_blocks() {
        let h = Harness::new(9).await;
        let ahead = Point::Specific(SlotNo(100), Hash32::from_bytes([1; 32]));
        h.node.ledger_state.write().await.tip.point = ahead;
        let (log, _guard) = Log::capture();
        let (_stop, stopped) = watch::channel(false);
        h.node
            .spawn_ledger_ahead_watchdog(MINUTE / 2, STALL, stopped);
        tokio::time::sleep(180 * MINUTE).await;
        assert_eq!(h.node.ledger_halted(), None);
        let said = log.lines_with("do not come").len();
        assert!((35..=36).contains(&said), "{said}");
    }
}
