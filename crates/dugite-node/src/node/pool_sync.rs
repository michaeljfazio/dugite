//! Keeps the mempool in step with the ledger, in a task of its own.
//!
//! cardano-node syncs its mempool on a thread that watches the tip (`forkSyncStateOnTipPointChange`,
//! ouroboros-consensus 12.0.1 `Mempool/Init.hs`), and judges the pool without a lock that block
//! application or a forger needs (`implSyncWithLedger`, `Mempool/Update.hs`). A pool of 25 MB takes
//! seconds to judge, and the next block or our own slot can come meanwhile. So the run loop only
//! says here that the ledger has moved ([`PoolSync::ledger_moved`]).
//!
//! A pass copies the ledger under its lock, which takes microseconds, and judges the pool on the
//! copy. It changes the pool only if the ledger is still where it was copied and no transaction has
//! left the pool. Otherwise it begins again, as often as that happens, and never holds the ledger
//! for longer (`goSync`). What it has found out about signatures and scripts it does not find out
//! again ([`CheckedAgain`]). Several blocks make one pass.
//!
//! Submitters go on meanwhile. They are judged on the ledger of the last pass that was committed
//! ([`dugite_mempool::Mempool::ledger`]), and so is what they see of the pool. What they add is
//! judged at the end of the pass (`revalidateDeltas`): they are kept out for the last
//! [`KEPT_OUT_FOR`] transactions and the commit ([`dugite_mempool::Mempool::begin_sync`]).
//!
//! That ledger holds on to the UTxO store's files of its time, also those that a compaction has
//! replaced since, until the next pass is committed. At worst that is about the size of the store
//! once more on disk.
//!
//! Until a pass is committed, the pool holds txs that the new ledger refuses. The forger judges
//! what it takes by itself ([`super::forge_snapshot::forge_snapshot`]).
//!
//! If a pass panics, the node stops, as cardano-node does: its thread is linked
//! (`forkLinkedWatcher`).
//!
//! Lock order: the pool's state (the sync window), then the ledger, then the era history, then
//! [`Due`].

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use dugite_consensus::EraHistory;
use dugite_ledger::validation::Phase2Basis;
use dugite_ledger::LedgerState;
use dugite_mempool::Mempool;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::TransactionHash;
use dugite_primitives::time::EpochNo;
use tokio::sync::{watch, RwLock};
use tracing::{debug, info};

use super::forge_snapshot::{
    horizon_at, mempool_params, mempool_slot, CheckedAgain, JudgeBy, JudgedPool,
};
use super::linked_task::{joined, LinkedTasks};
use super::local_state::ForkSwitch;
use crate::metrics::NodeMetrics;

/// How many transactions a pass judges at most while it keeps the submitters out (`syncDeltaCap`).
const KEPT_OUT_FOR: usize = 256;

/// But if they add more than that every time, it does so after this many rounds (`syncMaxIters`).
const ROUNDS: usize = 8;

pub(crate) struct PoolSync {
    mempool: Arc<Mempool>,
    ledger: Arc<RwLock<LedgerState>>,
    era_history: Arc<RwLock<EraHistory>>,
    /// Set while a fork switch is replayed: the ledger is then not at a tip of ours.
    switching_fork: ForkSwitch,
    metrics: Arc<NodeMetrics>,
    tasks: LinkedTasks,
    due: Mutex<Due>,
    /// How often the ledger has moved. A pass stops when this changes.
    pub(super) moves: AtomicU64,
    stopping: AtomicBool,
    /// Whether a pass runs or is asked for.
    busy: watch::Sender<bool>,
    #[cfg(test)]
    pub(super) test: ForTests,
}

/// What the next pass has to do.
#[derive(Default)]
struct Due {
    asked: bool,
    running: bool,
    /// The txs of the blocks since the last pass, to be published as mined when they leave.
    mined: HashSet<TransactionHash>,
    /// These leave, valid or not.
    evict: Vec<TransactionHash>,
    /// The protocol version and cost models of the ledger when it moved last.
    ///
    /// `reapplyValidatedTx` (cardano-ledger `Shelley/API/Mempool.hs`) validates a pooled tx in
    /// full only if the major protocol version is another than the one it was validated under, and
    /// otherwise skips what is static, the scripts among it. The node keeps no version with each
    /// tx, so it looks at every block, and a change there and back is seen too.
    basis: Option<Phase2Basis>,
    /// The basis has changed since the last pass, or a rollback leaves it open under which the
    /// pooled txs were validated.
    stale: bool,
    rolled_back: bool,
}

/// What a ledger must be for a pass over its copy to count.
#[derive(PartialEq)]
struct At(Point, EpochNo, Era);

impl At {
    fn of(ledger: &LedgerState) -> Self {
        At(ledger.tip.point.clone(), ledger.epoch, ledger.era)
    }
}

#[derive(PartialEq, Debug)]
enum Outcome {
    Committed,
    /// The ledger has moved meanwhile.
    Stale,
    /// A fork switch or the node's stop.
    Later,
}

impl PoolSync {
    pub(super) fn new(
        mempool: Arc<Mempool>,
        ledger: Arc<RwLock<LedgerState>>,
        era_history: Arc<RwLock<EraHistory>>,
        switching_fork: ForkSwitch,
        metrics: Arc<NodeMetrics>,
        tasks: LinkedTasks,
    ) -> Arc<Self> {
        Arc::new(PoolSync {
            mempool,
            ledger,
            era_history,
            switching_fork,
            metrics,
            tasks,
            due: Default::default(),
            moves: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
            busy: watch::channel(false).0,
            #[cfg(test)]
            test: Default::default(),
        })
    }

    fn due(&self) -> MutexGuard<'_, Due> {
        self.due.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Blocks were applied, whose transactions are `mined`.
    pub(super) async fn ledger_moved(self: &Arc<Self>, mined: &[TransactionHash]) {
        let basis = Phase2Basis::of(&self.ledger.read().await.epochs.protocol_params);
        self.due_now(|due| {
            due.stale |= basis.invalidates(due.basis.as_ref());
            due.basis = Some(basis);
            due.mined.extend(mined);
        });
        self.start().await;
    }

    /// The ledger was rolled back. A pass follows at once if `sync`; if not, the caller's next
    /// [`Self::ledger_moved`] or [`Self::resume`] makes one.
    pub(super) async fn rolled_back(self: &Arc<Self>, sync: bool) {
        self.due_now(|due| {
            due.stale = true;
            due.rolled_back = true;
        });
        if sync {
            self.start().await;
        }
    }

    /// These txs leave whether or not they are valid, and the rest is judged again
    /// (`implRemoveTxsEvenIfValid`, `Mempool/Update.hs`).
    pub(super) async fn evict(self: &Arc<Self>, txs: &[TransactionHash]) {
        self.due_now(|due| due.evict.extend(txs));
        self.start().await;
    }

    /// A fork switch begins: until its end the ledger is not at a tip of ours. Submitters are
    /// judged on the ledger from before it, so an empty pool, which has none, gets one here.
    pub(super) async fn switch_begins(&self) {
        // For writing, so that no pass over an empty pool, which takes that ledger away, and no
        // submitter who copies the node's is between its look at the flag and its end.
        let ledger = self.ledger.write().await;
        if self.mempool.needs_a_ledger() {
            self.mempool.begins_on(Arc::new(ledger.clone_for_mempool()));
        }
        self.switching_fork.begin();
    }

    /// Make the pass that a fork switch put off, if any.
    pub(super) async fn resume(self: &Arc<Self>) {
        let asked = self.due().asked;
        if asked {
            self.start().await;
        }
    }

    /// For the forger, whose block the pool may not be in step for: the basis that the pooled
    /// txs' scripts were run under, `None` if they are to run again, and the txs that are leaving.
    pub(super) fn for_a_block(&self) -> (Option<Phase2Basis>, HashSet<TransactionHash>) {
        let due = self.due();
        let basis = due.basis.clone().filter(|_| !due.stale);
        (basis, due.evict.iter().copied().collect())
    }

    /// The node stops: no pass begins, and one that runs ends at the next tx.
    pub(super) fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
    }

    /// Ask for a pass. One that runs is of no use any more: it sees that no later than `change`.
    fn due_now(&self, change: impl FnOnce(&mut Due)) {
        let mut due = self.due();
        self.moves.fetch_add(1, Ordering::SeqCst);
        due.asked = true;
        change(&mut due);
    }

    /// Make the passes that are asked for, unless a task does already.
    async fn start(self: &Arc<Self>) {
        let start = !std::mem::replace(&mut self.due().running, true);
        self.busy.send_replace(true);
        if start {
            let task = self.clone().run();
            self.tasks.spawn_may_end("mempool sync", task);
        }
        #[cfg(test)]
        if !self.test.in_background.load(Ordering::SeqCst) {
            self.idle().await;
        }
    }

    /// Make passes until none is asked for.
    async fn run(self: Arc<Self>) {
        loop {
            {
                let mut due = self.due();
                if !due.asked {
                    due.running = false;
                    self.busy.send_replace(false);
                    return;
                }
            }
            let sync = self.clone();
            // `None` when the runtime shuts down.
            let Some(outcome) = joined(tokio::task::spawn_blocking(move || {
                let mut checked = CheckedAgain::default();
                loop {
                    let outcome = sync.pass(&mut checked);
                    if outcome != Outcome::Stale {
                        return outcome;
                    }
                }
            }))
            .await
            else {
                return;
            };
            if outcome == Outcome::Later {
                let mut due = self.due();
                // Or [`Self::resume`] was here already and found this task running.
                if self.later() {
                    due.running = false;
                    self.busy.send_replace(false);
                    return;
                }
            }
        }
    }

    /// No pass now: a fork switch is under way, or the node stops.
    fn later(&self) -> bool {
        self.stopping.load(Ordering::SeqCst) || self.switching_fork.is_under_way()
    }

    /// One pass, on the ledger as it is now. For a thread that may block.
    fn pass(&self, checked: &mut CheckedAgain) -> Outcome {
        let started = Instant::now();
        // An empty pool needs no copy, only that nothing is added before the end of the pass.
        let window = || tokio::runtime::Handle::current().block_on(self.mempool.begin_sync());
        let empty = self.mempool.is_empty().then(window);
        let empty = empty.filter(|_| self.mempool.is_empty());
        let live = self.ledger.blocking_read();
        // The flag is set before a switch first changes the ledger, whose lock is held here.
        if self.later() {
            return Outcome::Later;
        }
        let at = At::of(&live);
        let moves = self.moves.load(Ordering::SeqCst);
        let basis = Phase2Basis::of(&live.epochs.protocol_params);
        let (evict, rerun_phase2) = {
            let mut due = self.due();
            due.asked = false;
            let rerun = due.stale || basis.invalidates(due.basis.as_ref());
            (due.evict.clone(), rerun)
        };
        let slot = mempool_slot(&live.tip.point).0;
        let (by, (params, era, endorser_block)) = {
            let eras = self.era_history.blocking_read();
            let by = JudgeBy {
                slot,
                slot_config: dugite_ledger::plutus::SlotConfig {
                    safe_zone_horizon_slot: horizon_at(&eras, &live, slot),
                    ..live.slot_config
                },
                era: eras.current_era(),
                rerun_phase2,
                evict: evict.iter().copied().collect(),
            };
            (by, mempool_params(&live, eras.current_era()))
        };
        if empty.is_some() {
            #[cfg(test)]
            self.test.in_a_pass();
            if rerun_phase2 {
                self.mempool.advance_phase2_generation();
            }
            self.mempool
                .follow_ledger(slot, &params, era, endorser_block);
            self.mempool.synced_empty();
            drop(live);
            let mut due = self.due();
            if self.moves.load(Ordering::SeqCst) == moves {
                *due = Due {
                    asked: due.asked,
                    running: due.running,
                    basis: Some(basis),
                    ..Due::default()
                };
            }
            return Outcome::Committed;
        }
        let ledger = Arc::new(live.clone_for_mempool());
        drop(live);
        let locked = started.elapsed();
        #[cfg(test)]
        self.test.in_a_pass();

        checked.under(basis.clone());
        let mut judged = JudgedPool::new(&self.mempool, &ledger, slot);
        let moved = || self.moves.load(Ordering::SeqCst) != moves;
        for _ in 0..ROUNDS {
            match judged.judge_added(&by, checked, || self.later() || moved()) {
                None => return self.dropped(started),
                Some(judged) if judged <= KEPT_OUT_FOR => break,
                Some(_) => {}
            }
        }
        // From here to the end no transaction is added. The slot, the capacity and the txs change
        // in one step for whoever reads the pool's snapshot.
        #[cfg(test)]
        ForTests::call(&self.test.at_the_end);
        let window = window();
        let mined = {
            // A block that comes after this look is for the next pass.
            let live = self.ledger.blocking_read();
            if self.later() || moved() || At::of(&live) != at || !judged.is_of_this_pool() {
                drop(live);
                drop(window);
                return self.dropped(started);
            }
            self.due().mined.clone()
        };
        #[cfg(test)]
        ForTests::call(&self.test.after_the_last_look);
        let before = self.mempool.len();
        let last = judged.judge_added(&by, checked, || false);
        if rerun_phase2 {
            // No submitter is between its judgement and its insert now, so this is only for one
            // that would insert without the pool's state.
            self.mempool.advance_phase2_generation();
        }
        self.mempool
            .follow_ledger(slot, &params, era, endorser_block);
        let evicted = judged.commit(&mined, Some(ledger.clone()));
        let after_rollback = {
            let mut due = self.due();
            due.mined.retain(|tx| !mined.contains(tx));
            // Not before they have left: a forger leaves out what is in it.
            due.evict.drain(..evict.len());
            // What was reported since the last look is for the next pass.
            if !moved() {
                due.stale &= !rerun_phase2;
                due.basis = Some(basis);
            }
            !due.stale && std::mem::take(&mut due.rolled_back)
        };
        drop(window);
        self.report();
        let ms = started.elapsed().as_millis() as u64;
        let locked_us = locked.as_micros() as u64;
        if before > 0 && (rerun_phase2 || after_rollback) {
            info!(
                txs = before,
                evicted,
                after_rollback,
                protocol_version = ledger.epochs.protocol_params.protocol_version_major,
                ms,
                locked_us,
                "Mempool: judged the pooled transactions again, with their scripts"
            );
        } else {
            debug!(
                txs = before,
                evicted, last, ms, locked_us, "Mempool: in step with the ledger"
            );
        }
        Outcome::Committed
    }

    /// The end of a pass that comes to nothing.
    fn dropped(&self, started: Instant) -> Outcome {
        if self.later() {
            self.due().asked = true;
            return Outcome::Later;
        }
        debug!(
            txs = self.mempool.len(),
            ms = started.elapsed().as_millis() as u64,
            "Mempool: the ledger moved while the pool was judged; judging it again"
        );
        Outcome::Stale
    }

    fn report(&self) {
        self.metrics.set_mempool_count(self.mempool.len() as u64);
        self.metrics
            .mempool_bytes
            .store(self.mempool.total_bytes() as u64, Ordering::Relaxed);
    }

    /// Returns when no pass runs or is asked for.
    #[cfg(test)]
    pub(super) async fn idle(&self) {
        let mut busy = self.busy.subscribe();
        // An error means that the node is gone.
        let _ = busy.wait_for(|busy| !*busy).await;
    }

    /// The same for a node that is given this pool.
    #[cfg(test)]
    pub(super) fn of_pool(&self, mempool: Arc<Mempool>) -> Arc<Self> {
        Self::new(
            mempool,
            self.ledger.clone(),
            self.era_history.clone(),
            self.switching_fork.clone(),
            self.metrics.clone(),
            self.tasks.clone(),
        )
    }

    /// Whether a pass runs or is asked for.
    #[cfg(test)]
    pub(super) fn is_busy(&self) -> bool {
        *self.busy.borrow()
    }

    /// The basis of the last block, `None` if the scripts are to run again.
    #[cfg(test)]
    pub(super) fn basis(&self) -> Option<Phase2Basis> {
        self.for_a_block().0
    }

    /// As if the pool had been synced with a ledger of these parameters.
    #[cfg(test)]
    pub(super) fn set_basis(
        &self,
        params: &dugite_primitives::protocol_params::ProtocolParameters,
    ) {
        let mut due = self.due();
        due.basis = Some(Phase2Basis::of(params));
        due.stale = false;
    }
}

#[cfg(test)]
type AtAPass = Box<dyn Fn() + Send>;

#[cfg(test)]
#[derive(Default)]
pub(super) struct ForTests {
    /// Do not wait for the pass, as in a node. Else whoever moves the ledger waits until the pool
    /// is in step.
    pub(super) in_background: AtomicBool,
    /// Called in each pass, before it judges.
    pub(super) at_a_pass: Mutex<Option<AtAPass>>,
    /// Called before a pass keeps the submitters out.
    pub(super) at_the_end: Mutex<Option<AtAPass>>,
    /// Called when a pass has found that the ledger has not moved, and commits.
    pub(super) after_the_last_look: Mutex<Option<AtAPass>>,
}

#[cfg(test)]
impl ForTests {
    fn call(hook: &Mutex<Option<AtAPass>>) {
        if let Some(f) = &*hook.lock().unwrap() {
            f();
        }
    }

    fn in_a_pass(&self) {
        if let Some(f) = &*self.at_a_pass.lock().unwrap() {
            f();
        }
    }
}
