//! Genesis State Machine (GSM) for bootstrap from genesis.
//!
//! Manages the node's sync progression through three states:
//! - **PreSyncing**: Waiting for enough trusted big ledger peers (HAA)
//! - **Syncing**: Active block download with LoE/GDD protection
//! - **CaughtUp**: Normal Praos operation at chain tip
//!
//! It runs in both consensus modes, as `NodeKernel.hs` L284-334 (ouroboros-consensus
//! 5.5.0.0) forks it without looking at the mode. In Praos mode there is no LoE and no
//! GDD, and the state decides three things only: whether bootstrap peers are required
//! (`requiresBootstrapPeers`), the fetch mode (`readFetchModeDefault`) and whether a
//! ledger snapshot is delayed. A Praos node that uses ledger peers or peer sharing and no
//! bootstrap peers stays in PreSyncing for good, at the tip too
//! (`outboundConnectionsState`, cardano-diffusion `Governor/Types.hs` L94-96), so a
//! reader that means "Genesis sync" asks [`GsmSnapshot::genesis_sync`], never the state
//! alone.
//!
//! The GSM runs as a background task, monitoring peer counts and tip age
//! to drive state transitions. It also enforces the Limit on Eagerness (LoE)
//! and runs the Genesis Density Disconnector (GDD).
//!
//! ## LoE semantics
//!
//! The Limit on Eagerness constrains chain **selection** — how far the selected
//! chain may extend beyond the intersection of the current candidate fragments
//! — NOT immutable finalisation. In `ouroboros-consensus`, `copyToImmutableDB`
//! runs unconditionally on k-depth alone and is never gated by the LoE/GSM
//! state; PreSyncing freezes the selected tip (so there is nothing new to
//! finalise), but the flush mechanism itself is always live. dugite finalises
//! k-deep in EVERY consensus mode (`flush_to_immutable_batch_retain`); the LoE
//! must NOT gate the volatile→immutable flush (an earlier build did, which froze
//! the immutable tip during Byron PreSyncing and grew the VolatileDB without
//! bound).
//!
//! State to LoE (Haskell `setGetLoEFragment`, `Node/Genesis.hs` L260-278):
//! - **PreSyncing**: the empty fragment at the immutable tip, so selection may
//!   reach `k` blocks past it.
//! - **Syncing**: the peers' shared candidate prefix from the immutable tip.
//! - **CaughtUp**: disabled.
//!
//! `compute_loe_slot()` reports the LoE tip's slot, for diagnostics only.
//!
//! ## GDD (Genesis Density Disconnector)
//!
//! During Syncing state the GSM keeps each peer's candidate suffix beyond the
//! LoE tip (`GddPeer` in `genesis_governor`). On each GDD evaluation
//! `density_bounds` counts the blocks of each suffix within the genesis window
//! of `sgen` slots after the LoE tip, and
//! the 4-guard Haskell `densityDisconnect` algorithm is applied pairwise:
//! a peer is disconnected when its density upper-bound is dominated by
//! another peer's density lower-bound, subject to idling, signal, and
//! meaningful-comparison guards.
//!
//! ## GSM Actor
//!
//! `run_gsm_actor` owns the `GenesisStateMachine` and communicates with
//! the rest of the node via channels:
//! - **`GsmEvent`** (mpsc): events from ChainSync, BlockFetch, networking
//! - **`GsmSnapshot`** (watch): current state broadcast to consumers
//! - **`GddAction`** (mpsc): disconnect commands sent to the peer manager
//!
//! ## Current Limitations
//!
//! - **Genesis-specific peer selection**: Full Genesis requires a dedicated
//!   peer selection policy that prioritises big ledger peers (BLPs). Currently,
//!   peer selection uses the standard P2P governor policy.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::connection_number::ConnectionNumber;
use crate::genesis_peer_state::{CandidateFragment, PeerChainState};
use dugite_network::codec::Point;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

// ── Sync state ──────────────────────────────────────────────────────────────

/// Genesis sync state matching Ouroboros Genesis specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenesisSyncState {
    /// Waiting for enough trusted big ledger peers (HAA satisfied)
    PreSyncing,
    /// Active block download with LoE/GDD protection
    Syncing,
    /// Normal Praos operation — node is at or near chain tip
    CaughtUp,
}

impl std::fmt::Display for GenesisSyncState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GenesisSyncState::PreSyncing => write!(f, "PreSyncing"),
            GenesisSyncState::Syncing => write!(f, "Syncing"),
            GenesisSyncState::CaughtUp => write!(f, "CaughtUp"),
        }
    }
}

// ── Event / snapshot / action types ─────────────────────────────────────────

/// Outcome of a resolved CSJ objection.
///
/// Mirrors Haskell's `CsjOutcome` used in `csjGsmHandler`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // diagnostics-only CSJ-objection events; objectors are also caught by the all-idling CaughtUp check
pub enum CsjObjectionOutcome {
    /// GDD comparison resolved in the dynamo's favour — adopt the dynamo chain.
    DynamoWins,
    /// GDD comparison resolved in the objector's favour — retain the objector chain.
    ObjectorWins,
}

/// Event sent to the GSM actor from producers (ChainSync, BlockFetch, networking).
// CSJ diagnostics events (JumpAgreed / ObjectionRaised / ObjectionResolved).
// The GSM CaughtUp predicate already blocks on objectors via the all-peers-
// idling check (an objector is streaming, not idling), so these events are a
// diagnostics-grade gate; they have no live producer at present.
#[allow(dead_code)]
#[derive(Debug)]
pub enum GsmEvent {
    /// A new peer has been registered with known intersection and tip.
    PeerRegistered {
        addr: SocketAddr,
        intersection_slot: u64,
        tip_slot: u64,
    },
    /// A peer has disconnected.
    PeerDisconnected { addr: SocketAddr },
    /// A block was received from a peer at the given slot.
    BlockReceived { addr: SocketAddr, slot: u64 },
    /// A peer's tip slot was updated (e.g., new header announcement).
    PeerTipUpdated { addr: SocketAddr, tip_slot: u64 },
    /// A peer's ChainSync client has become idle (awaiting next header).
    PeerIdling { addr: SocketAddr },
    /// A peer's ChainSync client has become active again.
    PeerActive { addr: SocketAddr },
    /// Periodic status update from the sync pipeline.
    SyncStatus {
        /// Number of ACTIVE (hot) big-ledger peers — the HAA input
        /// (Haskell `activeNumBigLedgerPeers`).
        active_blp_count: usize,
        /// Block number of the current selection tip — the
        /// candidate-vs-selection comparison baseline (Haskell
        /// `getCurrentSelection` in `blockUntilCaughtUp`).
        selection_block_no: u64,
        /// Header hash of the current selection tip (`None` = Origin): two
        /// selections are the same when their head points are (Haskell
        /// `equivalent = (==) `on` (AF.headPoint . fst)`, `NodeKernel.hs` L308).
        selection_hash: Option<[u8; 32]>,
        /// LIVE age of the selection tip in seconds (now − slot wallclock):
        /// the `durationUntilTooOld` input. Computed by the emitter each
        /// tick — never a scrape-refreshed gauge (audit gsm-11).
        tip_age_secs: u64,
    },

    // ── CSJ Phase C events — constructed in csj_orchestrator (lib target) ───
    // The binary target's dead-code pass cannot see csj_orchestrator so it
    // reports these variants as unused; suppress that false positive.
    /// A jumper peer agreed to the proposed jump point and has found the
    /// intersection on its own chain (CSJ `IntersectFound`).
    ///
    /// (Diagnostics.) Indicates a jumper transitioned
    /// `LookingForIntersection → FoundIntersection`.  Informational only —
    /// the GSM records it for diagnostics and future LoP extension points.
    JumpAgreed {
        /// The peer that agreed.
        peer: SocketAddr,
        /// The agreed intersection point.
        point: Point,
    },

    /// A jumper peer could **not** find the jump point on its own chain and
    /// has entered objector/bisection mode (`MsgIntersectNotFound`).
    ///
    /// The GSM records the objection and **blocks the `Syncing → CaughtUp`
    /// transition** until it is resolved (Haskell LoP — Limit on Patience).
    ObjectionRaised {
        /// The objecting peer.
        peer: SocketAddr,
        /// Lower bound of the bisection range (inclusive).
        lo: Point,
        /// Upper bound of the bisection range (inclusive).
        hi: Point,
    },

    /// An earlier objection has been resolved by the GDD density comparison.
    ///
    /// (Diagnostics.) Indicates an objection was resolved by the GDD.
    /// Once all outstanding objections are resolved, the LoP gate is lifted
    /// and `CaughtUp` transitions become possible again.
    ObjectionResolved {
        /// The previously objecting peer.
        peer: SocketAddr,
        /// How the GDD decided.
        outcome: CsjObjectionOutcome,
    },
}

/// Broadcast snapshot of the current GSM state.
///
/// Published via a `watch` channel so consumers always see the latest value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GsmSnapshot {
    /// Current sync state.
    pub state: GenesisSyncState,
    /// Limit on Eagerness slot, or `None` if unconstrained: in CaughtUp, and in every
    /// state where the LoE does not run (Praos mode, or `EnableLoEAndGDD` false).
    pub loe_slot: Option<u64>,
    /// Whether the node runs in Genesis mode. It never changes.
    pub genesis_mode: bool,
}

impl GsmSnapshot {
    /// The most restrictive snapshot, before the GSM has decided its first state.
    pub fn undecided(genesis_mode: bool) -> Self {
        Self::starting_in(GenesisSyncState::PreSyncing, genesis_mode, genesis_mode)
    }

    /// The snapshot of a GSM that starts in `state`. `loe`: whether the LoE runs.
    pub fn starting_in(state: GenesisSyncState, genesis_mode: bool, loe: bool) -> Self {
        GsmSnapshot {
            state,
            loe_slot: (loe && state != GenesisSyncState::CaughtUp).then_some(0),
            genesis_mode,
        }
    }

    /// Whether the node syncs under the rules of Genesis mode (`GenesisFetchMode`):
    /// never in Praos mode, where a state below CaughtUp says nothing of the kind.
    pub fn genesis_sync(&self) -> bool {
        self.genesis_mode && self.state != GenesisSyncState::CaughtUp
    }

    /// Haskell `gsmStateToLedgerJudgement` (`Node/GSM.hs`): `TooOld` below CaughtUp.
    pub fn ledger_too_old(&self) -> bool {
        self.state.ledger_too_old()
    }
}

impl GenesisSyncState {
    /// See [`GsmSnapshot::ledger_too_old`].
    pub fn ledger_too_old(self) -> bool {
        self != GenesisSyncState::CaughtUp
    }
}

/// Actions the GSM actor emits for the peer manager to execute.
#[derive(Debug)]
pub enum GddAction {
    /// Disconnect this peer — GDD determined that it is on a sparse chain, on this
    /// connection. The peer may have another one by the time this is read.
    DisconnectPeer(SocketAddr, ConnectionNumber),
}

// ── Configuration ───────────────────────────────────────────────────────────

/// Configuration for the Genesis State Machine.
#[derive(Debug, Clone)]
pub struct GsmConfig {
    /// Minimum active big ledger peers to transition PreSyncing → Syncing.
    pub min_active_blp: usize,
    /// Maximum tip age (seconds) to consider the node "caught up".
    /// Used at startup and to leave CaughtUp; not to enter it from Syncing.
    pub max_caught_up_age_secs: u64,
    /// Time (seconds) the node stays in CaughtUp after entering it from
    /// Syncing, whatever its selection's age (Haskell `minCaughtUpDuration`,
    /// `Node/GSM.hs` L310-313). A node that starts in CaughtUp has none.
    pub min_caught_up_dwell_secs: u64,
    /// Maximum random bonus (seconds) added to `max_caught_up_age_secs` for a
    /// selection seen young, drawn once per stay in CaughtUp (Haskell
    /// `uniformR (0, 300)`, `Node/GSM.hs` L320-338), so that the nodes of a
    /// network do not all leave CaughtUp at once.
    pub anti_thundering_herd_max_secs: u64,
    /// Minimum interval (milliseconds) between GDD evaluations.
    /// Rate-limits the pairwise comparison to avoid CPU spikes with many peers.
    pub gdd_rate_limit_ms: u64,
    /// Security parameter `k` — the maximum rollback depth.
    /// Used by GDD guard 3 ("offers more than k").
    pub security_param_k: u64,
    /// Path for the caught_up marker file.
    pub marker_path: PathBuf,
    /// Whether the LoE and the GDD run (`EnableLoEAndGDD`, default true). When
    /// they do not, the LoE stays disabled in every state, no peer is
    /// disconnected for density and chain selection is never re-triggered
    /// (Haskell `LoEAndGDDDisabled`, `NodeKernel.hs` L347-348).
    pub loe_and_gdd_enabled: bool,
}

impl Default for GsmConfig {
    fn default() -> Self {
        GsmConfig {
            min_active_blp: 5,
            max_caught_up_age_secs: 1200,       // 20 minutes
            min_caught_up_dwell_secs: 1200,     // 20 minutes
            anti_thundering_herd_max_secs: 300, // up to 5 minutes jitter
            gdd_rate_limit_ms: 1000,            // Haskell `defaultGDDRateLimit`
            security_param_k: 2160,             // mainnet default
            marker_path: PathBuf::from("caught_up.marker"),
            loe_and_gdd_enabled: true,
        }
    }
}

// ── GenesisStateMachine ─────────────────────────────────────────────────────

/// The Genesis State Machine.
///
/// Tracks sync state from the lossless per-peer registry
/// (`genesis_peer_state::PeerStateRegistry` — the Haskell per-peer
/// `ChainSyncState` TVar analogue). The GDD density evaluation and the LoE
/// fragment computation live in `genesis_governor` (pure) and are driven by
/// `run_gsm_actor` below.
pub struct GenesisStateMachine {
    config: GsmConfig,
    state: GenesisSyncState,
    /// Whether the node runs in Genesis mode: only then are there an LoE and a GDD.
    genesis_mode: bool,
    /// Lossless per-peer chain state, written by the ChainSync tasks.
    registry: std::sync::Arc<crate::genesis_peer_state::PeerStateRegistry>,
    /// When the GSM entered CaughtUp from Syncing, until the minimum stay is
    /// over. `None` in every other state and when the GSM started in CaughtUp.
    min_stay_since: Option<Instant>,
    /// The selection whose age is being watched in CaughtUp and the bonus of
    /// this stay, `None` until the first look at the selection.
    watched: Option<Watched>,
    /// Test override of the random bonus.
    #[cfg(test)]
    fixed_jitter: Option<u64>,
    /// Set of peers with an unresolved CSJ objection (diagnostics-grade CSJ
    /// gate; NOT Haskell's Limit on Patience — the real LoP is the leaky
    /// bucket in the ChainSync client).
    pending_objections: HashSet<SocketAddr>,
    /// LoE tip slot from the last governor evaluation (Syncing only) —
    /// feeds the `GsmSnapshot.loe_slot` metric.
    last_loe_tip_slot: u64,
}

/// The selection tip as the GSM reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionTip {
    /// Block number, compared with the candidates' heads.
    pub block_no: u64,
    /// Header hash, `None` = Origin.
    pub hash: Option<[u8; 32]>,
}

/// A selection known only by its block number, for tests.
#[cfg(test)]
impl From<u64> for SelectionTip {
    fn from(block_no: u64) -> Self {
        SelectionTip {
            block_no,
            hash: None,
        }
    }
}

/// Haskell's `getCandidateOverSelection` (`GsmView`), which the node answers from its
/// current chain.
pub trait CandidateOverSelection: Send + Sync + 'static {
    /// Whether every one of `candidates` meets our current chain and is not better
    /// (`WhetherCandidateIsBetter False`); `false` for `None`. They are asked for once
    /// our chain can no longer change, as Haskell reads both in one transaction.
    fn none_is_better(
        &self,
        candidates: impl FnOnce() -> Option<Vec<(SocketAddr, CandidateFragment)>> + Send,
    ) -> impl std::future::Future<Output = bool> + Send;
}

/// Tests without a ChainDB: a candidate is better if its block number is higher.
#[cfg(test)]
fn none_is_longer(candidates: &[(SocketAddr, CandidateFragment)], block_no: u64) -> bool {
    let mut heads = candidates.iter().filter_map(|(_, c)| c.entries.last());
    heads.all(|head| head.block_no <= block_no)
}

#[cfg(test)]
impl GenesisStateMachine {
    /// [`Self::evaluate_with`] by [`none_is_longer`].
    pub fn evaluate(
        &mut self,
        active_blp_count: usize,
        selection: impl Into<SelectionTip>,
        tip_age_secs: u64,
    ) -> Option<GenesisSyncState> {
        let selection = selection.into();
        let candidates = self.idle_candidates();
        let caught_up = candidates.is_some_and(|c| none_is_longer(&c, selection.block_no));
        self.evaluate_with(active_blp_count, selection, tip_age_secs, caught_up)
    }
}

/// See [`GenesisStateMachine::watched`].
#[derive(Debug, Clone, Copy)]
struct Watched {
    selection: SelectionTip,
    bonus_secs: u64,
}

/// Haskell `initializationGsmState` (`Node/GSM.hs` L181-207): the state the
/// node starts in. Removes the marker when it is stale.
///
/// | marker  | tip age                | initial state               |
/// |---------|------------------------|-----------------------------|
/// | absent  | any                    | PreSyncing                  |
/// | present | `None` (no age limit)  | CaughtUp                    |
/// | present | `< maxCaughtUpAge`     | CaughtUp                    |
/// | present | `>= maxCaughtUpAge`    | PreSyncing + marker removed |
///
/// The same in both consensus modes.
pub fn initialization_gsm_state(config: &GsmConfig, tip_age_secs: Option<u64>) -> GenesisSyncState {
    if !config.marker_path.exists() {
        return GenesisSyncState::PreSyncing;
    }
    match tip_age_secs {
        Some(age) if too_old(config, age) => {
            info!(
                age_secs = age,
                "GSM: caught_up marker is STALE (tip too old) — \
                 removing marker, starting in PreSyncing"
            );
            remove_marker(&config.marker_path);
            GenesisSyncState::PreSyncing
        }
        _ => {
            info!("GSM: caught_up marker found, starting in CaughtUp state");
            GenesisSyncState::CaughtUp
        }
    }
}

/// `if limit <= now then Already else After (limit - now)` (`Node/GSM.hs`
/// L499-502).
fn too_old(config: &GsmConfig, age_secs: u64) -> bool {
    age_secs >= config.max_caught_up_age_secs
}

/// Remove the caught_up marker file, if it is there.
fn remove_marker(path: &std::path::Path) {
    if path.exists() {
        if let Err(e) = std::fs::remove_file(path) {
            warn!(
                path = %path.display(),
                "Failed to remove caught_up marker: {e}"
            );
        }
    }
}

impl GenesisStateMachine {
    /// Create a new GSM. Outside Genesis mode it goes through the same states, without
    /// an LoE and a GDD.
    /// `initial_tip_age_secs`: see [`initialization_gsm_state`].
    pub fn new(
        config: GsmConfig,
        genesis_mode: bool,
        registry: std::sync::Arc<crate::genesis_peer_state::PeerStateRegistry>,
        initial_tip_age_secs: Option<u64>,
    ) -> Self {
        let initial_state = initialization_gsm_state(&config, initial_tip_age_secs);
        GenesisStateMachine {
            config,
            state: initial_state,
            genesis_mode,
            registry,
            min_stay_since: None,
            watched: None,
            #[cfg(test)]
            fixed_jitter: None,
            pending_objections: HashSet::new(),
            last_loe_tip_slot: 0,
        }
    }

    /// Current sync state.
    pub fn state(&self) -> GenesisSyncState {
        self.state
    }

    /// Whether the LoE and the GDD run (Haskell `LoEAndGDDEnabled`).
    pub fn loe_and_gdd_run(&self) -> bool {
        self.genesis_mode && self.config.loe_and_gdd_enabled
    }

    /// Record the LoE tip slot from the latest governor evaluation
    /// (metric for `GsmSnapshot.loe_slot`).
    pub fn set_loe_tip_slot(&mut self, slot: u64) {
        self.last_loe_tip_slot = slot;
    }

    // ── State transitions ────────────────────────────────────────────────────

    /// Evaluate state transitions based on current conditions.
    ///
    /// Returns `Some(new_state)` if a transition occurred, `None` if unchanged.
    ///
    /// # Arguments
    /// - `active_blp_count`: number of ACTIVE (hot) big ledger peers (HAA)
    /// - `selection`: the current selection tip
    /// - `tip_age_secs`: LIVE age of the selection tip in seconds
    /// - `caught_up`: whether `blockUntilCaughtUp` has what it waits for, that is
    ///   [`CandidateOverSelection::none_is_better`] of [`Self::idle_candidates`]
    pub fn evaluate_with(
        &mut self,
        active_blp_count: usize,
        selection: SelectionTip,
        tip_age_secs: u64,
        caught_up: bool,
    ) -> Option<GenesisSyncState> {
        let old_state = self.state;

        match self.state {
            GenesisSyncState::PreSyncing => {
                // Transition to Syncing when HAA (Honest Availability Assumption) is satisfied:
                // we have enough active big ledger peers.
                if active_blp_count >= self.config.min_active_blp {
                    self.state = GenesisSyncState::Syncing;
                    info!(
                        active_blp = active_blp_count,
                        min = self.config.min_active_blp,
                        "GSM: HAA satisfied, transitioning to Syncing"
                    );
                }
            }
            GenesisSyncState::Syncing => {
                // `(Nothing <$ blockWhileHonestAvailabilityAssumption)
                //   `orElse` (Just <$> blockUntilCaughtUp)` (GSM.hs L294-315):
                // losing the HAA comes first, and nothing else is asked.
                if active_blp_count < self.config.min_active_blp {
                    self.state = GenesisSyncState::PreSyncing;
                    warn!(
                        active_blp = active_blp_count,
                        min = self.config.min_active_blp,
                        "GSM: HAA lost, regressing to PreSyncing"
                    );
                } else if caught_up {
                    // Haskell `blockUntilCaughtUp`: at least one peer, every
                    // peer idling (MsgAwaitReply), and no candidate better
                    // than the selection. (Plus the dugite CSJ-diagnostics
                    // gate, folded into the predicate.) The selection's age is
                    // not asked.
                    self.state = GenesisSyncState::CaughtUp;
                    self.min_stay_since = Some(Instant::now());
                    self.watched = None;
                    self.write_marker();
                    info!(
                        selection_block_no = selection.block_no,
                        "GSM: all peers idle and no better candidate — CaughtUp"
                    );
                }
            }
            GenesisSyncState::CaughtUp => {
                // `threadDelay minCaughtUpDuration` (GSM.hs L310-313), only on
                // the way in from Syncing.
                if let Some(since) = self.min_stay_since {
                    if since.elapsed().as_secs() < self.config.min_caught_up_dwell_secs {
                        return None;
                    }
                    self.min_stay_since = None;
                }
                if self.selection_expired(selection, tip_age_secs) {
                    self.state = GenesisSyncState::PreSyncing;
                    self.watched = None;
                    remove_marker(&self.config.marker_path);
                    warn!(
                        tip_age_secs,
                        max_age_secs = self.config.max_caught_up_age_secs,
                        "GSM: tip stale, regressing to PreSyncing"
                    );
                }
            }
        }

        if self.state != old_state {
            Some(self.state)
        } else {
            None
        }
    }

    /// `blockWhileCaughtUp` (GSM.hs L317-375): whether `selection` ends this
    /// stay in CaughtUp. A selection first seen when it is already too old does
    /// so at once (`Just Already`, L355-357); one first seen young does once it
    /// is the bonus past the limit (`registerDelay (dur + bonus)`, L358-359).
    /// The bonus is drawn once per stay, at the first look.
    fn selection_expired(&mut self, selection: SelectionTip, tip_age_secs: u64) -> bool {
        let bonus_secs = match self.watched {
            Some(w) if w.selection == selection => {
                return tip_age_secs
                    >= self
                        .config
                        .max_caught_up_age_secs
                        .saturating_add(w.bonus_secs);
            }
            Some(w) => w.bonus_secs,
            None => self.draw_bonus_secs(),
        };
        self.watched = Some(Watched {
            selection,
            bonus_secs,
        });
        too_old(&self.config, tip_age_secs)
    }

    fn draw_bonus_secs(&self) -> u64 {
        #[cfg(test)]
        if let Some(fixed) = self.fixed_jitter {
            return fixed;
        }
        use rand::Rng;
        rand::rng().random_range(0..=self.config.anti_thundering_herd_max_secs)
    }

    /// The candidates that decide the `Syncing → CaughtUp` entry. `None` when it is
    /// out of the question: in another state, with no peer or with one that is not idle.
    ///
    /// Haskell `blockUntilCaughtUp` (GSM.hs), checked atomically:
    ///
    /// ```haskell
    /// check $ not (Map.null states) && all peerIsIdle states
    /// ...
    /// let ok candidate =
    ///       WhetherCandidateIsBetter False
    ///         == candidateOverSelection selection candidate
    /// check $ all ok candidates
    /// ```
    ///
    /// This is the first `check`; [`CandidateOverSelection`] answers the second.
    fn idle_candidates(&self) -> Option<Vec<(SocketAddr, CandidateFragment)>> {
        // The flags are read before the fragments, see `for_the_governor`.
        let peers = self.idle_peers()?;
        Some(
            peers
                .iter()
                .map(|(addr, st)| (*addr, st.fragment_snapshot()))
                .collect(),
        )
    }

    /// All peers, if every one of them is idle and the node may be `CaughtUp`.
    fn idle_peers(&self) -> Option<Vec<(SocketAddr, std::sync::Arc<PeerChainState>)>> {
        if self.state != GenesisSyncState::Syncing || !self.csj_gate_satisfied() {
            return None;
        }
        let peers = self.registry.all();
        if peers.is_empty() {
            // Haskell: `not (Map.null states)` — a node with no peers can
            // NEVER declare itself caught up.
            return None;
        }
        peers.iter().all(|(_, st)| st.is_idling()).then_some(peers)
    }

    // ── CSJ objection tracking (diagnostics gate) ───────────────────────────

    /// Record that a peer has raised a CSJ objection.
    ///
    /// An objection means the jumper could not find the jump point on its own
    /// chain and has entered bisection mode.  The GSM blocks the
    /// `Syncing → CaughtUp` transition until the objection is resolved.
    pub fn raise_objection(&mut self, peer: SocketAddr) {
        let inserted = self.pending_objections.insert(peer);
        if inserted {
            debug!(
                %peer,
                pending = self.pending_objections.len(),
                "CSJ: objection raised — CaughtUp blocked"
            );
        }
    }

    /// Resolve a previously raised CSJ objection.
    ///
    /// Once resolved (via GDD density comparison), the peer is removed from
    /// `pending_objections`.  When the set becomes empty the gate lifts.
    pub fn resolve_objection(&mut self, peer: &SocketAddr, outcome: CsjObjectionOutcome) {
        let removed = self.pending_objections.remove(peer);
        if removed {
            debug!(
                %peer,
                ?outcome,
                pending = self.pending_objections.len(),
                "CSJ: objection resolved"
            );
            if self.pending_objections.is_empty() {
                debug!("CSJ: all objections resolved — CaughtUp gate lifted");
            }
        }
    }

    /// Returns `true` when no CSJ objections are pending.
    ///
    /// NOTE: this is a dugite-specific CSJ diagnostics gate, NOT Haskell's
    /// Limit on Patience (the LoP is the per-peer leaky bucket in the
    /// ChainSync client). Haskell's GSM has no objection gate — the
    /// equivalent effect arises because CSJ objectors are not idling and so
    /// fail the all-idle check.
    pub fn csj_gate_satisfied(&self) -> bool {
        self.pending_objections.is_empty()
    }

    /// Read-only view of the pending objection set (for diagnostics / tests).
    #[allow(dead_code)] // public API for diagnostics and tests
    pub fn pending_objections(&self) -> &HashSet<SocketAddr> {
        &self.pending_objections
    }

    // ── LoE (metric view) ───────────────────────────────────────────────────

    /// LoE tip slot for the `GsmSnapshot` metric.
    ///
    /// The REAL LoE (an anchored fragment) is published by the actor to
    /// chain selection via `arc_swap` — see `run_gsm_actor`. This scalar is
    /// the fragment's tip slot, for observability only:
    /// - **PreSyncing**: `Some(0)` — selection held within k of the immutable tip.
    /// - **Syncing**: tip slot of the last computed shared candidate prefix.
    /// - **CaughtUp**: `None` — unconstrained, as in every state without the LoE.
    pub fn compute_loe_slot(&self) -> Option<u64> {
        if !self.loe_and_gdd_run() {
            return None;
        }
        match self.state {
            GenesisSyncState::PreSyncing => Some(0),
            GenesisSyncState::Syncing => Some(self.last_loe_tip_slot),
            GenesisSyncState::CaughtUp => None,
        }
    }

    // ── Marker file helpers ──────────────────────────────────────────────────

    /// Write the caught_up marker file.
    fn write_marker(&self) {
        if let Err(e) = std::fs::write(&self.config.marker_path, "caught_up") {
            warn!(
                path = %self.config.marker_path.display(),
                "Failed to write caught_up marker: {e}"
            );
        }
    }

    /// Override the jitter value (for deterministic testing).
    #[cfg(test)]
    fn set_jitter(&mut self, jitter: u64) {
        self.fixed_jitter = Some(jitter);
    }
}

// ── Chain-selection re-trigger ──────────────────────────────────────────────

/// A request to run chain selection again over the stored blocks, Haskell's
/// `ChainDB.triggerChainSelectionAsync` (which queues
/// `ChainSelReprocessLoEBlocks`). Requests made before one is served are
/// served together: each pass looks at every stored block.
#[derive(Debug, Default)]
pub struct ReselectSignal {
    pending: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
}

impl ReselectSignal {
    /// Ask for a pass. What the pass reads (the LoE above all) must be
    /// published before this.
    pub fn request(&self) {
        self.pending
            .store(true, std::sync::atomic::Ordering::Release);
        self.notify.notify_one();
    }

    /// Take the pending request, if there is one.
    pub fn take(&self) -> bool {
        self.pending
            .swap(false, std::sync::atomic::Ordering::AcqRel)
    }

    /// Whether a request is waiting to be taken.
    pub fn is_pending(&self) -> bool {
        self.pending.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Wait for a request and take it. Cancel-safe.
    pub async fn requested(&self) {
        while !self.take() {
            self.notify.notified().await;
        }
    }
}

// ── GSM Actor ───────────────────────────────────────────────────────────────

/// The LoE the GSM actor publishes in a state whose LoE reads no peer data
/// (Haskell `setGetLoEFragment`): CaughtUp → disabled; PreSyncing → an empty
/// fragment anchored at the immutable tip `imm_tip` (`None` = Origin), so
/// selection may extend at most `k` past it (NOT a total freeze). `None` for
/// Syncing, whose LoE is the peers' shared candidate prefix.
pub(crate) fn loe_without_peers(
    state: GenesisSyncState,
    imm_tip: Option<(u64, [u8; 32])>,
    k: u64,
) -> Option<dugite_consensus::loe::LoeState> {
    use dugite_consensus::loe::{LoePoint, LoeState};
    match state {
        GenesisSyncState::CaughtUp => Some(LoeState::Disabled),
        GenesisSyncState::PreSyncing => Some(LoeState::Fragment {
            anchor: imm_tip.map(|(s, h)| LoePoint { slot: s, hash: h }),
            entries: Vec::new(),
            k,
        }),
        GenesisSyncState::Syncing => None,
    }
}

/// What the governor (Haskell `gddWatcher`) reads and writes, and the head of
/// the last LoE fragment it computed.
struct Governor {
    k: u64,
    registry: std::sync::Arc<crate::genesis_peer_state::PeerStateRegistry>,
    chain_db: std::sync::Arc<dugite_storage::SharedChainDb>,
    era_history: std::sync::Arc<tokio::sync::RwLock<dugite_consensus::EraHistory>>,
    loe_out: std::sync::Arc<arc_swap::ArcSwap<dugite_consensus::loe::LoeState>>,
    reselect: std::sync::Arc<ReselectSignal>,
    action_tx: mpsc::Sender<GddAction>,
    /// `AF.headHash` of `varLoEFrag`, `None` = genesis, which is where
    /// `NodeKernel.hs` L350 starts it. Only Syncing writes it, so it outlives a
    /// stay in another state.
    last_loe_head: Option<[u8; 32]>,
}

/// The action channel closed: the node is going down.
struct ActionsClosed;

impl Governor {
    /// One run of `gddWatcher`'s `wNotify` (`Genesis/Governor.hs` L167-188) for
    /// the GSM's state, with the LoE published for chain selection first.
    /// `true` when a peer was disconnected, which calls for another run.
    async fn run(&mut self, gsm: &mut GenesisStateMachine) -> Result<bool, ActionsClosed> {
        if !gsm.loe_and_gdd_run() {
            return Ok(false);
        }
        // Held until the candidates are read, as Haskell reads them and the current
        // chain in one transaction (`getGDDStateView`, `Genesis/Governor.hs` L136-148). A flush in between
        // would take blocks after this immutable tip out of our selection, from which
        // `candidate_from_immutable_tip` completes the candidates: an honest peer's
        // would lack them, and it could lose the density comparison.
        let chain_db = self.chain_db.clone();
        let db = chain_db.read().await;
        let imm_tip: Option<(u64, [u8; 32])> = match db.get_immutable_tip_point() {
            None | Some(dugite_primitives::block::Point::Origin) => None,
            Some(dugite_primitives::block::Point::Specific(slot, hash)) => {
                Some((slot.0, *hash.as_bytes()))
            }
        };
        match loe_without_peers(gsm.state(), imm_tip, self.k) {
            Some(loe) => {
                self.loe_out.store(std::sync::Arc::new(loe));
                Ok(false)
            }
            None => self.evaluate_gdd(gsm, imm_tip, db).await,
        }
    }

    /// `evaluateGDD` and what `wNotify` does with its fragment
    /// (`Genesis/Governor.hs` L176-188, L215-288).
    ///
    /// The LoE is Haskell's `sharedCandidatePrefix curChain candidates`
    /// (L294-311): anchored at the immutable tip, the common prefix of the
    /// PEERS' candidates; with no peer, the empty fragment there. Our selection
    /// is not a candidate; it reaches the LoE only as far as the peers' chains
    /// share it, so a block of ours past the point where a peer's chain leaves
    /// ours is trimmed (`trimToLoE`'s `candPrefix`), own forged blocks included.
    async fn evaluate_gdd(
        &mut self,
        gsm: &mut GenesisStateMachine,
        imm_tip: Option<(u64, [u8; 32])>,
        db: tokio::sync::RwLockReadGuard<'_, dugite_storage::ChainDB>,
    ) -> Result<bool, ActionsClosed> {
        use crate::genesis_peer_state::{CandidateFragment, FragEntry, WithOrigin};
        use dugite_consensus::loe::{LoePoint, LoeState};
        use dugite_primitives::hash::Hash32;

        // Keep each peer's fragment from the immutable tip on (Haskell trims a
        // candidate to its part after the immutable tip,
        // `splitAfterImmutableTip`).
        let peers = self.registry.all();
        if let Some((s, h)) = imm_tip {
            for (_, st) in &peers {
                let _ = st.reanchor_to_immutable_tip(s, &h);
            }
        }
        // Read with the fragment. Read further down, after an await, they could tell of
        // headers that the fragment here does not have.
        let mut seen: std::collections::HashMap<SocketAddr, (bool, Option<WithOrigin>)> =
            std::collections::HashMap::new();
        let frags: Vec<(SocketAddr, CandidateFragment)> = {
            let selection: Vec<FragEntry> = db
                .visible_volatile_points()
                .into_iter()
                .filter_map(|(slot, hash)| {
                    db.get_volatile_block_meta(&Hash32::from_bytes(hash))
                        .map(|(_, bn)| FragEntry {
                            slot,
                            hash,
                            block_no: bn.0,
                        })
                })
                .collect();
            let stored_parent = |hash: &[u8; 32]| {
                db.get_volatile_block_link(&Hash32::from_bytes(*hash))
                    .map(|(slot, bn, prev)| {
                        (
                            FragEntry {
                                slot: slot.0,
                                hash: *hash,
                                block_no: bn.0,
                            },
                            *prev.as_bytes(),
                        )
                    })
            };
            peers
                .iter()
                .map(|(a, st)| {
                    let (frag, idling, latest_slot) = st.for_the_governor();
                    seen.insert(*a, (idling, latest_slot));
                    (
                        *a,
                        crate::genesis_governor::candidate_from_immutable_tip(
                            imm_tip,
                            &selection,
                            stored_parent,
                            &frag,
                        ),
                    )
                })
                .collect()
        };
        drop(db);

        let sp = crate::genesis_governor::shared_candidate_prefix(imm_tip, &frags);
        let new_loe = LoeState::Fragment {
            anchor: imm_tip.map(|(s, h)| LoePoint { slot: s, hash: h }),
            entries: sp.prefix.clone(),
            k: self.k,
        };
        let new_head = new_loe.fragment_tip();
        let loe_tip = match new_head {
            Some(p) => WithOrigin::At(p.slot),
            None => WithOrigin::Origin,
        };
        self.loe_out.store(std::sync::Arc::new(new_loe));
        gsm.set_loe_tip_slot(new_head.map_or(0, |p| p.slot));
        // `when (AF.headHash oldLoEFrag /= AF.headHash loeFrag)` (L180-184).
        // The hash, not the slot: two peers' blocks can share a slot.
        let new_head = new_head.map(|p| p.hash);
        if self.last_loe_head != new_head {
            self.last_loe_head = new_head;
            self.reselect.request();
        }

        // ── GDD (densityDisconnect) ──────────────────────────────────────
        // The genesis window of the slot after the LoE tip. Past the horizon
        // there is none (`msgen = Nothing`, L238-259): no density comparison
        // this time. The fragment above stands all the same.
        let next_slot = match loe_tip {
            WithOrigin::Origin => 0,
            WithOrigin::At(s) => s.saturating_add(1),
        };
        let sgen = self
            .era_history
            .read()
            .await
            .genesis_window_for_slot(dugite_primitives::time::SlotNo(next_slot));
        let Ok(sgen) = sgen else {
            debug!(
                next_slot,
                "GDD: genesis window past horizon — no density comparison"
            );
            return Ok(false);
        };
        let gdd_peers: Vec<crate::genesis_governor::GddPeer> = sp
            .suffixes
            .iter()
            .map(|(addr, suffix)| {
                let (idling, latest_slot) = seen.get(addr).copied().unwrap_or((false, None));
                crate::genesis_governor::GddPeer {
                    addr: *addr,
                    suffix: suffix.clone(),
                    idling,
                    latest_slot,
                }
            })
            .collect();
        let bounds = crate::genesis_governor::density_bounds(loe_tip, sgen, self.k, &gdd_peers);
        let losers = crate::genesis_governor::losing_peers(&bounds);
        if losers.is_empty() {
            return Ok(false);
        }
        info!(
            disconnecting = losers.len(),
            total_peers = gdd_peers.len(),
            "GDD: disconnecting peers with insufficient chain density"
        );
        for addr in losers {
            // The state that was judged, not one that the peer has by now.
            let Some((_, judged)) = peers.iter().find(|(a, _)| *a == addr) else {
                continue;
            };
            if self
                .action_tx
                .send(GddAction::DisconnectPeer(addr, judged.connection()))
                .await
                .is_err()
            {
                warn!("GSM actor: action channel closed, stopping GDD");
                return Err(ActionsClosed);
            }
            self.registry.deregister_state(&addr, judged);
        }
        Ok(true)
    }
}

/// When the governor runs next. Haskell's watcher waits for a change of a peer's
/// state, runs at once, and then waits out the rate limit, counted from the start of
/// the run (`runWatcher`, `Util/STM.hs` L132-152; `Genesis/Governor.hs` L175-188).
/// So the first change after a quiet time is served at once, and those that come
/// within the limit are served together at its end.
///
/// `SyncStatus` asks for a run as well, about once a second, which Haskell has not:
/// it moves the published fragment on with the immutable tip, and it finds what a
/// dropped event did not tell. Such a run does not hold up the next change, or
/// a peer that connects for less than a second would always come too early.
struct Schedule {
    limit: Duration,
    /// The start of the last run, and of the last one that served a change.
    last: tokio::time::Instant,
    last_for_change: tokio::time::Instant,
    /// A peer's state has changed since the last run.
    changed: bool,
    /// A `SyncStatus` or an objection has come since the last run.
    refresh: bool,
}

impl Schedule {
    /// `None`: nothing has come since the last run.
    fn due(&self) -> Option<tokio::time::Instant> {
        if self.changed {
            Some(self.last_for_change + self.limit)
        } else if self.refresh {
            Some(self.last + self.limit)
        } else {
            None
        }
    }

    /// A run that began at `started` is done. `again`: it disconnected a peer.
    fn ran(&mut self, started: tokio::time::Instant, for_change: bool, again: bool) {
        self.last = started;
        // The disconnected peer is a change, and the run for it waits out the limit too.
        if for_change || again {
            self.last_for_change = started;
        }
        self.changed = again;
        self.refresh = false;
    }
}

/// Run the GSM actor as a background task.
///
/// Owns the `GenesisStateMachine` and processes events from the sync
/// pipeline. When a peer's state changes, at most once per rate limit (Haskell
/// `defaultGDDRateLimit` 1 s; the timing is in `Schedule`),
/// and at every change of state it recomputes the LoE fragment
/// (`sharedCandidatePrefix`) and the GDD verdicts (`densityDisconnect`),
/// publishes the LoE to chain selection via `loe_out`, and emits
/// `GddAction::DisconnectPeer` for density losers.
///
/// State → LoE mapping (Haskell `setGetLoEFragment`):
/// - not run (Praos mode, or `EnableLoEAndGDD` false) → the LoE is left alone, and
///   there is no GDD and no `reselect`; the states are gone through all the same
/// - PreSyncing → empty fragment anchored at the immutable tip
/// - Syncing → live shared candidate prefix from the immutable tip
/// - CaughtUp → `LoeState::Disabled`
///
/// Haskell reads the GSM state each time it reads the LoE, so the two never
/// disagree. Here they are two values, so a new state's LoE is published
/// before the state is and before `reselect` is asked for: whoever acts on either
/// finds the new LoE.
///
/// `reselect` is requested where `gddWatcher` calls
/// `triggerChainSelectionAsync` (`Genesis/Governor.hs` L167-188): on CaughtUp,
/// at startup or on entry (`wInitial = Nothing`, L123), and in Syncing when the
/// LoE fragment's head hash changes. Never in PreSyncing.
#[allow(clippy::too_many_arguments)]
pub async fn run_gsm_actor<S: CandidateOverSelection>(
    config: GsmConfig,
    genesis_mode: bool,
    registry: std::sync::Arc<crate::genesis_peer_state::PeerStateRegistry>,
    chain_db: std::sync::Arc<dugite_storage::SharedChainDb>,
    over_selection: S,
    era_history: std::sync::Arc<tokio::sync::RwLock<dugite_consensus::EraHistory>>,
    loe_out: std::sync::Arc<arc_swap::ArcSwap<dugite_consensus::loe::LoeState>>,
    reselect: std::sync::Arc<ReselectSignal>,
    initial_tip_age_secs: Option<u64>,
    mut event_rx: mpsc::Receiver<GsmEvent>,
    snapshot_tx: watch::Sender<GsmSnapshot>,
    action_tx: mpsc::Sender<GddAction>,
) {
    let limit = Duration::from_millis(config.gdd_rate_limit_ms);
    let mut governor = Governor {
        k: config.security_param_k,
        registry: registry.clone(),
        chain_db,
        era_history,
        loe_out,
        reselect: reselect.clone(),
        action_tx,
        last_loe_head: None,
    };
    let mut gsm = GenesisStateMachine::new(config, genesis_mode, registry, initial_tip_age_secs);
    let triggers = gsm.loe_and_gdd_run();

    let publish = |gsm: &GenesisStateMachine| {
        let snapshot = GsmSnapshot {
            state: gsm.state(),
            loe_slot: gsm.compute_loe_slot(),
            genesis_mode,
        };
        snapshot_tx.send_if_modified(|s| {
            let changed = *s != snapshot;
            *s = snapshot;
            changed
        });
    };

    // The initial state's LoE, then the state, then the re-trigger.
    let started = tokio::time::Instant::now();
    let Ok(again) = governor.run(&mut gsm).await else {
        return;
    };
    publish(&gsm);
    if triggers && gsm.state() == GenesisSyncState::CaughtUp {
        reselect.request();
    }

    let mut schedule = Schedule {
        limit,
        last: started,
        last_for_change: started,
        changed: again,
        refresh: false,
    };

    loop {
        let due = schedule.due();
        tokio::select! {
            event = event_rx.recv() => {
                let Some(event) = event else {
                    // Channel closed — all producers dropped. Shut down.
                    info!("GSM actor: event channel closed, shutting down");
                    break;
                };

                match event {
                    GsmEvent::PeerRegistered { .. }
                    | GsmEvent::PeerDisconnected { .. }
                    | GsmEvent::BlockReceived { .. }
                    | GsmEvent::PeerTipUpdated { .. }
                    | GsmEvent::PeerIdling { .. }
                    | GsmEvent::PeerActive { .. } => {
                        // Pure wakeup hints — the lossless truth lives in the
                        // per-peer registry written synchronously by the
                        // ChainSync tasks.
                        schedule.changed = true;
                    }
                    GsmEvent::SyncStatus {
                        active_blp_count,
                        selection_block_no,
                        selection_hash,
                        tip_age_secs,
                    } => {
                        schedule.refresh = true;
                        let selection = SelectionTip {
                            block_no: selection_block_no,
                            hash: selection_hash,
                        };
                        // Asked first without the locks that the candidates take: during
                        // a bulk sync a peer is always busy.
                        let caught_up = gsm.idle_peers().is_some()
                            && over_selection
                                .none_is_better(|| gsm.idle_candidates())
                                .await;
                        if let Some(state) = gsm.evaluate_with(
                            active_blp_count,
                            selection,
                            tip_age_secs,
                            caught_up,
                        ) {
                            let started = tokio::time::Instant::now();
                            let Ok(again) = governor.run(&mut gsm).await else {
                                return;
                            };
                            schedule.ran(started, true, again);
                            publish(&gsm);
                            if triggers && state == GenesisSyncState::CaughtUp {
                                reselect.request();
                            }
                        }
                    }

                    // ── CSJ events ────────────────────────────────────────

                    GsmEvent::JumpAgreed { peer, point } => {
                        // Informational — the peer found the jump point on
                        // its own chain.  No state change required; logged
                        // for diagnostics.
                        debug!(%peer, ?point, "GSM: jump agreed by peer");
                    }

                    GsmEvent::ObjectionRaised { peer, lo, hi } => {
                        debug!(%peer, ?lo, ?hi, "GSM: CSJ objection raised");
                        schedule.refresh = true;
                        gsm.raise_objection(peer);
                    }

                    GsmEvent::ObjectionResolved { peer, outcome } => {
                        debug!(%peer, ?outcome, "GSM: CSJ objection resolved");
                        schedule.refresh = true;
                        gsm.resolve_objection(&peer, outcome);
                    }
                }
            }

            _ = tokio::time::sleep_until(due.unwrap_or(schedule.last)), if due.is_some() => {
                let for_change = schedule.changed;
                let started = tokio::time::Instant::now();
                let Ok(again) = governor.run(&mut gsm).await else {
                    return;
                };
                schedule.ran(started, for_change, again);
                publish(&gsm);
            }
        }
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::genesis_peer_state::{FragAnchor, FragEntry, PeerStateRegistry};
    use std::sync::Arc;

    fn h(b: u8) -> [u8; 32] {
        [b; 32]
    }

    fn taddr(n: u8) -> SocketAddr {
        format!("10.1.0.{n}:3001").parse().unwrap()
    }

    /// Helper: create a GSM with test-friendly defaults and a fresh registry.
    fn make_gsm(
        genesis_mode: bool,
        marker_path: &std::path::Path,
    ) -> (GenesisStateMachine, Arc<PeerStateRegistry>) {
        let config = GsmConfig {
            min_active_blp: 3,
            max_caught_up_age_secs: 600,
            min_caught_up_dwell_secs: 0, // no dwell for most tests
            anti_thundering_herd_max_secs: 0,
            gdd_rate_limit_ms: 100,
            security_param_k: 2160,
            marker_path: marker_path.to_path_buf(),
            ..Default::default()
        };
        let registry = PeerStateRegistry::new();
        let mut gsm = GenesisStateMachine::new(config, genesis_mode, registry.clone(), None);
        gsm.set_jitter(0); // deterministic
        (gsm, registry)
    }

    /// Register an idling peer whose fragment head is at `block_no` —
    /// the minimum CaughtUp-eligible peer (Haskell: nonempty handle map,
    /// all idling, candidate not better than selection).
    fn add_idling_peer(reg: &Arc<PeerStateRegistry>, n: u8, block_no: u64) {
        let st = reg.register(taddr(n), FragAnchor::Origin);
        st.on_roll_forward(FragEntry {
            slot: block_no * 10,
            hash: h(n),
            block_no,
        });
        st.on_await_reply();
    }

    // ── State transitions ────────────────────────────────────────────────

    #[test]
    fn test_state_presyncing_to_syncing() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        let (mut gsm, _reg) = make_gsm(true, &marker);
        assert_eq!(gsm.state(), GenesisSyncState::PreSyncing);
        // Below HAA: stays.
        assert!(gsm.evaluate(2, 0, 9_999).is_none());
        assert_eq!(gsm.state(), GenesisSyncState::PreSyncing);
        // HAA satisfied: Syncing.
        assert_eq!(gsm.evaluate(3, 0, 9_999), Some(GenesisSyncState::Syncing));
    }

    #[test]
    fn test_state_haa_loss_regresses_to_presyncing() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        let (mut gsm, _reg) = make_gsm(true, &marker);
        gsm.evaluate(5, 0, 200_000);
        assert_eq!(gsm.state(), GenesisSyncState::Syncing);
        assert_eq!(
            gsm.evaluate(1, 0, 200_000),
            Some(GenesisSyncState::PreSyncing)
        );
    }

    #[test]
    fn test_state_syncing_to_caught_up() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        let (mut gsm, reg) = make_gsm(true, &marker);
        gsm.evaluate(5, 0, 9_999);
        // ZERO peers → never CaughtUp (Haskell `not (Map.null states)`).
        assert!(gsm.evaluate(5, 100, 10).is_none());
        // One idling peer whose candidate (bn 90) is not better than the
        // selection (bn 100) → CaughtUp.
        add_idling_peer(&reg, 1, 90);
        assert_eq!(gsm.evaluate(5, 100, 10), Some(GenesisSyncState::CaughtUp));
        // Marker written.
        assert!(marker.exists());
    }

    #[test]
    fn test_better_candidate_blocks_caught_up() {
        // Haskell stage 2: a candidate fragment head with a HIGHER block
        // number than the selection blocks CaughtUp.
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        let (mut gsm, reg) = make_gsm(true, &marker);
        gsm.evaluate(5, 0, 9_999);
        add_idling_peer(&reg, 1, 150); // candidate bn 150 > selection bn 100
        assert!(
            gsm.evaluate(5, 100, 10).is_none(),
            "better candidate blocks"
        );
        // Selection catches up to bn 150 → no candidate better → CaughtUp.
        assert_eq!(gsm.evaluate(5, 150, 10), Some(GenesisSyncState::CaughtUp));
    }

    #[test]
    fn test_non_idling_peer_blocks_caught_up() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        let (mut gsm, reg) = make_gsm(true, &marker);
        gsm.evaluate(5, 0, 9_999);
        // One peer, NOT idling → blocks CaughtUp.
        let st = reg.register(taddr(1), FragAnchor::Origin);
        assert!(gsm.evaluate(5, 100, 10).is_none());
        // Peer goes idle (candidate empty → not better) → CaughtUp.
        st.on_await_reply();
        assert_eq!(gsm.evaluate(5, 100, 10), Some(GenesisSyncState::CaughtUp));
    }

    #[test]
    fn test_startup_marker_staleness() {
        // Haskell initializationGsmState: marker + too-old tip → marker
        // deleted, PreSyncing; marker + fresh tip → CaughtUp; marker +
        // unknown age → CaughtUp.
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        let marker = marker.as_path();
        std::fs::write(marker, "caught_up").unwrap();
        let config = GsmConfig {
            max_caught_up_age_secs: 600,
            marker_path: marker.to_path_buf(),
            ..Default::default()
        };
        // Stale tip (age 601 > 600): PreSyncing + marker removed.
        let gsm =
            GenesisStateMachine::new(config.clone(), true, PeerStateRegistry::new(), Some(601));
        assert_eq!(gsm.state(), GenesisSyncState::PreSyncing);
        assert!(!marker.exists(), "stale marker deleted");

        // Fresh tip: CaughtUp.
        std::fs::write(marker, "caught_up").unwrap();
        let gsm =
            GenesisStateMachine::new(config.clone(), true, PeerStateRegistry::new(), Some(10));
        assert_eq!(gsm.state(), GenesisSyncState::CaughtUp);

        // Unknown age: trust the marker.
        let gsm = GenesisStateMachine::new(config, true, PeerStateRegistry::new(), None);
        assert_eq!(gsm.state(), GenesisSyncState::CaughtUp);
    }

    #[test]
    fn test_caught_up_dwell_blocks_regression() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        let marker = marker.as_path();
        let config = GsmConfig {
            min_active_blp: 1,
            max_caught_up_age_secs: 600,
            min_caught_up_dwell_secs: 10_000, // long dwell
            anti_thundering_herd_max_secs: 0,
            gdd_rate_limit_ms: 100,
            security_param_k: 2160,
            marker_path: marker.to_path_buf(),
            ..Default::default()
        };
        let registry = PeerStateRegistry::new();
        add_idling_peer(&registry, 1, 50);
        let mut gsm = GenesisStateMachine::new(config, true, registry, None);
        gsm.set_jitter(0);
        gsm.evaluate(5, 100, 9_999);
        gsm.evaluate(5, 100, 10);
        assert_eq!(gsm.state(), GenesisSyncState::CaughtUp);
        // Stale tip but dwell not elapsed → stays CaughtUp.
        assert!(gsm.evaluate(5, 100, 99_999).is_none());
        assert_eq!(gsm.state(), GenesisSyncState::CaughtUp);
    }

    #[test]
    fn test_caught_up_stale_tip_regresses_and_removes_marker() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        let marker = marker.as_path();
        let (mut gsm, reg) = make_gsm(true, marker);
        add_idling_peer(&reg, 1, 50);
        gsm.evaluate(5, 100, 9_999);
        gsm.evaluate(5, 100, 10);
        assert_eq!(gsm.state(), GenesisSyncState::CaughtUp);
        assert!(marker.exists());
        assert_eq!(
            gsm.evaluate(5, 100, 601),
            Some(GenesisSyncState::PreSyncing)
        );
        assert!(!marker.exists(), "marker removed on regress");
    }

    #[test]
    fn test_marker_fast_restart() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        let marker = marker.as_path();
        std::fs::write(marker, "caught_up").unwrap();
        let config = GsmConfig {
            marker_path: marker.to_path_buf(),
            ..Default::default()
        };
        let gsm = GenesisStateMachine::new(config, true, PeerStateRegistry::new(), None);
        assert_eq!(gsm.state(), GenesisSyncState::CaughtUp);
    }

    // ── `initializationGsmState` (GSM.hs L181-207) ───────────────────────

    fn config_at(marker: &std::path::Path) -> GsmConfig {
        GsmConfig {
            min_active_blp: 5,
            max_caught_up_age_secs: 600,
            min_caught_up_dwell_secs: 0,
            anti_thundering_herd_max_secs: 0,
            gdd_rate_limit_ms: 100,
            security_param_k: 2160,
            marker_path: marker.to_path_buf(),
            ..Default::default()
        }
    }

    /// `if not wasCaughtUp then pure PreSyncing` (GSM.hs L195-197): without
    /// the marker the tip's age is not looked at.
    ///
    /// Before: a tip younger than 36 h started in Syncing.
    #[test]
    fn without_the_marker_the_gsm_starts_in_presyncing_whatever_the_tip_age() {
        let dir = tempfile::tempdir().unwrap();
        for age in [Some(0), Some(100), Some(7_200), Some(200_000), None] {
            let gsm = GenesisStateMachine::new(
                config_at(&dir.path().join("m")),
                true,
                PeerStateRegistry::new(),
                age,
            );
            assert_eq!(gsm.state(), GenesisSyncState::PreSyncing, "tip age {age:?}");
        }
    }

    /// `if limit <= now then Already` (GSM.hs L499-502): a tip exactly
    /// `maxCaughtUpAge` old is too old, and the marker is removed (L205-207).
    ///
    /// Before: the marker was trusted at exactly the limit.
    #[test]
    fn a_marker_with_a_tip_exactly_at_the_age_limit_is_too_old() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        for (age, want) in [
            (599, GenesisSyncState::CaughtUp),
            (600, GenesisSyncState::PreSyncing),
            (601, GenesisSyncState::PreSyncing),
        ] {
            std::fs::write(&marker, "").unwrap();
            let gsm = GenesisStateMachine::new(
                config_at(&marker),
                true,
                PeerStateRegistry::new(),
                Some(age),
            );
            assert_eq!(gsm.state(), want, "tip age {age}");
            assert_eq!(marker.exists(), want == GenesisSyncState::CaughtUp);
        }
    }

    // ── Syncing (`enterSyncing'`, GSM.hs L290-315) ───────────────────────

    /// `(Nothing <$ blockWhileHonestAvailabilityAssumption) `orElse` ...`
    /// (GSM.hs L294-304): losing the HAA takes Syncing to PreSyncing at once,
    /// however recent the tip.
    ///
    /// Before: the GSM stayed in Syncing while the tip was under 36 h old.
    #[test]
    fn haa_loss_in_syncing_goes_to_presyncing_whatever_the_tip_age() {
        let dir = tempfile::tempdir().unwrap();
        for age in [0, 100, 7_300, 129_599, 200_000] {
            let mut gsm = GenesisStateMachine::new(
                config_at(&dir.path().join("m")),
                true,
                PeerStateRegistry::new(),
                None,
            );
            assert_eq!(gsm.evaluate(5, 100, age), Some(GenesisSyncState::Syncing));
            assert_eq!(
                gsm.evaluate(4, 100, age),
                Some(GenesisSyncState::PreSyncing),
                "tip age {age}"
            );
        }
    }

    /// The same `orElse`: when the HAA is lost and the node is caught up in
    /// the same step, the HAA loss is the one taken.
    #[test]
    fn haa_loss_wins_over_caught_up() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        let registry = PeerStateRegistry::new();
        let mut gsm = GenesisStateMachine::new(config_at(&marker), true, registry.clone(), None);
        gsm.evaluate(5, 100, 10);
        add_idling_peer(&registry, 1, 90);
        assert_eq!(gsm.evaluate(4, 100, 10), Some(GenesisSyncState::PreSyncing));
        assert!(!marker.exists());
    }

    // ── CaughtUp (`enterCaughtUp'`, `blockWhileCaughtUp`, L271-279, L317-375) ─

    /// A GSM that starts in CaughtUp enters `enterCaughtUp'` directly (L261-264);
    /// `threadDelay minCaughtUpDuration` is only on the way in from Syncing
    /// (L305-315). So it leaves as soon as its tip is too old.
    ///
    /// Before: it stayed for the minimum duration, on a stale tip.
    #[test]
    fn started_in_caught_up_there_is_no_minimum_stay() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        std::fs::write(&marker, "").unwrap();
        let config = GsmConfig {
            min_caught_up_dwell_secs: 10_000,
            ..config_at(&marker)
        };
        let mut gsm = GenesisStateMachine::new(config, true, PeerStateRegistry::new(), Some(590));
        gsm.set_jitter(0);
        assert_eq!(gsm.state(), GenesisSyncState::CaughtUp);
        assert!(gsm.evaluate(5, 100, 599).is_none());
        assert_eq!(
            gsm.evaluate(5, 100, 601),
            Some(GenesisSyncState::PreSyncing)
        );
        assert!(!marker.exists(), "setCaughtUpPersistentMark False (L275)");
    }

    /// `registerDelay (dur + bonus)` (L358-359): the selection seen young is
    /// left once it is `maxCaughtUpAge + bonus` old, and the limit itself is
    /// already too old.
    ///
    /// Before: one second later.
    #[test]
    fn a_selection_seen_young_is_left_at_the_limit_plus_the_bonus() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        std::fs::write(&marker, "").unwrap();
        let mut gsm =
            GenesisStateMachine::new(config_at(&marker), true, PeerStateRegistry::new(), Some(10));
        gsm.set_jitter(50);
        assert!(gsm.evaluate(5, 100, 10).is_none());
        assert!(gsm.evaluate(5, 100, 600).is_none(), "inside the bonus");
        assert!(gsm.evaluate(5, 100, 649).is_none(), "inside the bonus");
        assert_eq!(
            gsm.evaluate(5, 100, 650),
            Some(GenesisSyncState::PreSyncing)
        );
    }

    /// `Just Already -> pure $ GsmEventLeaveCaughtUp` (L355-357): a selection
    /// that is too old when it is first looked at is left at once, without the
    /// bonus. Entering CaughtUp does not look at the age (L377-407), so a node
    /// whose peers are all idle on an old chain enters and leaves.
    ///
    /// Before: the bonus was added there too.
    #[test]
    fn a_selection_already_too_old_when_first_seen_is_left_without_the_bonus() {
        let dir = tempfile::tempdir().unwrap();
        let registry = PeerStateRegistry::new();
        add_idling_peer(&registry, 1, 90);
        let mut gsm =
            GenesisStateMachine::new(config_at(&dir.path().join("m")), true, registry, None);
        gsm.set_jitter(300);
        gsm.evaluate(5, 100, 700);
        assert_eq!(gsm.evaluate(5, 100, 700), Some(GenesisSyncState::CaughtUp));
        assert_eq!(
            gsm.evaluate(5, 100, 700),
            Some(GenesisSyncState::PreSyncing)
        );
    }

    /// `blockWhileCaughtUpHelper bonus selection'` (L375): a new selection seen
    /// young starts a new wait for its own age, with the bonus this stay drew.
    #[test]
    fn a_new_selection_in_caught_up_restarts_the_limit_with_the_same_bonus() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        std::fs::write(&marker, "").unwrap();
        let mut gsm =
            GenesisStateMachine::new(config_at(&marker), true, PeerStateRegistry::new(), Some(10));
        gsm.set_jitter(50);
        assert!(gsm.evaluate(5, 100, 10).is_none());
        assert!(gsm.evaluate(5, 100, 640).is_none(), "inside the bonus");
        // A second draw would give another bonus.
        gsm.set_jitter(200);
        assert!(gsm.evaluate(5, 101, 20).is_none(), "a new, young selection");
        assert!(gsm.evaluate(5, 101, 649).is_none(), "inside the bonus");
        assert_eq!(
            gsm.evaluate(5, 101, 650),
            Some(GenesisSyncState::PreSyncing)
        );
    }

    /// The same step with `Just Already` (L355-357): a new selection that is
    /// already too old is left at once, however long the bonus.
    #[test]
    fn a_new_selection_already_too_old_leaves_caught_up_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        std::fs::write(&marker, "").unwrap();
        let mut gsm =
            GenesisStateMachine::new(config_at(&marker), true, PeerStateRegistry::new(), Some(10));
        gsm.set_jitter(300);
        assert!(gsm.evaluate(5, 100, 10).is_none());
        assert_eq!(
            gsm.evaluate(5, 101, 600),
            Some(GenesisSyncState::PreSyncing)
        );
    }

    /// `threadDelay minCaughtUpDuration` (L310-313) holds a stale selection for
    /// that long after Syncing, and no longer.
    #[test]
    fn once_the_minimum_stay_has_passed_a_stale_selection_is_left() {
        let dir = tempfile::tempdir().unwrap();
        let registry = PeerStateRegistry::new();
        add_idling_peer(&registry, 1, 90);
        let config = GsmConfig {
            min_caught_up_dwell_secs: 5,
            ..config_at(&dir.path().join("m"))
        };
        let mut gsm = GenesisStateMachine::new(config, true, registry, None);
        gsm.set_jitter(0);
        gsm.evaluate(5, 100, 700);
        assert_eq!(gsm.evaluate(5, 100, 700), Some(GenesisSyncState::CaughtUp));
        assert!(gsm.evaluate(5, 100, 700).is_none(), "the minimum stay");
        gsm.min_stay_since = Instant::now().checked_sub(Duration::from_secs(6));
        assert!(gsm.min_stay_since.is_some());
        assert_eq!(
            gsm.evaluate(5, 100, 700),
            Some(GenesisSyncState::PreSyncing)
        );
    }

    /// Both consensus modes go through the same states and keep the same marker
    /// (`NodeKernel.hs` L284-334 forks the GSM without asking the mode). Only Genesis
    /// mode has an LoE, and only while it is on.
    #[test]
    fn both_modes_go_through_the_same_states_and_only_genesis_has_an_loe() {
        use GenesisSyncState::{CaughtUp, PreSyncing, Syncing};
        for (genesis_mode, loe_and_gdd_enabled) in [(true, true), (true, false), (false, true)] {
            let loe_runs = genesis_mode && loe_and_gdd_enabled;
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("m");
            let config = GsmConfig {
                min_active_blp: 3,
                min_caught_up_dwell_secs: 0,
                anti_thundering_herd_max_secs: 0,
                loe_and_gdd_enabled,
                ..config_at(&marker)
            };
            let registry = PeerStateRegistry::new();
            // A young tip without the marker is not caught up.
            let mut gsm =
                GenesisStateMachine::new(config, genesis_mode, registry.clone(), Some(100));
            assert_eq!(gsm.state(), PreSyncing);
            assert_eq!(gsm.compute_loe_slot().is_some(), loe_runs);
            // No trusted peers yet: `UntrustedState`.
            assert_eq!(gsm.evaluate(0, 100, 10), None);
            assert_eq!(gsm.evaluate(3, 100, 10), Some(Syncing));
            assert_eq!(gsm.compute_loe_slot().is_some(), loe_runs);
            add_idling_peer(&registry, 1, 90);
            assert_eq!(gsm.evaluate(3, 100, 10), Some(CaughtUp));
            assert!(marker.exists());
            assert_eq!(gsm.compute_loe_slot(), None);
            assert_eq!(gsm.evaluate(3, 100, 500_000), Some(PreSyncing));
            assert!(!marker.exists());
        }
    }

    /// Below CaughtUp the ledger is judged too old in both modes, but only a Genesis
    /// node syncs by the rules of Genesis.
    #[test]
    fn a_praos_node_below_caught_up_is_in_no_genesis_sync() {
        use GenesisSyncState::{CaughtUp, PreSyncing, Syncing};
        for genesis_mode in [true, false] {
            for state in [PreSyncing, Syncing, CaughtUp] {
                let at = GsmSnapshot::starting_in(state, genesis_mode, genesis_mode);
                let below = state != CaughtUp;
                assert_eq!(at.ledger_too_old(), below);
                assert_eq!(at.genesis_sync(), genesis_mode && below);
                assert_eq!(at.loe_slot, (genesis_mode && below).then_some(0));
            }
        }
    }

    // ── LoE metric view ──────────────────────────────────────────────────

    #[test]
    fn test_loe_slot_metric_per_state() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        let (mut gsm, reg) = make_gsm(true, &marker);
        assert_eq!(gsm.compute_loe_slot(), Some(0), "PreSyncing pins 0");
        gsm.evaluate(5, 100, 9_999);
        gsm.set_loe_tip_slot(1234);
        assert_eq!(gsm.compute_loe_slot(), Some(1234), "Syncing reports tip");
        add_idling_peer(&reg, 1, 50);
        gsm.evaluate(5, 100, 10);
        assert_eq!(gsm.compute_loe_slot(), None, "CaughtUp unconstrained");
    }

    // ── CSJ objection gate ───────────────────────────────────────────────

    fn make_syncing_gsm(marker: &std::path::Path) -> GenesisStateMachine {
        let config = GsmConfig {
            min_active_blp: 1,
            max_caught_up_age_secs: 600,
            min_caught_up_dwell_secs: 0,
            anti_thundering_herd_max_secs: 0,
            gdd_rate_limit_ms: 100,
            security_param_k: 2160,
            marker_path: marker.to_path_buf(),
            ..Default::default()
        };
        let registry = PeerStateRegistry::new();
        // CaughtUp needs ≥1 idling, not-better peer.
        add_idling_peer(&registry, 9, 50);
        let mut gsm = GenesisStateMachine::new(config, true, registry, None);
        gsm.set_jitter(0);
        gsm.evaluate(5, 100, 0);
        assert_eq!(gsm.state(), GenesisSyncState::Syncing);
        gsm
    }

    #[test]
    fn test_csj_objection_blocks_caught_up() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        let mut gsm = make_syncing_gsm(&marker);
        gsm.raise_objection(taddr(1));
        assert!(!gsm.csj_gate_satisfied());
        assert!(gsm.evaluate(5, 100, 10).is_none(), "objection blocks");
        gsm.resolve_objection(&taddr(1), CsjObjectionOutcome::DynamoWins);
        assert!(gsm.csj_gate_satisfied());
        assert_eq!(gsm.evaluate(5, 100, 10), Some(GenesisSyncState::CaughtUp));
    }

    #[test]
    fn test_csj_multiple_objections_all_must_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("m");
        let mut gsm = make_syncing_gsm(&marker);
        gsm.raise_objection(taddr(1));
        gsm.raise_objection(taddr(2));
        gsm.resolve_objection(&taddr(1), CsjObjectionOutcome::ObjectorWins);
        assert!(!gsm.csj_gate_satisfied());
        gsm.resolve_objection(&taddr(2), CsjObjectionOutcome::DynamoWins);
        assert!(gsm.csj_gate_satisfied());
    }

    // ── Actor integration (governor: LoE publication + GDD kills) ───────
    //
    // These run on a paused clock: the actor's 20 ms governor tick, the
    // tests' settle sleeps and their 2 s waits are all tokio time, which only
    // moves when nothing can run. A settle sleep therefore always covers the
    // same number of governor ticks, and a 2 s wait fails only if the actor
    // never gets there, whatever the CPU load.

    /// The selection as the tests below state it, a block number.
    struct UpTo(u64);

    impl CandidateOverSelection for UpTo {
        async fn none_is_better(
            &self,
            candidates: impl FnOnce() -> Option<Vec<(SocketAddr, CandidateFragment)>> + Send,
        ) -> bool {
            candidates().is_some_and(|c| none_is_longer(&c, self.0))
        }
    }

    struct ActorHarness {
        event_tx: mpsc::Sender<GsmEvent>,
        snapshot_rx: watch::Receiver<GsmSnapshot>,
        action_rx: mpsc::Receiver<GddAction>,
        registry: Arc<PeerStateRegistry>,
        loe: Arc<arc_swap::ArcSwap<dugite_consensus::loe::LoeState>>,
        reselect: Arc<ReselectSignal>,
        _tmp: tempfile::TempDir,
    }

    fn spawn_actor(genesis_mode: bool, min_blp: usize, k: u64) -> ActorHarness {
        spawn_actor_with(genesis_mode, min_blp, k, true, false)
    }

    /// `marker`: a caught-up marker is there, so the actor starts in CaughtUp
    /// (the tip's age is not given).
    fn spawn_actor_with(
        genesis_mode: bool,
        min_blp: usize,
        k: u64,
        loe_and_gdd_enabled: bool,
        marker_there: bool,
    ) -> ActorHarness {
        // A short rate limit, and an empty database.
        spawn_actor_on(
            genesis_mode,
            min_blp,
            k,
            loe_and_gdd_enabled,
            marker_there,
            20,
            0,
        )
    }

    /// `blocks`: our selection is the blocks 1 to `blocks`, each at the slot of its
    /// number and with the hash `h(number)`. None of them is immutable.
    fn spawn_actor_on(
        genesis_mode: bool,
        min_blp: usize,
        k: u64,
        loe_and_gdd_enabled: bool,
        marker_there: bool,
        gdd_rate_limit_ms: u64,
        blocks: u8,
    ) -> ActorHarness {
        let tmp = tempfile::tempdir().expect("tempdir");
        let marker = tmp.path().join("caught_up.marker");
        if marker_there {
            std::fs::write(&marker, "caught_up").expect("write the marker");
        }
        let config = GsmConfig {
            min_active_blp: min_blp,
            max_caught_up_age_secs: 600,
            min_caught_up_dwell_secs: 0,
            anti_thundering_herd_max_secs: 0,
            gdd_rate_limit_ms,
            security_param_k: k,
            marker_path: marker,
            loe_and_gdd_enabled,
        };
        let registry = PeerStateRegistry::new();
        let mut db = dugite_storage::ChainDB::open(tmp.path()).expect("chaindb");
        for n in 1..=blocks {
            use dugite_primitives::hash::Hash32;
            use dugite_primitives::time::{BlockNo, SlotNo};
            db.add_block(
                Hash32::from_bytes(h(n)),
                SlotNo(u64::from(n)),
                BlockNo(u64::from(n)),
                Hash32::from_bytes(h(n - 1)),
                b"block".to_vec(),
            )
            .expect("add a block");
        }
        db.shown();
        let chain_db = Arc::new(dugite_storage::SharedChainDb::new(db));
        let params = dugite_consensus::EraParams {
            epoch_size: 1_000,
            slot_length_ms: 1_000,
            safe_zone: 200,
            genesis_window: 50, // small sgen for tests
        };
        let era_history = Arc::new(tokio::sync::RwLock::new(
            dugite_consensus::EraHistory::from_genesis(params.clone(), params, 0),
        ));
        let loe = Arc::new(arc_swap::ArcSwap::from_pointee(
            dugite_consensus::loe::LoeState::Disabled,
        ));
        let reselect = Arc::new(ReselectSignal::default());
        let (event_tx, event_rx) = mpsc::channel(256);
        let (snapshot_tx, snapshot_rx) = watch::channel(GsmSnapshot {
            state: GenesisSyncState::PreSyncing,
            loe_slot: Some(0),
            genesis_mode: true,
        });
        let (action_tx, action_rx) = mpsc::channel(64);
        tokio::spawn(run_gsm_actor(
            config,
            genesis_mode,
            registry.clone(),
            chain_db,
            UpTo(1_000),
            era_history,
            loe.clone(),
            reselect.clone(),
            None,
            event_rx,
            snapshot_tx,
            action_tx,
        ));
        ActorHarness {
            event_tx,
            snapshot_rx,
            action_rx,
            registry,
            loe,
            reselect,
            _tmp: tmp,
        }
    }

    async fn drive_to_syncing(h: &ActorHarness) {
        h.event_tx
            .send(GsmEvent::SyncStatus {
                active_blp_count: 5,
                selection_block_no: 0,
                selection_hash: None,
                tip_age_secs: 9_999,
            })
            .await
            .unwrap();
        let mut rx = h.snapshot_rx.clone();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if rx.borrow().state == GenesisSyncState::Syncing {
                    break;
                }
                rx.changed().await.unwrap();
            }
        })
        .await
        .expect("reached Syncing");
    }

    /// The immutable tip and the candidates are read from one state of the ChainDB. One
    /// honest peer's candidate starts on our selection, after the immutable tip, and
    /// has a block less than the other's. A flush that is due just then waits.
    #[tokio::test]
    async fn a_flush_does_not_come_between_the_immutable_tip_and_the_candidates() {
        use dugite_primitives::hash::Hash32;
        use dugite_primitives::time::{BlockNo, SlotNo};
        let tmp = tempfile::tempdir().unwrap();
        let mut db = dugite_storage::ChainDB::open(tmp.path()).unwrap();
        for n in 1..=20u8 {
            let slot = u64::from(n);
            let hash = |n| Hash32::from_bytes(h(n));
            db.add_block(
                hash(n),
                SlotNo(slot),
                BlockNo(slot),
                hash(n - 1),
                b"block".to_vec(),
            )
            .unwrap();
        }
        assert_eq!(
            db.shown().flush_to_immutable_batch_retain(18, 100).unwrap(),
            2
        );
        let chain_db = Arc::new(dugite_storage::SharedChainDb::new(db));

        let (mut gsm, registry) = make_gsm(true, &tmp.path().join("marker"));
        assert_eq!(gsm.evaluate(3, 0, 9_999), Some(GenesisSyncState::Syncing));
        for (peer, anchor, head) in [(1, 5, 19), (2, 2, 20)] {
            let at = FragAnchor::Point(u64::from(anchor), h(anchor));
            let state = registry.register(taddr(peer), at);
            for n in anchor + 1..=head {
                state.on_roll_forward(FragEntry {
                    slot: u64::from(n),
                    hash: h(n),
                    block_no: u64::from(n),
                });
            }
            state.on_await_reply();
        }
        let params = dugite_consensus::EraParams {
            epoch_size: 1_000,
            slot_length_ms: 1_000,
            safe_zone: 200,
            genesis_window: 50,
        };
        let history = dugite_consensus::EraHistory::from_genesis(params.clone(), params, 0);
        let (action_tx, _actions) = mpsc::channel(4);
        let mut governor = Governor {
            k: 3,
            registry: registry.clone(),
            chain_db: chain_db.clone(),
            era_history: Arc::new(tokio::sync::RwLock::new(history)),
            loe_out: Arc::new(arc_swap::ArcSwap::from_pointee(
                dugite_consensus::loe::LoeState::Disabled,
            )),
            reselect: Arc::new(ReselectSignal::default()),
            action_tx,
            last_loe_head: None,
        };

        // The lock is fair: the governor reads first, then comes the flush.
        let held = chain_db.write().await;
        let run = tokio::spawn(async move { governor.run(&mut gsm).await.ok() });
        tokio::task::yield_now().await;
        let db = chain_db.clone();
        let flush = tokio::spawn(async move {
            let mut db = db.write().await;
            db.shown().flush_to_immutable_batch_retain(16, 100).unwrap()
        });
        tokio::task::yield_now().await;
        drop(held);
        assert_eq!(run.await.unwrap(), Some(false), "nobody is disconnected");
        assert_eq!(flush.await.unwrap(), 2);
        assert_eq!(registry.all().len(), 2);
    }

    /// A peer is judged by one state of it. One whose headers arrive while the governor
    /// waits for the era history has them all in the next run. Before, the last one's
    /// slot was set against the fragment from before, which then looked complete and
    /// less dense than the other peer's.
    #[tokio::test]
    async fn headers_that_arrive_during_a_run_are_not_half_seen() {
        let tmp = tempfile::tempdir().unwrap();
        let db = dugite_storage::ChainDB::open(tmp.path()).unwrap();
        let (mut gsm, registry) = make_gsm(true, &tmp.path().join("marker"));
        assert_eq!(gsm.evaluate(3, 0, 9_999), Some(GenesisSyncState::Syncing));
        let follow = |peer: u8, blocks: std::ops::RangeInclusive<u8>| {
            let state = registry.register(taddr(peer), FragAnchor::Origin);
            for n in blocks {
                state.on_roll_forward(FragEntry {
                    slot: u64::from(n % 100),
                    hash: h(n),
                    block_no: u64::from(n % 100),
                });
            }
            state
        };
        let _other = follow(1, 1..=3);
        let peer = follow(2, 101..=101);

        let params = dugite_consensus::EraParams {
            epoch_size: 1_000,
            slot_length_ms: 1_000,
            safe_zone: 200,
            genesis_window: 50,
        };
        let history = dugite_consensus::EraHistory::from_genesis(params.clone(), params, 0);
        let era_history = Arc::new(tokio::sync::RwLock::new(history));
        let (action_tx, _actions) = mpsc::channel(4);
        let loe = Arc::new(arc_swap::ArcSwap::from_pointee(
            dugite_consensus::loe::LoeState::Disabled,
        ));
        let mut governor = Governor {
            k: 3,
            registry: registry.clone(),
            chain_db: Arc::new(dugite_storage::SharedChainDb::new(db)),
            era_history: era_history.clone(),
            loe_out: loe.clone(),
            reselect: Arc::new(ReselectSignal::default()),
            action_tx,
            last_loe_head: None,
        };

        let held = era_history.write().await;
        let run = tokio::spawn(async move {
            let first = governor.run(&mut gsm).await.ok();
            (first, governor.run(&mut gsm).await.ok())
        });
        while loe.load().is_disabled() {
            tokio::task::yield_now().await;
        }
        for n in 102..=105u8 {
            peer.on_roll_forward(FragEntry {
                slot: u64::from(n % 100),
                hash: h(n),
                block_no: u64::from(n % 100),
            });
        }
        peer.on_header_arrival(500);
        drop(held);
        assert_eq!(run.await.unwrap(), (Some(false), Some(false)));
        assert_eq!(registry.all().len(), 2, "nobody is disconnected");
    }

    #[tokio::test(start_paused = true)]
    async fn test_actor_praos_mode_publishes_disabled_loe() {
        let h = spawn_actor(false, 1, 10);
        // Give the actor a couple of ticks.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(h.loe.load().is_disabled(), "praos: LoE must stay Disabled");
        drive_to_syncing(&h).await;
        assert!(h.loe.load().is_disabled(), "in Syncing too");
        assert_eq!(h.snapshot_rx.borrow().loe_slot, None);
        assert!(!h.snapshot_rx.borrow().genesis_mode);
    }

    #[tokio::test(start_paused = true)]
    async fn test_actor_presyncing_publishes_empty_fragment() {
        let h = spawn_actor(true, 5, 10);
        // Nudge an event so the governor runs.
        h.event_tx
            .send(GsmEvent::PeerActive { addr: taddr(1) })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        match &**h.loe.load() {
            dugite_consensus::loe::LoeState::Fragment { entries, k, .. } => {
                assert!(
                    entries.is_empty(),
                    "PreSyncing: empty fragment (k allowance)"
                );
                assert_eq!(*k, 10);
            }
            other => panic!("expected Fragment, got {other:?}"),
        }
    }

    /// `sharedCandidatePrefix` of no candidates is `stripCommonPrefix
    /// sharedAnchor []`, the empty fragment at the current chain's anchor, the
    /// immutable tip (`Genesis/Governor.hs` L294-311).
    ///
    /// Before: a separate `SelectionTip` value.
    #[tokio::test(start_paused = true)]
    async fn syncing_with_no_peers_publishes_the_empty_fragment_at_the_immutable_tip() {
        let h = spawn_actor(true, 1, 10);
        drive_to_syncing(&h).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        match &**h.loe.load() {
            dugite_consensus::loe::LoeState::Fragment { anchor, entries, k } => {
                assert_eq!(*anchor, None, "nothing is immutable: Origin");
                assert!(entries.is_empty());
                assert_eq!(*k, 10);
            }
            other => panic!("expected the empty fragment, got {other:?}"),
        }
    }

    /// Chain selection reads the LoE through the GSM state (`setGetLoEFragment`,
    /// `Node/Genesis.hs` L260-278), so whoever sees CaughtUp selects with the
    /// LoE disabled, the reprocess that state triggers included
    /// (`Genesis/Governor.hs` L172-174).
    ///
    /// Before: the snapshot went out first and the LoE up to one governor tick
    /// later, so that reprocess ran under Syncing's LoE.
    #[tokio::test(start_paused = true)]
    async fn the_loe_is_already_off_when_caught_up_is_published() {
        let h = spawn_actor(true, 1, 10);
        drive_to_syncing(&h).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!h.loe.load().is_disabled(), "Syncing: the LoE is on");
        add_idling_peer(&h.registry, 9, 50);
        let mut rx = h.snapshot_rx.clone();
        rx.borrow_and_update();
        h.event_tx
            .send(GsmEvent::SyncStatus {
                active_blp_count: 5,
                selection_block_no: 1_000,
                selection_hash: None,
                tip_age_secs: 10,
            })
            .await
            .unwrap();
        while rx.borrow_and_update().state != GenesisSyncState::CaughtUp {
            rx.changed().await.unwrap();
        }
        assert!(h.loe.load().is_disabled());
    }

    #[tokio::test(start_paused = true)]
    async fn test_actor_syncing_publishes_shared_prefix_and_kills_sparse_peer() {
        let h = spawn_actor(true, 1, 3);
        drive_to_syncing(&h).await;

        // Two peers anchored at Origin (the test ChainDB's immutable tip is
        // Origin). Both serve the same first block, then diverge: the dense
        // peer serves k+1 = 4 more blocks in the window; the sparse peer
        // serves one block on a different fork and goes idle.
        let dense = h.registry.register(taddr(1), FragAnchor::Origin);
        let connection = ConnectionNumber::next();
        let sparse = h
            .registry
            .register_on(connection, taddr(2), FragAnchor::Origin);
        for st in [&dense, &sparse] {
            st.on_roll_forward(FragEntry {
                slot: 1,
                hash: h2(0xaa),
                block_no: 1,
            });
        }
        for (i, slot) in [(2u8, 5u64), (3, 6), (4, 7), (5, 8)] {
            dense.on_roll_forward(FragEntry {
                slot,
                hash: h2(i),
                block_no: slot,
            });
        }
        sparse.on_roll_forward(FragEntry {
            slot: 9,
            hash: h2(0xbb),
            block_no: 2,
        });
        sparse.on_await_reply();

        // Wake the governor.
        h.event_tx
            .send(GsmEvent::PeerIdling { addr: taddr(2) })
            .await
            .unwrap();

        // Expect the sparse peer to be killed by the GDD.
        let mut action_rx = h.action_rx;
        let action = tokio::time::timeout(Duration::from_secs(2), action_rx.recv())
            .await
            .expect("GDD verdict within 2s")
            .expect("channel open");
        match action {
            GddAction::DisconnectPeer(addr, number) => {
                assert_eq!((addr, number), (taddr(2), connection))
            }
        }

        // The published LoE fragment is the shared prefix: exactly the one
        // common block at slot 1.
        match &**h.loe.load() {
            dugite_consensus::loe::LoeState::Fragment { entries, .. } => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].slot, 1);
            }
            other => panic!("expected Fragment, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_actor_caught_up_disables_loe() {
        let h = spawn_actor(true, 1, 10);
        drive_to_syncing(&h).await;
        // CaughtUp needs ≥1 idling, not-better peer in the registry.
        add_idling_peer(&h.registry, 9, 50);
        h.event_tx
            .send(GsmEvent::SyncStatus {
                active_blp_count: 5,
                selection_block_no: 1_000,
                selection_hash: None,
                tip_age_secs: 10,
            })
            .await
            .unwrap();
        let mut rx = h.snapshot_rx.clone();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if rx.borrow().state == GenesisSyncState::CaughtUp {
                    break;
                }
                rx.changed().await.unwrap();
            }
        })
        .await
        .expect("reached CaughtUp");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(h.loe.load().is_disabled(), "CaughtUp: LoE disabled");
    }

    #[tokio::test(start_paused = true)]
    async fn test_csj_events_via_actor_channel() {
        let h = spawn_actor(true, 1, 10);
        drive_to_syncing(&h).await;
        // CaughtUp needs ≥1 idling, not-better peer in the registry.
        add_idling_peer(&h.registry, 9, 50);
        // Raise an objection, verify CaughtUp is blocked, resolve, verify
        // CaughtUp becomes reachable.
        h.event_tx
            .send(GsmEvent::ObjectionRaised {
                peer: taddr(7),
                lo: Point::Origin,
                hi: Point::Specific(100, [1; 32]),
            })
            .await
            .unwrap();
        h.event_tx
            .send(GsmEvent::SyncStatus {
                active_blp_count: 5,
                selection_block_no: 1_000,
                selection_hash: None,
                tip_age_secs: 10,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(h.snapshot_rx.borrow().state, GenesisSyncState::Syncing);

        h.event_tx
            .send(GsmEvent::ObjectionResolved {
                peer: taddr(7),
                outcome: CsjObjectionOutcome::DynamoWins,
            })
            .await
            .unwrap();
        h.event_tx
            .send(GsmEvent::SyncStatus {
                active_blp_count: 5,
                selection_block_no: 1_000,
                selection_hash: None,
                tip_age_secs: 10,
            })
            .await
            .unwrap();
        let mut rx = h.snapshot_rx.clone();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if rx.borrow().state == GenesisSyncState::CaughtUp {
                    break;
                }
                rx.changed().await.unwrap();
            }
        })
        .await
        .expect("CaughtUp after objection resolution");
    }

    // ── Re-triggered chain selection (`gddWatcher`, Genesis/Governor.hs L167-188) ─

    async fn wake(h: &ActorHarness) {
        h.event_tx
            .send(GsmEvent::PeerActive { addr: taddr(1) })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    fn entry(slot: u64, hash: u8, block_no: u64) -> FragEntry {
        FragEntry {
            slot,
            hash: h2(hash),
            block_no,
        }
    }

    /// `when (AF.headHash oldLoEFrag /= AF.headHash loeFrag) $
    /// triggerChainSelectionAsync` (L180-184): the head's hash decides, so a
    /// new head at the old head's slot re-triggers, and the same head does not
    /// even though the LoE is published again.
    #[tokio::test(start_paused = true)]
    async fn in_syncing_a_new_loe_head_requests_a_reselection_even_at_the_same_slot() {
        let h = spawn_actor(true, 1, 10);
        drive_to_syncing(&h).await;
        let peer = h.registry.register(taddr(1), FragAnchor::Origin);
        wake(&h).await;
        assert!(
            !h.reselect.take(),
            "the head is still genesis, where `varLoEFragment` starts"
        );

        peer.on_roll_forward(entry(5, 0xaa, 1));
        wake(&h).await;
        assert!(h.reselect.take(), "genesis to the block at slot 5");

        let published = h.loe.load_full();
        wake(&h).await;
        assert!(
            !Arc::ptr_eq(&published, &h.loe.load_full()),
            "the governor ran again"
        );
        assert!(!h.reselect.take(), "the same head");

        // The peer goes; another one is on a different block of the same slot.
        h.registry.deregister(&taddr(1));
        h.registry
            .register(taddr(2), FragAnchor::Origin)
            .on_roll_forward(entry(5, 0xbb, 1));
        wake(&h).await;
        assert_eq!(
            h.loe.load().fragment_tip().map(|p| (p.slot, p.hash)),
            Some((5, h2(0xbb)))
        );
        assert!(h.reselect.take(), "another block at the same slot");
    }

    /// In Syncing with a rate limit of a second, and no peer for three seconds. The
    /// node's status comes each second all the while, the last one 100 ms ago.
    async fn three_seconds_without_a_peer() -> ActorHarness {
        let harness = spawn_actor_on(true, 1, 10, true, false, 1_000, 5);
        drive_to_syncing(&harness).await;
        for _ in 0..3 {
            tokio::time::sleep(Duration::from_millis(1_000)).await;
            harness
                .event_tx
                .send(GsmEvent::SyncStatus {
                    active_blp_count: 5,
                    selection_block_no: 5,
                    selection_hash: Some(h(5)),
                    tip_age_secs: 9_999,
                })
                .await
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(harness.loe.load().fragment_tip(), None, "no peer");
        assert!(!harness.reselect.take());
        harness
    }

    /// A peer whose intersection is our tip, as its ChainSync client registers it.
    async fn connect_at_our_tip(harness: &ActorHarness) -> Arc<PeerChainState> {
        let peer = harness
            .registry
            .register(taddr(1), FragAnchor::Point(5, h(5)));
        harness
            .event_tx
            .send(GsmEvent::PeerRegistered {
                addr: taddr(1),
                intersection_slot: 5,
                tip_slot: 5,
            })
            .await
            .unwrap();
        peer
    }

    /// The watcher waits for a change and acts on it at once (`runWatcher`,
    /// `Util/STM.hs` L132-152), then waits out the rate limit
    /// (`Genesis/Governor.hs` L185-188). So a peer that stays for 200 ms still lets us
    /// select what we have stored of its chain.
    ///
    /// Before: the governor ran on a fixed tick, and such a peer was gone again
    /// before the next one.
    #[tokio::test(start_paused = true)]
    async fn a_peer_that_stays_for_less_than_the_rate_limit_moves_the_loe() {
        let harness = three_seconds_without_a_peer().await;
        connect_at_our_tip(&harness).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        let head = || harness.loe.load().fragment_tip().map(|p| (p.slot, p.hash));
        assert_eq!(head(), Some((5, h(5))), "the governor ran at once");
        assert!(harness.reselect.take());

        tokio::time::sleep(Duration::from_millis(190)).await;
        harness.registry.deregister(&taddr(1));
        harness
            .event_tx
            .send(GsmEvent::PeerDisconnected { addr: taddr(1) })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(head(), Some((5, h(5))), "within the rate limit");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(head(), None, "the peer has gone");
    }

    /// Changes that come within the rate limit are served together, by one run at its
    /// end, and without a change there is no further run.
    #[tokio::test(start_paused = true)]
    async fn many_changes_within_the_rate_limit_give_one_further_run() {
        let harness = three_seconds_without_a_peer().await;
        let mut published = harness.loe.load_full();
        let peer = connect_at_our_tip(&harness).await;
        let mut runs = Vec::new();
        for ms in 0..3_000u64 {
            if ms < 900 && ms % 50 == 10 {
                peer.on_header_arrival(6 + ms / 50);
                harness
                    .event_tx
                    .send(GsmEvent::PeerTipUpdated {
                        addr: taddr(1),
                        tip_slot: 6 + ms / 50,
                    })
                    .await
                    .unwrap();
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
            // Each run publishes a new value.
            let now = harness.loe.load_full();
            if !Arc::ptr_eq(&published, &now) {
                runs.push(ms);
                published = now;
            }
        }
        assert_eq!(runs.len(), 2, "runs at {runs:?} ms");
        assert!(runs[0] < 10, "the first change at once: {runs:?} ms");
        assert!(
            (990..=1_010).contains(&(runs[1] - runs[0])),
            "the others at the end of the limit: {runs:?} ms"
        );
    }

    /// A run for the node's status that disconnected a peer calls for another one, which
    /// waits out the limit like any other (`threadDelay`, `Genesis/Governor.hs` L188).
    #[tokio::test(start_paused = true)]
    async fn the_run_after_a_disconnection_waits_out_the_rate_limit() {
        let limit = Duration::from_secs(1);
        let start = tokio::time::Instant::now();
        let mut schedule = Schedule {
            limit,
            last: start,
            last_for_change: start,
            changed: false,
            refresh: true,
        };
        let status_run = start + 5 * limit;
        schedule.ran(status_run, false, true);
        assert_eq!(schedule.due(), Some(status_run + limit));
        // One that disconnected nobody does not hold up the next change.
        schedule.ran(status_run + limit, false, false);
        assert_eq!(schedule.due(), None);
        schedule.changed = true;
        assert_eq!(schedule.due(), Some(status_run + limit));
    }

    /// `GSM.PreSyncing -> pure ()` (L171): nothing is re-triggered, on the way
    /// in or in it.
    #[tokio::test(start_paused = true)]
    async fn in_presyncing_no_reselection_is_requested() {
        let h = spawn_actor(true, 5, 10);
        h.registry
            .register(taddr(1), FragAnchor::Origin)
            .on_roll_forward(entry(5, 0xaa, 1));
        wake(&h).await;
        assert_eq!(h.snapshot_rx.borrow().state, GenesisSyncState::PreSyncing);
        assert!(!h.reselect.take());
    }

    /// `GSM.CaughtUp -> triggerChainSelectionAsync` (L172-174), on entry and,
    /// as the watcher's initial fingerprint is `Nothing` (L123), at startup.
    /// The LoE is disabled by then.
    #[tokio::test(start_paused = true)]
    async fn caught_up_requests_a_reselection_at_startup_and_on_entry() {
        let h = spawn_actor_with(true, 1, 10, true, true);
        h.reselect.requested().await;
        assert_eq!(h.snapshot_rx.borrow().state, GenesisSyncState::CaughtUp);
        assert!(h.loe.load().is_disabled());

        let h = spawn_actor(true, 1, 10);
        drive_to_syncing(&h).await;
        // Idle with an empty fragment: the LoE's head stays at genesis.
        h.registry
            .register(taddr(9), FragAnchor::Origin)
            .on_await_reply();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!h.reselect.take());
        h.event_tx
            .send(GsmEvent::SyncStatus {
                active_blp_count: 5,
                selection_block_no: 1_000,
                selection_hash: None,
                tip_age_secs: 10,
            })
            .await
            .unwrap();
        h.reselect.requested().await;
        assert_eq!(h.snapshot_rx.borrow().state, GenesisSyncState::CaughtUp);
        assert!(h.loe.load().is_disabled());
    }

    /// `LoEAndGDDDisabled -> pure ()` (`NodeKernel.hs` L347-348): the states go
    /// on, the LoE stays off and nothing is re-triggered.
    #[tokio::test(start_paused = true)]
    async fn with_the_loe_and_gdd_off_the_governor_does_nothing() {
        let h = spawn_actor_with(true, 1, 10, false, false);
        drive_to_syncing(&h).await;
        h.registry
            .register(taddr(1), FragAnchor::Origin)
            .on_roll_forward(entry(5, 0xaa, 1));
        wake(&h).await;
        assert!(h.loe.load().is_disabled());
        assert!(!h.reselect.take());
    }

    /// `bonus <- uniformR (0, 300)` is drawn by `blockWhileCaughtUp`
    /// (GSM.hs L320-338), once for each stay in CaughtUp.
    ///
    /// Before: once for the life of the process.
    #[test]
    fn the_bonus_is_drawn_again_for_each_stay_in_caught_up() {
        let dir = tempfile::tempdir().unwrap();
        let registry = PeerStateRegistry::new();
        add_idling_peer(&registry, 1, 90);
        let config = GsmConfig {
            anti_thundering_herd_max_secs: 300,
            ..config_at(&dir.path().join("m"))
        };
        let mut gsm = GenesisStateMachine::new(config, true, registry, None);
        let mut left_at = HashSet::new();
        for _ in 0..32 {
            gsm.evaluate(5, 100, 10);
            assert_eq!(gsm.evaluate(5, 100, 10), Some(GenesisSyncState::CaughtUp));
            assert!(gsm.evaluate(5, 100, 10).is_none());
            let age = (600..=900)
                .find(|age| gsm.evaluate(5, 100, *age).is_some())
                .expect("left at the latest at the limit plus 300 s");
            left_at.insert(age);
        }
        assert!(left_at.len() > 1, "always left at {left_at:?}");
    }

    fn h2(b: u8) -> [u8; 32] {
        [b; 32]
    }
}
