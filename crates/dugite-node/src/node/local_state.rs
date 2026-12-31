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
//!
//! One case differs. With `DUGITE_DEFER_PHASE2_WINDOW`, which is off by default and has no
//! counterpart in cardano-node, the ledger is ahead of the visible chain by the blocks whose
//! Plutus scripts are still to be run, and a client is given the ledger's state. That is only so
//! for blocks that are older than the stability window (36 hours on mainnet).
//!
//! A client may ask for an older block of the volatile window as well, or for the immutable
//! tip, which is the window's oldest state. Its ledger state is rebuilt from the `LedgerSeq`
//! ([`LedgerSeq::rebuild_before`]) and walked in the same way. It is kept only as long as a
//! client holds it; whoever acquires the same block meanwhile is given the same state.
//!
//! With the state a client is given the block's UTxO set ([`AcquiredUtxos`]), taken at the
//! moment at which the block was found in the window. So it keeps both whatever the node does
//! to its chain afterwards.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use dugite_consensus::era_history::EraHistory;
use dugite_ledger::ledger_seq::LedgerSeq;
use dugite_ledger::LedgerState;
use dugite_network::codec::Point as CodecPoint;
use dugite_network::protocol::local_state_query::server::{failed_query, refused_query};
use dugite_network::protocol::local_state_query::{AcquireFailure, AcquireTarget};
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::time::EpochNo;
use dugite_storage::SharedChainDb;
use tokio::sync::{watch, Mutex, OwnedMutexGuard, OwnedRwLockReadGuard, RwLock};
use tokio::task::JoinError;
use tracing::{debug, info, warn};

use super::n2c_query::types::NodeStateSnapshot;
use super::n2c_query::{chain_point, not_in_window, slot_of, AcquiredState, QueryHandler};
use super::query::QueryConstants;
use super::serve::{same_block, AcquiredUtxos, COHERENCE_WAIT};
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

/// The block a client's target is.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Found {
    /// How many blocks the tip is ahead of it.
    pub(super) before_tip: usize,
    pub(super) point: Point,
}

/// Why a client's target cannot be given.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct NotFound {
    pub(super) failure: AcquireFailure,
    /// cardano-node would have it: see [`find`].
    pub(super) window_restarted: bool,
}

/// The block that `target` is in `seq`, where `immutable` is the tip of the ImmutableDB.
///
/// `openStateRefAtTarget` (ouroboros-consensus 5.5.0.0 `Storage/LedgerDB/V2.hs` L635-665): the
/// immutable tip is the window's anchor, a point is one of the window's or is refused
/// ([`not_in_window`]). The window holds the last `k` states and the anchor before them
/// (`getVolatileLedgerSeq`, L590-599). After a start the anchor can be older than the
/// ImmutableDB's tip; the window then begins at that tip, as cardano-node's does.
///
/// One state is dugite's own: a window restarted at a block that is not immutable
/// (`Node::reanchor_ledger_seq`, after a rollback below the window or a ledger found apart
/// from its deltas). cardano-node cannot get there: its LedgerDB never loses the states of
/// the last `k` blocks, so its immutable tip can always be acquired. Here the immutable
/// block's state is gone until the window is full again. It is refused as too old, which is
/// what a client is told that asks for a block before the window; the anchor would be the
/// state of another block than the client asked for.
pub(super) fn find(
    seq: &LedgerSeq,
    target: &AcquireTarget,
    immutable: &Point,
) -> Result<Found, NotFound> {
    let whole = seq.len();
    let (oldest, oldest_point) = match seq.find_rollback_n(immutable) {
        Some(n) => (n, immutable),
        None => (whole, seq.anchor_point()),
    };
    let restarted =
        oldest == whole && !seq.anchor_was_k_deep() && slot_of(oldest_point) > slot_of(immutable);
    let found = |before_tip, point: &Point| Found {
        before_tip,
        point: point.clone(),
    };
    match target {
        AcquireTarget::VolatileTip => Ok(found(0, &seq.tip_point())),
        AcquireTarget::ImmutableTip if restarted => Err(NotFound {
            failure: AcquireFailure::PointTooOld,
            window_restarted: true,
        }),
        AcquireTarget::ImmutableTip => Ok(found(oldest, oldest_point)),
        AcquireTarget::SpecificPoint(asked) => {
            let point = chain_point(asked);
            // Slot 0 with a hash of zeros is another spelling of the origin inside the node,
            // but as a client's point it is a block that does not exist.
            let is_a_block = matches!(asked, CodecPoint::Origin) || !point.denotes_origin();
            match seq.find_rollback_n(&point).filter(|n| *n <= oldest) {
                Some(n) if is_a_block => Ok(found(n, &point)),
                _ => {
                    let failure = not_in_window(asked, oldest_point);
                    Err(NotFound {
                        window_restarted: restarted
                            && failure == AcquireFailure::PointTooOld
                            && slot_of(&point) >= slot_of(immutable),
                        failure,
                    })
                }
            }
        }
    }
}

/// A state that a client may still hold.
struct Given {
    /// [`LocalStates::generation`] when its ledger was copied.
    generation: u64,
    point: Point,
    state: Weak<NodeStateSnapshot>,
}

/// Whether a fork switch is under way (`Node::switching_fork`), for whoever has to wait for its
/// end.
#[derive(Clone, Default)]
pub(crate) struct ForkSwitch {
    under_way: Arc<watch::Sender<bool>>,
    /// Whether the log says that clients wait for this switch.
    said: Arc<AtomicBool>,
}

impl ForkSwitch {
    pub(crate) fn begin(&self) {
        self.said.store(false, Ordering::SeqCst);
        self.under_way.send_replace(true);
    }

    pub(crate) fn end(&self) {
        self.under_way.send_replace(false);
    }

    pub(crate) fn is_under_way(&self) -> bool {
        *self.under_way.borrow()
    }

    async fn ended(&self) {
        // The sender is `self`.
        let _ = self.under_way.subscribe().wait_for(|on| !on).await;
    }

    /// One line for each switch, however many clients wait.
    fn say_that_clients_wait(&self, reader: &str) {
        if !self.said.swap(true, Ordering::SeqCst) {
            warn!(
                "{reader}: clients wait for the ledger, which is on its way to another fork. \
                 Each is refused after {} s",
                COHERENCE_WAIT.as_secs()
            );
        }
    }
}

/// The ledger, for whoever reads it from outside the run loop.
///
/// cardano-node changes its chain and its ledger in one step, after it has validated the new
/// chain (`switchTo`), so its readers never find a ledger on its way. They wait here until ours
/// has arrived.
#[derive(Clone)]
pub(crate) struct SettledLedger {
    ledger: Arc<RwLock<LedgerState>>,
    switching_fork: ForkSwitch,
    /// `Node::ledger_halt`: the node is stopping, on a ledger that may be no chain's.
    halt: watch::Receiver<Option<String>>,
}

impl SettledLedger {
    pub(crate) fn new(
        ledger: Arc<RwLock<LedgerState>>,
        switching_fork: ForkSwitch,
        halt: watch::Receiver<Option<String>>,
    ) -> Self {
        SettledLedger {
            ledger,
            switching_fork,
            halt,
        }
    }

    /// The ledger of a test without a node.
    #[cfg(test)]
    pub(crate) fn alone(ledger: Arc<RwLock<LedgerState>>) -> Self {
        Self::new(ledger, ForkSwitch::default(), watch::channel(None).1)
    }

    /// The ledger, locked, for `reader`, or why it cannot be had.
    pub(crate) async fn lock(
        &self,
        reader: &'static str,
    ) -> Result<OwnedRwLockReadGuard<LedgerState>, String> {
        self.lock_with(reader, Instant::now(), None).await
    }

    /// The ledger, locked, at a moment where it is at a block of the node's chain.
    ///
    /// Not so during a fork switch, and not while the `LedgerSeq` in `window` is at another
    /// block (see [`COHERENCE_WAIT`]) or, if its second part says so, is short of blocks. The
    /// lock is released between the looks. A switch is under way before it first locks the
    /// ledger for writing, so a ledger seen here without one is not on its way.
    ///
    /// On a node that halts the ledger may stay between two blocks of the chain for good, so
    /// the reader is refused at once. A switch that halts does so before it clears the flag:
    /// hence the order of the two looks.
    async fn lock_with(
        &self,
        reader: &'static str,
        started: Instant,
        window: Option<(&RwLock<LedgerSeq>, bool)>,
    ) -> Result<OwnedRwLockReadGuard<LedgerState>, String> {
        let mut said = false;
        loop {
            if !self.no_switch(reader, started).await {
                return Err(self.not_at_a_block());
            }
            let ledger = Arc::clone(&self.ledger).read_owned().await;
            let switching = self.switching_fork.is_under_way();
            if self.halt.borrow().is_some() {
                return Err("no state to acquire: the node is stopping".to_string());
            }
            let at_one_block = !switching
                && match window {
                    None => true,
                    Some((seq, whole)) => {
                        let seq = seq.read().await;
                        same_block(&ledger.tip.point, &seq.tip_point())
                            && !(whole && seq.is_incoherent())
                    }
                };
            if at_one_block {
                if said {
                    info!(
                        waited_ms = started.elapsed().as_millis() as u64,
                        "{reader}: the ledger is at the node's tip again"
                    );
                }
                return Ok(ledger);
            }
            drop(ledger);
            if switching {
                continue;
            }
            // The two are moved one after the other, which takes a moment.
            let waited = started.elapsed();
            if waited >= COHERENCE_WAIT {
                break;
            }
            if !said && waited >= Duration::from_secs(1) {
                said = true;
                warn!(
                    "{reader}: a client waits for its state, the ledger is being moved to \
                     another block"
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
            "{reader}: the ledger did not arrive at a block of the node's chain; refusing to \
             give a client a state from the way there"
        );
        Err(self.not_at_a_block())
    }

    fn not_at_a_block(&self) -> String {
        format!(
            "no state to acquire: the ledger was between two blocks for {} s; try again",
            COHERENCE_WAIT.as_secs()
        )
    }

    /// Wait until no fork switch is under way, or the node halts. False if a client that waits
    /// since `started` has waited long enough.
    async fn no_switch(&self, reader: &str, started: Instant) -> bool {
        if !self.switching_fork.is_under_way() {
            return true;
        }
        let halted = async {
            // Without a node, in tests, nothing halts it.
            if self.halt.clone().wait_for(Option::is_some).await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        let say = async {
            // A second. Most switches are shorter.
            tokio::time::sleep(COHERENCE_WAIT / 30).await;
            self.switching_fork.say_that_clients_wait(reader);
            std::future::pending::<std::convert::Infallible>().await
        };
        tokio::select! {
            biased;
            () = self.switching_fork.ended() => true,
            () = halted => true,
            never = say => match never {},
            () = tokio::time::sleep(COHERENCE_WAIT.saturating_sub(started.elapsed())) => {
                self.switching_fork.say_that_clients_wait(reader);
                false
            }
        }
    }
}

/// Gives local clients the state of a block of the volatile window, mostly the node's tip, and
/// builds it when there is none.
pub(crate) struct LocalStates {
    ledger: SettledLedger,
    ledger_seq: Arc<RwLock<LedgerSeq>>,
    era_history: Arc<RwLock<EraHistory>>,
    /// Asked for the immutable tip.
    chain_db: Arc<SharedChainDb>,
    /// Holds the last state; it changes only as a whole, to a finished one.
    handler: Arc<RwLock<QueryHandler>>,
    constants: QueryConstants,
    at_tip: Arc<AtomicBool>,
    metrics: Arc<NodeMetrics>,
    /// Advanced by [`Self::forget`].
    generation: AtomicU64,
    /// The epoch of the ledger, as [`Self::in_epoch`] or a build saw it last.
    epoch: AtomicU64,
    /// Held while a state is built, so that the clients that ask meanwhile wait for that one.
    last_build: Arc<Mutex<Option<Build>>>,
    /// The states given out, for the next client that acquires the same block.
    given: std::sync::Mutex<Vec<Given>>,
    /// Whether the refusal for a restarted window ([`find`]) has been logged.
    said_restarted: AtomicBool,
    /// Runs in each build, between the copy of the ledger and the walk.
    #[cfg(test)]
    pub(crate) before_walk: std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// The UTxO set of each acquisition, to see that it goes with the client.
    #[cfg(test)]
    pub(crate) utxos_given: std::sync::Mutex<Vec<Weak<AcquiredUtxos>>>,
}

impl LocalStates {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        ledger: SettledLedger,
        ledger_seq: Arc<RwLock<LedgerSeq>>,
        era_history: Arc<RwLock<EraHistory>>,
        chain_db: Arc<SharedChainDb>,
        handler: Arc<RwLock<QueryHandler>>,
        constants: QueryConstants,
        at_tip: Arc<AtomicBool>,
        metrics: Arc<NodeMetrics>,
    ) -> Self {
        LocalStates {
            ledger,
            ledger_seq,
            era_history,
            chain_db,
            handler,
            constants,
            at_tip,
            metrics,
            generation: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            last_build: Arc::default(),
            given: Default::default(),
            said_restarted: AtomicBool::new(false),
            #[cfg(test)]
            before_walk: std::sync::Mutex::new(None),
            #[cfg(test)]
            utxos_given: Default::default(),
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

    /// The state of `target`, or why there is none.
    ///
    /// The outer `Err` as [`Self::current`]'s, and also while the deltas of the window do not
    /// chain ([`LedgerSeq::is_incoherent`]): blocks are missing between them then.
    pub(crate) async fn acquire(
        self: &Arc<Self>,
        target: &AcquireTarget,
    ) -> Result<Result<AcquiredState, AcquireFailure>, String> {
        if *target == AcquireTarget::VolatileTip {
            return self.current().await.map(Ok);
        }
        let started = Instant::now();
        let last = Arc::clone(&self.last_build).lock_owned().await;
        // Before the ledger is locked. A tip that moves on meanwhile does so because the
        // window is full, and `find` does not ask for it then.
        let immutable = self.chain_db.read().await.get_immutable_tip_point();
        let immutable = immutable.unwrap_or(Point::Origin);
        let ledger = self.ledger_at_one_block(started, true).await?;
        // The ledger's lock keeps the window at the ledger's tip.
        let seq = Arc::clone(&self.ledger_seq).read_owned().await;
        let found = match find(&seq, target, &immutable) {
            Ok(found) => found,
            Err(not) => {
                if not.window_restarted && !self.said_restarted.swap(true, Ordering::Relaxed) {
                    warn!(
                        ?target,
                        window_start = %seq.anchor_point(),
                        immutable_tip = %immutable,
                        "Local state query: refusing a block as too old that is not: the \
                         ledger's window was started anew at a later block. It can be \
                         acquired again when the window is full. Not logged again"
                    );
                }
                return Ok(Err(not.failure));
            }
        };
        let utxos = AcquiredUtxos::at(&found.point, &ledger, &seq).flatten();
        let state = if found.before_tip == 0 {
            drop(seq);
            self.of_the_tip(ledger, last).await?
        } else if let Some(state) = self.given(&found.point) {
            state
        } else {
            self.build_older(ledger, seq, found.before_tip, last)
                .await
                .map_err(|e| failed_query(format!("the ledger state was not built: {e}")))?
        };
        Ok(Ok(self.for_a_client(state, utxos)))
    }

    fn for_a_client(
        &self,
        state: Arc<NodeStateSnapshot>,
        utxos: Option<Arc<AcquiredUtxos>>,
    ) -> AcquiredState {
        #[cfg(test)]
        if let Some(utxos) = &utxos {
            let mut given = self.utxos_given.lock().unwrap();
            given.push(Arc::downgrade(utxos));
        }
        AcquiredState { state, utxos }
    }

    /// The state of the block `point`, if a client holds it.
    fn given(&self, point: &Point) -> Option<Arc<NodeStateSnapshot>> {
        let generation = self.generation.load(Ordering::SeqCst);
        let given = self.given.lock().unwrap_or_else(|e| e.into_inner());
        given
            .iter()
            .filter(|g| g.generation == generation && same_block(&g.point, point))
            .find_map(|g| g.state.upgrade())
    }

    fn remember(&self, generation: u64, state: &Arc<NodeStateSnapshot>) {
        let mut given = self.given.lock().unwrap_or_else(|e| e.into_inner());
        given.retain(|g| g.state.strong_count() > 0);
        given.push(Given {
            generation,
            point: state.tip.point.clone(),
            state: Arc::downgrade(state),
        });
    }

    /// The state of the node's tip (see [`max_age`] for catch-up).
    ///
    /// `Err` when the ledger was not at one block of the node's chain for
    /// [`COHERENCE_WAIT`], when the node is stopping, or when the build panicked.
    ///
    /// All waiting is done here and not on a blocking thread, so a client that leaves, or the
    /// node's stop, ends it. Only a build that has begun runs to its end; its state is kept
    /// for the next client.
    pub(crate) async fn current(self: &Arc<Self>) -> Result<AcquiredState, String> {
        // From before the wait for another client's build: when that one gave up after the
        // whole time, those behind it must not each wait as long again.
        let started = Instant::now();
        let last = Arc::clone(&self.last_build).lock_owned().await;
        let ledger = self.ledger_at_one_block(started, false).await?;
        // The ledger's lock keeps the window at the ledger's tip.
        let seq = self.ledger_seq.read().await;
        if let Some(build) = *last {
            let max_age = max_age(self.at_tip.load(Ordering::Relaxed));
            // Before the look at the generation (see `forget`).
            let cached = self.handler.read().await.shared_state();
            if build.generation == self.generation.load(Ordering::SeqCst)
                && build.at.elapsed() < max_age
            {
                // A block that has left the window has no UTxO set any more.
                if let Some(utxos) = AcquiredUtxos::at(&cached.tip.point, &ledger, &seq) {
                    let state = cached;
                    return Ok(self.for_a_client(state, utxos));
                }
            }
        }
        let utxos = AcquiredUtxos::at(&ledger.tip.point, &ledger, &seq).flatten();
        drop(seq);
        let state = self.of_the_tip(ledger, last).await?;
        Ok(self.for_a_client(state, utxos))
    }

    /// The last state if it is that of the ledger's tip, or a new one.
    async fn of_the_tip(
        self: &Arc<Self>,
        ledger: OwnedRwLockReadGuard<LedgerState>,
        last: OwnedMutexGuard<Option<Build>>,
    ) -> Result<Arc<NodeStateSnapshot>, String> {
        if let Some(build) = *last {
            let cached = self.handler.read().await.shared_state();
            if build.generation == self.generation.load(Ordering::SeqCst)
                && same_block(&cached.tip.point, &ledger.tip.point)
            {
                return Ok(cached);
            }
        }
        self.build(ledger, last)
            .await
            .map_err(|e| failed_query(format!("the ledger state was not built: {e}")))
    }

    /// Build the state of the ledger as it is now, whatever was built before.
    pub(crate) async fn rebuild(self: &Arc<Self>) {
        let last = Arc::clone(&self.last_build).lock_owned().await;
        let ledger = Arc::clone(&self.ledger.ledger).read_owned().await;
        if let Err(e) = self.build(ledger, last).await {
            if e.is_panic() {
                std::panic::resume_unwind(e.into_panic());
            }
        }
    }

    /// The ledger, locked, at a moment where the `LedgerSeq` is at the same block (see
    /// [`SettledLedger::lock_with`]): the UTxO view of the acquired point needs both.
    ///
    /// With `window`, the deltas of the `LedgerSeq` must chain as well: an older state is
    /// rebuilt from them. The next re-anchor ends a time where they do not.
    async fn ledger_at_one_block(
        &self,
        started: Instant,
        window: bool,
    ) -> Result<OwnedRwLockReadGuard<LedgerState>, String> {
        let window = Some((&*self.ledger_seq, window));
        let ledger = self.ledger.lock_with("Local state query", started, window);
        ledger.await.map_err(refused_query)
    }

    /// Copy the ledger, release it, and build its state on a blocking thread.
    ///
    /// The thread owns both guards. When the build panics or nobody waits for it any more,
    /// `last` is released all the same, and the handler has the old state or a whole new one.
    async fn build(
        self: &Arc<Self>,
        ledger: OwnedRwLockReadGuard<LedgerState>,
        mut last: OwnedMutexGuard<Option<Build>>,
    ) -> Result<Arc<NodeStateSnapshot>, JoinError> {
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
            states.run_before_walk();

            let state = states.constants.state_of(&copy, utxo_count, &eras);
            // While the copy lives, the ledger copies what it changes and shares with it.
            drop(copy);
            let state = {
                let mut handler = states.handler.blocking_write();
                if generation == states.generation.load(Ordering::SeqCst) {
                    handler.update_state(state);
                    handler.shared_state()
                } else {
                    // Forgotten meanwhile: for the client that asked, not to be kept.
                    Arc::new(state)
                }
            };
            *last = Some(Build {
                at: Instant::now(),
                generation,
            });
            states.remember(generation, &state);
            states.count_build(&state, copied_in, locked.elapsed());
            state
        })
        .await
    }

    /// Build the state of the block `before_tip` blocks before the tip, as [`Self::build`]
    /// does the tip's: copy what it is made from, release the ledger, and make it on a blocking
    /// thread. `last` is only held, so that one state is built at a time. The last state stays
    /// the tip's.
    async fn build_older(
        self: &Arc<Self>,
        ledger: OwnedRwLockReadGuard<LedgerState>,
        seq: OwnedRwLockReadGuard<LedgerSeq>,
        before_tip: usize,
        last: OwnedMutexGuard<Option<Build>>,
    ) -> Result<Arc<NodeStateSnapshot>, JoinError> {
        let states = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _one_at_a_time = last;
            let locked = Instant::now();
            // All of one moment, as in `build`.
            let generation = states.generation.load(Ordering::SeqCst);
            let (mut spent, mut created) = (0, 0);
            for delta in seq.deltas().iter().rev().take(before_tip) {
                spent += delta.utxo_diff.deletes.len();
                created += delta.utxo_diff.inserts.len();
            }
            let utxo_count = (ledger.utxo.utxo_set.len() + spent).saturating_sub(created);
            let eras = states.era_history.blocking_read().clone();
            let rebuild = seq.rebuild_before(before_tip);
            drop(seq);
            drop(ledger);
            let copied_in = locked.elapsed();

            #[cfg(test)]
            states.run_before_walk();

            let copy = rebuild.build();
            // A ledger without a block is in no era: its history is the one a chain begins
            // with (`reconcile_era_history`).
            let eras = eras.up_to(if copy.tip.point.denotes_origin() {
                Era::Byron
            } else {
                copy.era
            });
            let state = Arc::new(states.constants.state_of(&copy, utxo_count, &eras));
            drop(copy);
            states.remember(generation, &state);
            states.count_build(&state, copied_in, locked.elapsed());
            state
        })
        .await
    }

    fn count_build(&self, state: &NodeStateSnapshot, copied_in: Duration, built_in: Duration) {
        self.metrics.query_state_locked.record(copied_in);
        self.metrics.query_state_build.record(built_in);
        self.metrics
            .query_state_builds_total
            .fetch_add(1, Ordering::Relaxed);
        debug!(
            tip = %state.tip,
            locked_ms = copied_in.as_millis() as u64,
            total_ms = built_in.as_millis() as u64,
            "Local state query: state built"
        );
    }

    #[cfg(test)]
    fn run_before_walk(&self) {
        let hook = self.before_walk.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
    }
}

#[cfg(test)]
impl super::Node {
    /// Build the state of the ledger as a test has left it, for `query_handler`.
    pub(crate) async fn update_query_state(&self) {
        self.local_states.rebuild().await;
    }
}
