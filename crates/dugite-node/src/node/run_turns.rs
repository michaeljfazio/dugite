//! Whose turn it is in the node's run loop.
//!
//! The run loop is one `tokio::select!` with `biased;`, and the arm that applies a fetched
//! block stands above the arms for maintenance, connect results, the governor, inbound
//! registration, peer failures, density disconnects, GSM changes and RTT samples. While a sync
//! keeps the block channel ready none of those was polled: an inbound peer was accepted and
//! never served, no peer was dialled, and a failed peer stayed.
//!
//! [`Turns`] gives the arms below the block arm a turn of their own. After a run of blocks
//! ([`RUN_BLOCKS`] of them, or [`RUN_TIME`] since the last turn, whichever comes first) with
//! more blocks waiting, the block arm is closed and every lower arm is polled in the loop's order. In a turn an arm is
//! open for its first item whatever the time, and for further items up to its share
//! ([`Lower::share`]) until [`TURN_TIME`] has passed. The turn ends when no open arm is ready;
//! then blocks are applied again. The bounds are hard ones:
//!
//! - Every lower arm that is ready gets at least one item in every turn, however long the
//!   items of the arms above it take: the time limit closes an arm only after its first item.
//!   An arm that is always ready (strangers can keep the inbound queue full) is closed after
//!   its share, so it cannot keep the arms below it out. A lower arm thus waits for one run of
//!   blocks (`RUN_TIME` and the block being applied at that moment) and, in the turn, for the
//!   items of the arms above it: their shares, or past `TURN_TIME` one item each.
//! - Blocks wait for one turn: the sum of the shares in items (43), or `TURN_TIME`, the item
//!   being served at that moment and then one item of each arm not yet served (7 at most).
//!   With slow items that is one slow item per arm, eight in all.
//!
//! A turn begins only when a block is waiting behind the one just applied. With the channel
//! empty the loop polls the lower arms anyway, and a turn would hold back a block that arrives
//! during it while the loop is marked as waiting for blocks (the ChainSel starvation stamp,
//! which is set after an apply that leaves the channel empty). So during a turn that stamp is
//! never "waiting". The run that was used up stays used up: the next apply that leaves a block
//! waiting begins the turn.
//!
//! Maintenance is the exception among the lower arms: in a turn it is open only when
//! [`MAINTENANCE_BLOCKS`] blocks were applied since it last ran. Its ticker is due every
//! 250 ms, and a pass confirms the deferred phase-2 window and copies to the ImmutableDB; in
//! every turn that would cut the deferred batches of a sync to a few blocks. Before the turns a
//! sync ran it every 256 blocks, by a forced call in the block arm; this keeps that rate and
//! the bound it gives the VolatileDB.
//!
//! The order in which blocks are applied does not change: the block arm is open or closed, and
//! nothing else reads its channel.
//!
//! The arms above the block arm (shutdown, a connection's end, the slot clock, forging,
//! reprocessing) are not part of this: they are polled first on every pass, in a turn too.

use std::time::{Duration, Instant};

/// Blocks applied in a row before the lower arms get a turn.
pub(crate) const RUN_BLOCKS: u32 = 16;
/// The longest run of blocks before the lower arms get a turn; the block that passes it is the
/// last. A block of a sync takes about 100 ms, so the count alone would be 1.6 s.
pub(crate) const RUN_TIME: Duration = Duration::from_millis(250);
/// After this long a turn serves each arm its first item only.
pub(crate) const TURN_TIME: Duration = Duration::from_millis(200);

/// Blocks applied since the last maintenance pass before a turn runs one.
pub(crate) const MAINTENANCE_BLOCKS: u32 = 256;

/// The arms of the run loop below the block arm, in the loop's order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lower {
    Maintenance,
    ConnectResult,
    Governor,
    Inbound,
    PeerFailure,
    DensityDisconnect,
    Gsm,
    Rtt,
}

impl Lower {
    pub(crate) const ALL: [Lower; 8] = [
        Lower::Maintenance,
        Lower::ConnectResult,
        Lower::Governor,
        Lower::Inbound,
        Lower::PeerFailure,
        Lower::DensityDisconnect,
        Lower::Gsm,
        Lower::Rtt,
    ];

    /// How many items of this arm one turn serves at most. A ticker or a watch has one thing to
    /// say; a queue is served a few items at a time, and what is left waits for the next turn.
    pub(crate) const fn share(self) -> u8 {
        match self {
            Lower::Maintenance | Lower::Governor | Lower::Gsm => 1,
            Lower::ConnectResult
            | Lower::Inbound
            | Lower::PeerFailure
            | Lower::DensityDisconnect
            | Lower::Rtt => 8,
        }
    }
}

/// Which arms the next pass of the loop may poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Open {
    /// The block arm.
    pub(crate) blocks: bool,
    /// The arm that ends a turn when no lower arm is ready: last in the loop, open in a turn.
    pub(crate) nothing_ready: bool,
    lower: [bool; Lower::ALL.len()],
}

impl Open {
    pub(crate) fn lower(&self, arm: Lower) -> bool {
        self.lower[arm as usize]
    }
}

#[derive(Debug)]
struct Turn {
    ends: Instant,
    served: [u8; Lower::ALL.len()],
}

/// See the module.
#[derive(Debug)]
pub(crate) struct Turns {
    run_began: Instant,
    blocks_in_run: u32,
    blocks_since_maintenance: u32,
    turn: Option<Turn>,
}

impl Turns {
    pub(crate) fn new(now: Instant) -> Self {
        Turns {
            run_began: now,
            blocks_in_run: 0,
            blocks_since_maintenance: 0,
            turn: None,
        }
    }

    /// The arms of the next pass. Ends a turn that is over.
    pub(crate) fn open(&mut self, now: Instant) -> Open {
        let over = self
            .turn
            .as_ref()
            .is_some_and(|turn| Lower::ALL.iter().all(|arm| !self.open_in(turn, *arm, now)));
        if over {
            self.end_turn(now);
        }
        match &self.turn {
            None => Open {
                blocks: true,
                nothing_ready: false,
                lower: [true; Lower::ALL.len()],
            },
            Some(turn) => Open {
                blocks: false,
                nothing_ready: true,
                lower: Lower::ALL.map(|arm| self.open_in(turn, arm, now)),
            },
        }
    }

    /// A block was applied. `more_waiting`: the block channel is not empty.
    pub(crate) fn block_applied(&mut self, now: Instant, more_waiting: bool) {
        self.blocks_in_run = self.blocks_in_run.saturating_add(1);
        self.blocks_since_maintenance = self.blocks_since_maintenance.saturating_add(1);
        let used_up = self.blocks_in_run >= RUN_BLOCKS
            || now.saturating_duration_since(self.run_began) >= RUN_TIME;
        if used_up && more_waiting && self.turn.is_none() {
            self.turn = Some(Turn {
                ends: now + TURN_TIME,
                served: [0; Lower::ALL.len()],
            });
        }
    }

    /// A lower arm took an item. Outside a turn no share is counted.
    pub(crate) fn served(&mut self, arm: Lower) {
        if arm == Lower::Maintenance {
            self.blocks_since_maintenance = 0;
        }
        if let Some(turn) = self.turn.as_mut() {
            let n = &mut turn.served[arm as usize];
            *n = n.saturating_add(1);
        }
    }

    /// No lower arm was ready in a turn: it is over.
    pub(crate) fn nothing_ready(&mut self, now: Instant) {
        if self.turn.is_some() {
            self.end_turn(now);
        }
    }

    fn end_turn(&mut self, now: Instant) {
        self.turn = None;
        self.run_began = now;
        self.blocks_in_run = 0;
    }
}

impl Turns {
    /// Whether `arm` may be polled in `turn`: for its first item always, for more up to its
    /// share while the turn's time lasts.
    fn open_in(&self, turn: &Turn, arm: Lower, now: Instant) -> bool {
        let due = arm != Lower::Maintenance || self.blocks_since_maintenance >= MAINTENANCE_BLOCKS;
        let served = turn.served[arm as usize];
        due && (served == 0 || (served < arm.share() && now < turn.ends))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is ready on every pass of the loop, and how long an item of each lower arm takes.
    #[derive(Clone, Copy)]
    struct Load {
        block: bool,
        lower: [bool; Lower::ALL.len()],
        item: [Duration; Lower::ALL.len()],
    }

    const BLOCK: Duration = Duration::from_millis(100);
    const ITEM: Duration = Duration::from_millis(1);

    fn load(block: bool, ready: &[Lower]) -> Load {
        Load {
            block,
            lower: Lower::ALL.map(|arm| ready.contains(&arm)),
            item: [ITEM; Lower::ALL.len()],
        }
    }

    impl Load {
        fn slow(mut self, arm: Lower, takes: Duration) -> Self {
            self.item[arm as usize] = takes;
            self
        }
    }

    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    enum Ran {
        Block,
        Lower(Lower),
        TurnOver,
        Waits,
    }

    /// One pass of the loop as its `biased` select makes it: the block arm, then the lower arms
    /// in order, then the arm that ends a turn; each only if [`Turns::open`] has it open and it
    /// is ready. The decisions are all `Turns`'s.
    fn pass(turns: &mut Turns, now: &mut Instant, load: Load) -> Ran {
        let open = turns.open(*now);
        if open.blocks && load.block {
            *now += BLOCK;
            // In these tests a ready block channel stays ready.
            turns.block_applied(*now, load.block);
            return Ran::Block;
        }
        for arm in Lower::ALL {
            if open.lower(arm) && load.lower[arm as usize] {
                turns.served(arm);
                *now += load.item[arm as usize];
                return Ran::Lower(arm);
            }
        }
        if open.nothing_ready {
            turns.nothing_ready(*now);
            return Ran::TurnOver;
        }
        Ran::Waits
    }

    fn run(load: Load, passes: usize) -> Vec<(Duration, Ran)> {
        let start = Instant::now();
        let mut now = start;
        let mut turns = Turns::new(now);
        (0..passes)
            .map(|_| {
                let ran = pass(&mut turns, &mut now, load);
                (now - start, ran)
            })
            .collect()
    }

    /// The longest time between two items of `arm` (and from the start to the first), and how
    /// many there were.
    fn longest_wait(log: &[(Duration, Ran)], arm: Lower) -> (Duration, usize) {
        let mut last = Duration::ZERO;
        let mut longest = Duration::ZERO;
        let mut times = 0;
        for (at, ran) in log {
            if *ran == Ran::Lower(arm) {
                longest = longest.max(*at - last);
                last = *at;
                times += 1;
            }
        }
        (longest, times)
    }

    const ALL_BUT_MAINTENANCE: [Lower; 7] = [
        Lower::ConnectResult,
        Lower::Governor,
        Lower::Inbound,
        Lower::PeerFailure,
        Lower::DensityDisconnect,
        Lower::Gsm,
        Lower::Rtt,
    ];

    /// The issue: with the block channel always ready, an inbound connection is registered
    /// within a second, and so is every other lower arm served. (Maintenance has its own rule,
    /// see its test.)
    #[test]
    fn every_lower_arm_is_served_within_a_second_while_blocks_keep_coming() {
        let log = run(load(true, &Lower::ALL), 400);
        for arm in ALL_BUT_MAINTENANCE {
            let (longest, times) = longest_wait(&log, arm);
            assert!(times >= 2, "{arm:?} was served {times} times");
            assert!(
                longest <= Duration::from_secs(1),
                "{arm:?} waited {longest:?}"
            );
        }
    }

    /// Arms whose every item takes longer than a whole turn's time do not keep the arms below
    /// them out: each ready arm gets one item per turn whatever the time. Here the connect
    /// results and the governor take 300 ms an item, and maintenance 300 ms when it is due.
    /// Stated bound for the arms below: a run of blocks (250 ms and a block of 100 ms), one
    /// slow item of each slow arm (900 ms), and the single items of the others.
    #[test]
    fn slow_arms_above_do_not_keep_the_arms_below_out() {
        let slow = Duration::from_millis(300);
        let bound = RUN_TIME + BLOCK + slow * 3 + Duration::from_millis(50);
        for inbound_full in [false, true] {
            let mut ready = vec![
                Lower::Maintenance,
                Lower::ConnectResult,
                Lower::Governor,
                Lower::PeerFailure,
                Lower::DensityDisconnect,
                Lower::Gsm,
                Lower::Rtt,
            ];
            if inbound_full {
                ready.push(Lower::Inbound);
            }
            let log = run(
                load(true, &ready)
                    .slow(Lower::Maintenance, slow)
                    .slow(Lower::ConnectResult, slow)
                    .slow(Lower::Governor, slow),
                3_000,
            );
            for arm in [
                Lower::PeerFailure,
                Lower::DensityDisconnect,
                Lower::Gsm,
                Lower::Rtt,
            ] {
                let (longest, times) = longest_wait(&log, arm);
                assert!(times >= 100, "{arm:?} was served {times} times");
                assert!(
                    longest <= bound,
                    "{arm:?} waited {longest:?}, inbound full: {inbound_full}"
                );
            }
            // Maintenance was due in some of those turns.
            assert!(longest_wait(&log, Lower::Maintenance).1 >= 1);
            // The blocks' side of it: past its time a turn serves one item an arm, so blocks
            // wait for eight items at most after the one that passed the limit.
            let mut without_a_block = 0;
            for (_, ran) in &log {
                if *ran == Ran::Block {
                    without_a_block = 0;
                } else {
                    without_a_block += 1;
                    assert!(without_a_block <= 2 + Lower::ALL.len(), "{without_a_block}");
                }
            }
        }
    }

    /// In a sync maintenance runs once every [`MAINTENANCE_BLOCKS`] blocks, as it did by the
    /// forced call in the block arm, and not in every turn; and it cannot starve: it is the
    /// first arm of the first turn after that many blocks, so a pass is at most
    /// `MAINTENANCE_BLOCKS + RUN_BLOCKS` blocks after the last, whatever the other arms do.
    /// With no turn it is never closed.
    #[test]
    fn maintenance_runs_in_a_turn_once_enough_blocks_were_applied_and_never_later() {
        for others in [&[][..], &ALL_BUT_MAINTENANCE[..]] {
            let mut ready = vec![Lower::Maintenance];
            ready.extend_from_slice(others);
            let log = run(load(true, &ready), 20_000);
            let mut blocks = 0u32;
            let mut runs = 0;
            for (_, ran) in &log {
                match ran {
                    Ran::Block => {
                        blocks += 1;
                        assert!(blocks <= MAINTENANCE_BLOCKS + RUN_BLOCKS, "{blocks} blocks");
                    }
                    Ran::Lower(Lower::Maintenance) => {
                        assert!(blocks >= MAINTENANCE_BLOCKS, "{blocks} blocks");
                        blocks = 0;
                        runs += 1;
                    }
                    _ => {}
                }
            }
            assert!(runs >= 3, "{runs} passes");
        }

        let start = Instant::now();
        let mut turns = Turns::new(start);
        assert!(
            turns.open(start).lower(Lower::Maintenance),
            "outside a turn"
        );
    }

    /// An arm that is always ready, as strangers can keep the inbound queue, takes its share of
    /// a turn and no more: the arms below it are served in the same turn and blocks go on.
    #[test]
    fn a_full_inbound_queue_keeps_neither_the_arms_below_it_nor_the_blocks_out() {
        let log = run(
            load(true, &[Lower::Inbound, Lower::PeerFailure, Lower::Rtt]),
            200,
        );
        let ran: Vec<Ran> = log.iter().map(|(_, ran)| *ran).collect();
        let first_turn: Vec<Ran> = ran
            .iter()
            .copied()
            .skip_while(|r| *r == Ran::Block)
            .take_while(|r| *r != Ran::Block)
            .collect();
        let count = |arm| first_turn.iter().filter(|r| **r == Ran::Lower(arm)).count();
        assert_eq!(count(Lower::Inbound), usize::from(Lower::Inbound.share()));
        assert_eq!(
            count(Lower::PeerFailure),
            usize::from(Lower::PeerFailure.share())
        );
        assert_eq!(count(Lower::Rtt), usize::from(Lower::Rtt.share()));
        // The longest stretch without a block: one turn, bounded by the shares.
        let most: usize = Lower::ALL.iter().map(|arm| usize::from(arm.share())).sum();
        let mut without_a_block = 0;
        for r in &ran {
            if *r == Ran::Block {
                without_a_block = 0;
            } else {
                without_a_block += 1;
                assert!(without_a_block <= most + 1, "{without_a_block} passes");
            }
        }
        // Blocks go on at their share of the passes: a run is three blocks here (250 ms at
        // 100 ms a block) and the turn after it 24 items and the pass that ends it, so 200
        // passes hold seven runs and the start of an eighth.
        let blocks = ran.iter().filter(|r| **r == Ran::Block).count();
        assert!((21..=24).contains(&blocks), "{blocks} blocks");
    }

    /// Past its time a turn gives an arm no second item, and an arm not yet served its first.
    #[test]
    fn the_time_limit_closes_an_arm_only_after_its_first_item() {
        let start = Instant::now();
        let mut turns = Turns::new(start);
        let mut now = start + RUN_TIME;
        turns.block_applied(now, true);
        assert!(!turns.open(now).blocks, "a turn");
        turns.served(Lower::Inbound);
        assert!(
            turns.open(now).lower(Lower::Inbound),
            "a second item in time"
        );
        now += TURN_TIME;
        let open = turns.open(now);
        assert!(!open.blocks, "the turn goes on for the arms not served");
        assert!(!open.lower(Lower::Inbound), "no second item past the time");
        assert!(open.lower(Lower::PeerFailure), "a first item past the time");
        turns.served(Lower::PeerFailure);
        assert!(!turns.open(now).lower(Lower::PeerFailure));
        turns.nothing_ready(now);
        assert!(turns.open(now).blocks, "over");
    }

    /// A run ends by time before the count: blocks of 100 ms give the lower arms a turn after
    /// three of them, not after sixteen.
    #[test]
    fn slow_blocks_end_a_run_by_time_and_fast_ones_by_count() {
        let slow = run(load(true, &[Lower::Governor]), 8);
        let before: usize = slow.iter().take_while(|(_, r)| *r == Ran::Block).count();
        assert_eq!(before, 3, "250 ms at 100 ms a block");

        let start = Instant::now();
        let mut turns = Turns::new(start);
        for n in 1..=RUN_BLOCKS {
            assert!(turns.open(start).blocks, "block {n}");
            turns.block_applied(start, true);
        }
        assert!(
            !turns.open(start).blocks,
            "a turn after {RUN_BLOCKS} blocks"
        );
    }

    /// With no block waiting behind the one applied there is no turn: the loop polls the lower
    /// arms anyway, and a block that arrives is not held back while the loop counts as waiting
    /// for blocks. The run stays used up, so the next apply with a block waiting begins one.
    #[test]
    fn no_turn_begins_while_the_block_channel_is_empty() {
        let start = Instant::now();
        let mut turns = Turns::new(start);
        let now = start + RUN_TIME * 4;
        turns.block_applied(now, false);
        let open = turns.open(now);
        assert!(open.blocks && !open.nothing_ready);
        assert!(Lower::ALL.iter().all(|arm| open.lower(*arm)));
        turns.block_applied(now, true);
        assert!(
            !turns.open(now).blocks,
            "a turn at the first apply with more waiting"
        );
    }

    /// The loop's last arm, which ends a turn when nothing is ready, is
    /// `tokio::task::yield_now()` and not a future that is ready at once: tokio's channels
    /// report "not ready" to a task that has used up its cooperative budget (128 operations
    /// without a yield), and an arm that is always ready would then end a turn in which items
    /// were waiting. This is the loop's shape with real channels and many more items than the
    /// budget: every turn serves the full share of a queue that is never empty.
    #[tokio::test]
    async fn a_turn_is_not_cut_short_when_the_task_has_used_up_its_budget() {
        let blocks = 2_000usize;
        let (block_tx, mut block_rx) = tokio::sync::mpsc::unbounded_channel();
        let (inbound_tx, mut inbound_rx) = tokio::sync::mpsc::unbounded_channel();
        for n in 0..blocks {
            block_tx.send(n).unwrap();
            for _ in 0..usize::from(Lower::Inbound.share()) {
                inbound_tx.send(n).unwrap();
            }
        }
        let start = Instant::now();
        let mut turns = Turns::new(start);
        let mut applied = 0usize;
        let mut in_this_turn = 0u8;
        let mut turns_seen = 0usize;
        while applied < blocks {
            // The time stands still: runs end by count, and a turn by its shares.
            let open = turns.open(start);
            tokio::select! {
                biased;
                Some(_) = block_rx.recv(), if open.blocks => {
                    applied += 1;
                    turns.block_applied(start, !block_rx.is_empty());
                }
                Some(_) = inbound_rx.recv(), if open.lower(Lower::Inbound) => {
                    turns.served(Lower::Inbound);
                    in_this_turn += 1;
                }
                _ = tokio::task::yield_now(), if open.nothing_ready => {
                    turns.nothing_ready(start);
                    assert_eq!(in_this_turn, Lower::Inbound.share(), "turn {turns_seen}");
                    in_this_turn = 0;
                    turns_seen += 1;
                }
            }
        }
        assert!(
            turns_seen >= blocks / RUN_BLOCKS as usize - 1,
            "{turns_seen} turns"
        );
    }

    /// A turn with nothing ready costs one pass, and the next run is a full one.
    #[test]
    fn a_turn_with_nothing_ready_ends_at_once() {
        let log = run(load(true, &[]), 9);
        let ran: Vec<Ran> = log.iter().map(|(_, ran)| *ran).collect();
        use Ran::{Block, TurnOver};
        assert_eq!(
            ran,
            [Block, Block, Block, TurnOver, Block, Block, Block, TurnOver, Block]
        );
    }

    /// Outside a turn nothing is closed and no share is counted.
    #[test]
    fn outside_a_turn_every_arm_is_open() {
        let start = Instant::now();
        let mut turns = Turns::new(start);
        for _ in 0..100 {
            turns.served(Lower::Inbound);
        }
        let open = turns.open(start);
        assert!(open.blocks && !open.nothing_ready);
        assert!(Lower::ALL.iter().all(|arm| open.lower(*arm)));
    }
}
