//! The ledger state a local client acquires (LocalStateQuery), built when it asks.
//!
//! cardano-node reads its ledger at the moment of `MsgAcquire`:
//! `ChainDB.allocInRegistryReadOnlyForkerAtPoint` makes a forker of the CURRENT LedgerDB
//! (`Ouroboros/Consensus/Network/NodeToClient.hs`, ouroboros-consensus 5.5.0.0), and
//! `answerQuery` reads only that forker. dugite answers from a [`NodeStateSnapshot`], which
//! walks the whole ledger: about 1.4 s on mainnet's at epoch 334. It was built after every
//! block at the tip, on the task that applies blocks and checks leadership, whether or not a
//! local client was there.
//!
//! So a block builds nothing. An acquisition compares the tip of the last state with the
//! ledger's and builds a new one only if they differ, once for all clients that wait. The
//! ledger's lock is held to copy the ledger ([`LedgerState::clone_for_queries`]), not for the
//! walk, which runs on a blocking thread.
//!
//! The state, and the UTxO view that is reconstructed at its tip, are always those of one
//! block of the node's chain: never of a point that a fork switch only passes through.
//! cardano-node changes its chain and ledger together, after the new chain is validated
//! (`ChainSel.hs`, `switchTo`). It can answer with the old chain while it validates; dugite,
//! whose ledger is on its way then, lets the client wait.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dugite_consensus::era_history::EraHistory;
use dugite_ledger::ledger_seq::LedgerSeq;
use dugite_ledger::LedgerState;
use dugite_network::protocol::local_state_query::server::{failed_query, refused_query};
use dugite_primitives::time::EpochNo;
use tokio::sync::{watch, Mutex, OwnedMutexGuard, OwnedRwLockReadGuard, RwLock};
use tokio::task::JoinError;
use tracing::{debug, info, warn};

use super::n2c_query::types::NodeStateSnapshot;
use super::n2c_query::QueryHandler;
use super::query::QueryConstants;
use super::serve::{same_block, COHERENCE_WAIT};
use crate::metrics::NodeMetrics;

/// How old a state may be that a local client is given although the ledger has moved on.
///
/// At the tip: not at all. The state was once renewed at most every second there, and only
/// by a block: a skipped one left the acquired point behind the node's own chain until the
/// NEXT block. Measured on the devnet: 3.0 s and 4.0 s in which LocalStateQuery showed a
/// UTxO set older than the chain LocalTxSubmission judged by, so the node helped to build a
/// transaction and then rejected it. cardano-node cannot be in that state.
///
/// During catch-up: 30 s. Blocks follow each other without a pause there, and every
/// acquisition would build. The state lags then, but it is one block's.
pub(crate) fn max_age(at_tip: bool) -> Duration {
    if at_tip {
        Duration::ZERO
    } else {
        Duration::from_secs(30)
    }
}

/// The last state that was built. The state itself is in the query handler.
#[derive(Clone, Copy)]
struct Build {
    at: Instant,
    /// [`LocalStates::generation`] when the ledger was copied.
    generation: u64,
}

/// Gives local clients the state of the node's tip, and builds it when there is none.
pub(crate) struct LocalStates {
    ledger: Arc<RwLock<LedgerState>>,
    ledger_seq: Arc<RwLock<LedgerSeq>>,
    era_history: Arc<RwLock<EraHistory>>,
    /// Holds the last state; it changes only as a whole, to a finished one.
    handler: Arc<RwLock<QueryHandler>>,
    constants: QueryConstants,
    at_tip: Arc<AtomicBool>,
    /// `Node::switching_fork`.
    switching_fork: Arc<AtomicBool>,
    /// `Node::ledger_halt`: the node is stopping, on a ledger that may be no chain's.
    halt: watch::Receiver<Option<String>>,
    metrics: Arc<NodeMetrics>,
    /// Advanced by [`Self::forget`].
    generation: AtomicU64,
    /// The epoch of the ledger, as [`Self::in_epoch`] or a build saw it last.
    epoch: AtomicU64,
    /// Held while a state is built, so that the clients that ask meanwhile wait for that one.
    last_build: Arc<Mutex<Option<Build>>>,
    /// Runs in each build, between the copy of the ledger and the walk.
    #[cfg(test)]
    pub(crate) before_walk: std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl LocalStates {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        ledger: Arc<RwLock<LedgerState>>,
        ledger_seq: Arc<RwLock<LedgerSeq>>,
        era_history: Arc<RwLock<EraHistory>>,
        handler: Arc<RwLock<QueryHandler>>,
        constants: QueryConstants,
        at_tip: Arc<AtomicBool>,
        switching_fork: Arc<AtomicBool>,
        halt: watch::Receiver<Option<String>>,
        metrics: Arc<NodeMetrics>,
    ) -> Self {
        LocalStates {
            ledger,
            ledger_seq,
            era_history,
            handler,
            constants,
            at_tip,
            switching_fork,
            halt,
            metrics,
            generation: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            last_build: Arc::default(),
            #[cfg(test)]
            before_walk: std::sync::Mutex::new(None),
        }
    }

    /// The handler whose state this renews.
    pub(crate) fn handler(&self) -> Arc<RwLock<QueryHandler>> {
        Arc::clone(&self.handler)
    }

    /// The last state is not to be given out again, though the ledger's tip may still be the
    /// block it was built at, or it is young enough for catch-up. Its memory is freed, but
    /// for what a client has acquired.
    pub(crate) async fn forget(&self) {
        // First the generation: whoever still finds the empty state in the handler then sees
        // that it is not the last build's, and a build under way does not leave its state.
        self.generation.fetch_add(1, Ordering::SeqCst);
        let old = self
            .handler
            .write()
            .await
            .replace_state(NodeStateSnapshot::default());
        // Up to millions of entries, not to be freed on the task that applies blocks.
        tokio::task::spawn_blocking(move || drop(old));
    }

    /// The ledger is in `epoch` now. The state of an earlier one is forgotten: it holds that
    /// epoch's go snapshot and reward accounts, which the ledger has dropped, and on a node
    /// that nobody queries it would do so until the node stops.
    pub(crate) async fn in_epoch(&self, epoch: EpochNo) {
        if self.epoch.swap(epoch.0, Ordering::SeqCst) != epoch.0 {
            self.forget().await;
        }
    }

    /// A query handler with the state of the node's tip (see [`max_age`] for catch-up).
    ///
    /// `Err` when the ledger was not at one block of the node's chain for
    /// [`COHERENCE_WAIT`], when the node is stopping, or when the build panicked.
    ///
    /// All waiting is done here and not on a blocking thread, so a client that leaves, or the
    /// node's stop, ends it. Only a build that has begun runs to its end; its state is kept
    /// for the next client.
    pub(crate) async fn current(self: &Arc<Self>) -> Result<QueryHandler, String> {
        // From before the wait for another client's build: when that one gave up after the
        // whole time, those behind it must not each wait as long again.
        let started = Instant::now();
        let last = Arc::clone(&self.last_build).lock_owned().await;
        if let Some(build) = *last {
            let max_age = max_age(self.at_tip.load(Ordering::Relaxed));
            // Before the look at the generation (see `forget`).
            let cached = self.handler.read().await.detached();
            if !self.halted()
                && build.generation == self.generation.load(Ordering::SeqCst)
                && build.at.elapsed() < max_age
            {
                return Ok(cached);
            }
        }
        let ledger = self.ledger_at_one_block(started).await?;
        if let Some(build) = *last {
            let cached = self.handler.read().await.detached();
            if build.generation == self.generation.load(Ordering::SeqCst)
                && same_block(&cached.state().tip.point, &ledger.tip.point)
            {
                return Ok(cached);
            }
        }
        self.build(ledger, last)
            .await
            .map_err(|e| failed_query(format!("the ledger state was not built: {e}")))
    }

    /// The node is stopping because of its ledger or its database.
    fn halted(&self) -> bool {
        self.halt.borrow().is_some()
    }

    /// Build the state of the ledger as it is now, whatever was built before.
    pub(crate) async fn rebuild(self: &Arc<Self>) {
        let last = Arc::clone(&self.last_build).lock_owned().await;
        let ledger = Arc::clone(&self.ledger).read_owned().await;
        if let Err(e) = self.build(ledger, last).await {
            if e.is_panic() {
                std::panic::resume_unwind(e.into_panic());
            }
        }
    }

    /// The ledger, locked, at a moment where it is at a block of the node's chain.
    ///
    /// Not so during a fork switch, and not while the `LedgerSeq` is at another block (see
    /// [`COHERENCE_WAIT`]): the UTxO view of the acquired point needs both. The lock is
    /// released between the looks. `switching_fork` is set before the switch first locks the
    /// ledger for writing, so a ledger seen here with the flag clear is not on its way.
    ///
    /// On a node that halts the ledger may stay between two blocks of the chain for good, so
    /// the client is refused at once. A switch that halts does so before it clears the flag:
    /// hence the order of the two looks.
    async fn ledger_at_one_block(
        &self,
        started: Instant,
    ) -> Result<OwnedRwLockReadGuard<LedgerState>, String> {
        let mut said = false;
        loop {
            let ledger = Arc::clone(&self.ledger).read_owned().await;
            let switching = self.switching_fork.load(Ordering::SeqCst);
            if self.halted() {
                return Err(refused_query(
                    "no state to acquire: the node is stopping".to_string(),
                ));
            }
            if !switching
                && same_block(&ledger.tip.point, &self.ledger_seq.read().await.tip_point())
            {
                if said {
                    info!(
                        waited_ms = started.elapsed().as_millis() as u64,
                        "Local state query: the ledger is at the node's tip again"
                    );
                }
                return Ok(ledger);
            }
            drop(ledger);
            let waited = started.elapsed();
            if waited >= COHERENCE_WAIT {
                break;
            }
            if !said && waited >= Duration::from_secs(1) {
                said = true;
                warn!(
                    "Local state query: a client waits for its state, the ledger is being \
                     moved to another block"
                );
            }
            tokio::time::sleep(if waited < Duration::from_millis(100) {
                Duration::from_millis(2)
            } else {
                Duration::from_millis(50)
            })
            .await;
        }
        warn!(
            waited_s = COHERENCE_WAIT.as_secs(),
            "Local state query: the ledger did not arrive at a block of the node's chain; \
             refusing to give a client a state from the way there"
        );
        Err(refused_query(format!(
            "no state to acquire: the ledger was between two blocks for {} s; try again",
            COHERENCE_WAIT.as_secs()
        )))
    }

    /// Copy the ledger, release it, and build its state on a blocking thread.
    ///
    /// The thread owns both guards. When the build panics or nobody waits for it any more,
    /// `last` is released all the same, and the handler has the old state or a whole new one.
    async fn build(
        self: &Arc<Self>,
        ledger: OwnedRwLockReadGuard<LedgerState>,
        mut last: OwnedMutexGuard<Option<Build>>,
    ) -> Result<QueryHandler, JoinError> {
        let states = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let locked = Instant::now();
            // All of one moment: whoever changes one of them holds the ledger for writing.
            let generation = states.generation.load(Ordering::SeqCst);
            states.epoch.store(ledger.epoch.0, Ordering::SeqCst);
            let utxo_count = ledger.utxo.utxo_set.len();
            let eras = states.era_history.blocking_read().clone();
            let copy = ledger.clone_for_queries();
            drop(ledger);
            let copied_in = locked.elapsed();

            #[cfg(test)]
            {
                let hook = states.before_walk.lock().unwrap().clone();
                if let Some(hook) = hook {
                    hook();
                }
            }

            let state = states.constants.state_of(&copy, utxo_count, &eras);
            // While the copy lives, the ledger copies what it changes and shares with it.
            drop(copy);
            let handler = {
                let mut handler = states.handler.blocking_write();
                if generation == states.generation.load(Ordering::SeqCst) {
                    handler.update_state(state);
                    handler.detached()
                } else {
                    // Forgotten meanwhile: for the client that asked, not to be kept.
                    handler.with_pinned_state(Arc::new(state))
                }
            };
            *last = Some(Build {
                at: Instant::now(),
                generation,
            });
            let built_in = locked.elapsed();
            let metrics = &states.metrics;
            metrics.query_state_locked.record(copied_in);
            metrics.query_state_build.record(built_in);
            metrics
                .query_state_builds_total
                .fetch_add(1, Ordering::Relaxed);
            debug!(
                tip = %handler.state().tip,
                locked_ms = copied_in.as_millis() as u64,
                total_ms = built_in.as_millis() as u64,
                "Local state query: state built"
            );
            handler
        })
        .await
    }
}

#[cfg(test)]
impl super::Node {
    /// Build the state of the ledger as a test has left it, for `query_handler`.
    pub(crate) async fn update_query_state(&self) {
        self.local_states.rebuild().await;
    }
}
