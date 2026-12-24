//! Governor — target-driven peer promotion/demotion decisions.
//!
//! The Governor compares current peer state counts against configured targets
//! and emits actions (promote, demote, discover) to bring the counts in line.
//!
//! ## Churn
//! Periodically rotates peers to prevent stale connections and improve
//! network health (every 10-20 minutes, matching Haskell).

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use super::manager::{PeerManager, PeerState};
use super::metrics::HotScore;
use super::selection::{
    cold_promotion_order, hot_demotion_order, select_cold_to_forget, select_warm_to_demote,
    select_worst_hot, warm_demotion_order, warm_promotion_order,
};

/// Target peer counts for the governor.
///
/// Aggregate targets (`target_warm`, `target_hot`, `max_cold`) apply to ALL
/// peers regardless of category. Big-ledger targets enforce a MINIMUM number
/// of warm/hot connections to "Big Ledger Peers" (the top-90% of stake — see
/// `dugite_node::ledger_peers::accumulate_big_ledger_stake`). Big-ledger peers count toward the
/// aggregate targets too, so `target_hot_big_ledger <= target_hot` should
/// hold (typically 5 BLPs out of 20 total hot, matching cardano-node's
/// `TargetNumberOfActiveBigLedgerPeers` default).
#[derive(Debug, Clone)]
pub struct PeerTargets {
    /// Target number of warm peers (TCP connected, keepalive).
    pub target_warm: usize,
    /// Target number of hot peers (fully syncing).
    pub target_hot: usize,
    /// Maximum number of cold peers to track.
    pub max_cold: usize,
    /// Target number of BLPs that must be warm or hot.
    /// Default 0 disables the BLP-specific minimum.
    pub target_warm_big_ledger: usize,
    /// Target number of BLPs that must be hot.
    /// Default 0 disables the BLP-specific minimum.
    pub target_hot_big_ledger: usize,
}

impl Default for PeerTargets {
    fn default() -> Self {
        // Production defaults — match Haskell `cardano-diffusion`'s
        // `defaultDeadlineTargets` (lines in
        // `cardano-diffusion/lib/Cardano/Network/Diffusion/Configuration.hs`).
        // Previously dugite shipped `target_hot=5, target_warm=10` which is
        // far below Haskell's `targetNumberOfActivePeers=20,
        // targetNumberOfEstablishedPeers=30`.  The low cap caused
        // `aboveTargetOther` to fire continuously whenever any inbound
        // promoted peer pushed `hot_count > 5` — driving the OOM-on-churn
        // class of bugs documented in #703.
        Self {
            target_warm: 30,
            target_hot: 20,
            max_cold: 150,
            // Big-ledger active peers (Haskell `targetNumberOfActiveBigLedgerPeers = 5`).
            target_warm_big_ledger: 5,
            target_hot_big_ledger: 5,
        }
    }
}

/// Governor configuration.
#[derive(Debug, Clone)]
pub struct GovernorConfig {
    /// Peer count targets.
    pub targets: PeerTargets,
    /// Minimum interval between hot churn rotations (demote worst hot, promote
    /// best warm) while the node is caught up — the *deadline* churn cadence.
    ///
    /// Maps to Haskell `defaultDeadlineChurnInterval = 3300 s` (55 min). Used
    /// whenever the governor is not in bulk-sync mode (see [`Governor::set_bulk_sync_mode`]).
    pub hot_churn_interval: Duration,
    /// Minimum interval between hot churn rotations while the node is bulk
    /// syncing (behind the network tip) — the faster *bulk-sync* churn cadence
    /// that sheds slow peers quickly during catch-up.
    ///
    /// Maps to Haskell `defaultBulkChurnInterval = 900 s` (15 min). Selected
    /// over [`hot_churn_interval`] only while [`Governor::bulk_sync_mode`] is set.
    pub bulk_sync_churn_interval: Duration,
    /// Minimum interval between cold churn sweeps (forget cold peers).
    pub cold_churn_interval: Duration,
    /// Minimum interval between warm churn rotations (demote a warm peer, or promote a cold one).
    pub warm_churn_interval: Duration,
    /// Per-peer cooldown after a hot→warm demotion during which the peer
    /// is excluded from Cold→Warm and Warm→Hot re-promotion candidates.
    ///
    /// Mirrors Haskell's `policyPeerShareActivationDelay` (300s) and
    /// `minActivateTime` in `Ouroboros.Network.PeerSelection.Governor`.
    /// Without this, a peer demoted by an `aboveTarget` decision is
    /// reconnected on the next governor tick (~2s) via the `#516`
    /// single-use-channel workaround, immediately re-promoted, and
    /// re-demoted — a 4-second flap loop that the preprod soak surfaced
    /// in issue #671 (264 demotes / 31 minutes, worst peer churned 133×).
    pub demote_cooldown: Duration,
}

impl Default for GovernorConfig {
    fn default() -> Self {
        Self {
            targets: PeerTargets::default(),
            // Haskell `defaultDeadlineChurnInterval = 3300 s` + jitter of up
            // to 600 s.  3300 s = 55 min.  Using the lower bound here for
            // determinism; #703 fix B adds jitter via inbound maturation.
            // Previously this was 600 s — 5.5× more aggressive than Haskell,
            // contributing to the demote-promote-demote loop in #703.
            hot_churn_interval: Duration::from_secs(3300), // 55 minutes (Haskell deadline default)
            bulk_sync_churn_interval: Duration::from_secs(900), // 15 minutes (Haskell bulk-sync default)
            cold_churn_interval: Duration::from_secs(900),
            warm_churn_interval: Duration::from_secs(600),
            // 5 minutes — matches Haskell's `policyPeerShareActivationDelay`.
            // Long enough to prevent the 4-second flap loop reproduced in
            // issue #671 but short enough that legitimately-churned peers
            // re-enter the active set within a single churn cycle.
            demote_cooldown: Duration::from_secs(300),
        }
    }
}

/// Per-group local root target, passed to the governor so it can
/// independently ensure each group meets its warm/hot valency.
///
/// Matches Haskell's `belowTargetLocal` in `EstablishedPeers.hs` and
/// `ActivePeers.hs`: each local root group is checked independently
/// against its own warm and hot valency targets, regardless of aggregate
/// peer counts.
#[derive(Debug, Clone)]
pub struct LocalRootGroupTarget {
    /// Addresses belonging to this group.
    pub members: HashSet<SocketAddr>,
    /// Target warm (established) peers in this group.
    pub warm_valency: usize,
    /// Target hot (active) peers in this group.
    pub hot_valency: usize,
}

/// Actions the governor can emit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GovernorAction {
    /// Promote a cold peer to warm (establish TCP connection).
    PromoteToWarm(SocketAddr),
    /// Promote a warm peer to hot (start sync protocols).
    PromoteToHot(SocketAddr),
    /// Demote a hot peer to warm (stop sync protocols).
    DemoteToWarm(SocketAddr),
    /// Demote a warm peer to cold (close TCP connection).
    DemoteToCold(SocketAddr),
    /// Discover more peers (not enough cold peers).
    DiscoverMore,
    /// Forget (remove) a cold peer from the registry.
    ///
    /// Emitted during cold churn to evict non-topology peers
    /// when the cold pool exceeds 150% of `max_cold`.
    ForgetPeer(SocketAddr),
    /// Request peer addresses from a warm peer via PeerSharing protocol.
    ///
    /// Emitted when the cold pool is low and a warm peer with PeerSharing
    /// capability is available. The connection orchestrator should send
    /// `MsgShareRequest` and add discovered routable addresses to the cold set.
    PeerShareRequest(SocketAddr),
}

/// Peer governor — computes actions to bring peer counts to targets.
///
/// Implements three independent churn timers matching Haskell's
/// `Ouroboros.Network.PeerSelection.Governor`:
/// - Hot churn: rotates one hot peer against a warm one
/// - Cold churn: forgets cold peers when pool is oversized
/// - Warm churn: rotates one warm peer; which one: `super::selection`
pub struct Governor {
    config: GovernorConfig,
    last_hot_churn: Instant,
    last_cold_churn: Instant,
    last_warm_churn: Instant,
    /// Peers for which a cold→warm (connect) promotion is currently in
    /// flight asynchronously.  Cleared by `promotion_cold_completed()`.
    /// Prevents double-promotion across governor ticks when async
    /// connection attempts are slow to complete.
    in_progress_promote_cold: HashSet<SocketAddr>,
    /// Peers for which a warm→hot (activate) promotion is currently in
    /// flight asynchronously.  Cleared by `promotion_warm_completed()`.
    in_progress_promote_warm: HashSet<SocketAddr>,
    /// Per-peer post-demote cooldown timestamps. Each entry is the
    /// `Instant` at which the cooldown expires (i.e. demote time +
    /// `demote_cooldown`). Peers in this map are excluded from
    /// Cold→Warm and Warm→Hot promotion candidates until their entry
    /// expires; the lazy GC removes expired entries on each governor
    /// tick.
    ///
    /// See issue #671 — without this, a peer demoted by `aboveTarget`
    /// (or by the BLP-aggregate cap added in the same fix) is
    /// immediately re-promoted on the next 2-second governor tick via
    /// the Cold→Warm reconnect path that the `#516` single-use-channel
    /// workaround forces.
    recently_demoted: HashMap<SocketAddr, Instant>,
    /// When `true`, hot churn uses [`GovernorConfig::bulk_sync_churn_interval`]
    /// (faster) instead of [`GovernorConfig::hot_churn_interval`]. Set by the
    /// node from its at-tip signal: bulk-syncing (behind tip) → `true`,
    /// caught-up → `false`. Mirrors the Haskell `FetchMode` BulkSync/Deadline
    /// churn-cadence split.
    bulk_sync_mode: bool,
    /// When `Some`, only peers in this TRUSTED set (bootstrap peers ∪
    /// trustable local roots) are promoted, by whichever rule: cardano-node
    /// clamps the local roots to the trustable ones and has no big ledger
    /// peers then. Empty while the connections of before are given up, when
    /// nothing is promoted. Mirrors Haskell's
    /// `requiresBootstrapPeers` clamping (`Cardano.Network.PeerSelection.
    /// Governor.Monitor`): while the ledger judgement is TooOld and
    /// bootstrap peers are in use, the governor never establishes an
    /// untrusted peer — which is the ONLY reason the HAA closure
    /// ("every established outbound peer is trusted",
    /// `outboundConnectionsState` in `Governor.Types`) is satisfiable
    /// during sync. The node sets this while bootstrap peers are required
    /// and clears it (`None`) when they are not. Refreshed every
    /// governor tick, so late bootstrap DNS resolutions are picked up.
    sync_trusted_only: Option<HashSet<SocketAddr>>,
}

impl Governor {
    /// Create a new governor with the given configuration.
    pub fn new(config: GovernorConfig) -> Self {
        let now = Instant::now();
        Self {
            config,
            last_hot_churn: now,
            last_cold_churn: now,
            last_warm_churn: now,
            in_progress_promote_cold: HashSet::new(),
            in_progress_promote_warm: HashSet::new(),
            recently_demoted: HashMap::new(),
            bulk_sync_mode: false,
            sync_trusted_only: None,
        }
    }

    /// Record a hot→warm demotion in the cooldown map so the peer is
    /// excluded from Cold→Warm and Warm→Hot promotion candidates for
    /// `demote_cooldown` (default 300s — matches Haskell's
    /// `policyPeerShareActivationDelay`).
    ///
    /// Called internally by every code path that pushes a
    /// `GovernorAction::DemoteToWarm` so that all demote sites benefit
    /// from the flap-prevention behaviour added for issue #671.
    fn record_demote(&mut self, addr: SocketAddr, now: Instant) {
        self.recently_demoted
            .insert(addr, now + self.config.demote_cooldown);
    }

    /// Return `true` if the peer is in post-demote cooldown.
    fn in_cooldown(&self, addr: &SocketAddr, now: Instant) -> bool {
        self.recently_demoted
            .get(addr)
            .is_some_and(|expiry| now < *expiry)
    }

    /// Number of peers currently in post-demote cooldown. Test helper.
    #[cfg(test)]
    pub fn cooldown_size(&self) -> usize {
        self.recently_demoted.len()
    }

    /// Replace the governor's peer targets with new values from a live config
    /// update (e.g. delivered via a `tokio::sync::watch` channel on SIGHUP).
    ///
    /// Only the target fields (`target_warm`, `target_hot`, `max_cold`,
    /// `target_warm_big_ledger`, `target_hot_big_ledger`) are updated; churn
    /// intervals remain unchanged by this call. The updated targets take effect
    /// on the *next* call to [`compute_actions_with_blp`] — there is no
    /// retroactive effect on in-flight promotions.
    pub fn update_targets(&mut self, new_targets: PeerTargets) {
        self.config.targets = new_targets;
    }

    /// Update the hot-churn cadences from a live config reload (SIGHUP).
    ///
    /// `deadline` is the caught-up cadence (`ChurnIntervalNormalSecs`,
    /// Haskell `defaultDeadlineChurnInterval`); `bulk_sync` is the catch-up
    /// cadence (`ChurnIntervalSyncSecs`, Haskell `defaultBulkChurnInterval`).
    /// Takes effect on the next churn evaluation; in-flight timers are not reset.
    pub fn update_churn_intervals(&mut self, deadline: Duration, bulk_sync: Duration) {
        self.config.hot_churn_interval = deadline;
        self.config.bulk_sync_churn_interval = bulk_sync;
    }

    /// Switch the hot-churn cadence between bulk-sync (catch-up) and deadline
    /// (caught-up). The node drives this from its at-tip signal so that, while
    /// catching up, slow hot peers are rotated out faster — matching the
    /// Haskell `FetchMode` BulkSync/Deadline churn split.
    pub fn set_bulk_sync_mode(&mut self, on: bool) {
        self.bulk_sync_mode = on;
    }

    /// Restrict every promotion to a trusted peer set (`Some`), or lift the
    /// restriction (`None`).
    ///
    /// See the [`Governor::sync_trusted_only`] field docs — this is the
    /// dugite analogue of Haskell's `requiresBootstrapPeers` governor
    /// clamping, driven by the node while bootstrap peers are configured
    /// and its chain is too old. A local root that is not trustable is no
    /// more allowed than any other peer.
    pub fn set_sync_trusted_restriction(&mut self, trusted: Option<HashSet<SocketAddr>>) {
        self.sync_trusted_only = trusted;
    }

    /// Whether the trusted-only restriction keeps this peer from being promoted.
    fn is_restricted(&self, addr: &SocketAddr) -> bool {
        self.sync_trusted_only
            .as_ref()
            .is_some_and(|trusted| !trusted.contains(addr))
    }

    /// The hot-churn interval currently in effect (bulk-sync vs deadline).
    fn effective_hot_churn_interval(&self) -> Duration {
        if self.bulk_sync_mode {
            self.config.bulk_sync_churn_interval
        } else {
            self.config.hot_churn_interval
        }
    }

    /// Signal that a cold→warm promotion has completed (succeeded or failed).
    ///
    /// The caller — typically the connection orchestrator — must invoke this
    /// after every `GovernorAction::PromoteToWarm` attempt regardless of
    /// outcome so the governor can re-evaluate the peer on the next tick.
    pub fn promotion_cold_completed(&mut self, addr: &SocketAddr) {
        self.in_progress_promote_cold.remove(addr);
    }

    /// Signal that a warm→hot promotion has completed (succeeded or failed).
    ///
    /// Must be called after every `GovernorAction::PromoteToHot` attempt.
    pub fn promotion_warm_completed(&mut self, addr: &SocketAddr) {
        self.in_progress_promote_warm.remove(addr);
    }

    /// What the demotion of a hot peer went by, so that the choice can be checked in the
    /// log. `delivering_since` is the slot that decides between equal scores: no slot goes
    /// first, then the lowest; between equals in both, a draw decided.
    fn log_hot_demotion(
        &self,
        rule: &str,
        peer: SocketAddr,
        (score, delivering_since): HotScore,
        fetcher: Option<SocketAddr>,
    ) {
        tracing::debug!(
            %peer,
            rule,
            score,
            score_counts = if self.bulk_sync_mode {
                "bytes fetched"
            } else {
                "headers and blocks delivered first"
            },
            ?delivering_since,
            ?fetcher,
            "Governor demotes a hot peer to warm"
        );
    }

    /// cardano-node's demotions of big ledger peers above their targets
    /// (ouroboros-network 2.1.1.0 `Governor/ActivePeers.hs`
    /// `aboveTargetBigLedgerPeers` L657-735, `Governor/EstablishedPeers.hs`
    /// `aboveTargetBigLedgerPeers` L780-857):
    ///
    /// - hot: above `target_hot_big_ledger`, demote `active - target -
    ///   |demoting to cold|` of the hot big ledger peers that are not local
    ///   roots and not already demoting to cold, to warm, in the order of
    ///   [`hot_demotion_order`];
    /// - warm: above `target_warm_big_ledger`, demote `min(established -
    ///   target, established - active) - |warm→cold in flight| - |warm→hot in
    ///   flight| - |warm big ledger peers demoting to cold|` of the warm big ledger peers not in
    ///   flight, to cold, in the order of [`warm_demotion_order`].
    ///
    /// Peers the trusted-only clamp demotes to cold this tick are the ones
    /// `inProgressDemoteToCold` holds. `inProgressDemoteWarm` holds the peers
    /// whose release has not completed ([`PeerManager::begin_release`]), and is
    /// subtracted whole, ordinary peers included (`Governor/EstablishedPeers.hs`
    /// L844-849).
    #[allow(clippy::too_many_arguments)]
    fn demote_big_ledger_peers_above_target(
        &mut self,
        peer_manager: &PeerManager,
        active_fetch_peer: Option<SocketAddr>,
        big_ledger_peers: &HashSet<SocketAddr>,
        local_root_members: &HashSet<SocketAddr>,
        demoting_to_cold: &HashSet<SocketAddr>,
        now: Instant,
        actions: &mut Vec<GovernorAction>,
    ) {
        let state = |a: &SocketAddr| peer_manager.get_peer(a).map(|p| p.state);
        let hot: Vec<SocketAddr> = big_ledger_peers
            .iter()
            .copied()
            .filter(|a| state(a) == Some(PeerState::Hot))
            .collect();
        let warm: Vec<SocketAddr> = big_ledger_peers
            .iter()
            .copied()
            .filter(|a| state(a) == Some(PeerState::Warm))
            .collect();
        let active = hot.len();
        let established = active + warm.len();

        // ActivePeers.aboveTargetBigLedgerPeers.
        let target_hot = self.config.targets.target_hot_big_ledger;
        if active > target_hot {
            let hot_demoting_to_cold = hot.iter().filter(|a| demoting_to_cold.contains(a)).count();
            let to_demote = active - target_hot;
            let to_demote = to_demote.saturating_sub(hot_demoting_to_cold);
            let available: Vec<SocketAddr> = hot
                .iter()
                .copied()
                .filter(|a| !demoting_to_cold.contains(a) && !local_root_members.contains(a))
                .collect();
            let order = hot_demotion_order(peer_manager, self.bulk_sync_mode, available);
            for (addr, score) in order.into_iter().take(to_demote) {
                self.log_hot_demotion("big ledger target", addr, score, active_fetch_peer);
                actions.push(GovernorAction::DemoteToWarm(addr));
                self.record_demote(addr, now);
            }
        }

        // EstablishedPeers.aboveTargetBigLedgerPeers.
        let target_warm = self.config.targets.target_warm_big_ledger;
        if established > target_warm {
            let warm_demoting_to_cold =
                warm.iter().filter(|a| demoting_to_cold.contains(a)).count();
            let to_demote = (established - target_warm).min(established - active);
            // The clamp names a peer again at each tick until it is released.
            let releasing = peer_manager
                .known_peers()
                .filter(|(a, p)| p.is_releasing() && !demoting_to_cold.contains(a))
                .count();
            let to_demote = to_demote
                .saturating_sub(releasing)
                .saturating_sub(self.in_progress_promote_warm.len())
                .saturating_sub(warm_demoting_to_cold);
            let available: Vec<SocketAddr> = warm
                .iter()
                .copied()
                .filter(|a| {
                    !self.in_progress_promote_warm.contains(a)
                        && !demoting_to_cold.contains(a)
                        && peer_manager.get_peer(a).is_some_and(|p| !p.deactivating)
                })
                .collect();
            let order = warm_demotion_order(peer_manager, available);
            for addr in order.into_iter().take(to_demote) {
                actions.push(GovernorAction::DemoteToCold(addr));
            }
        }
    }

    /// Compute the actions needed to bring peer counts toward targets.
    ///
    /// This is the main decision function, called periodically by the
    /// connection manager. It evaluates target-driven promotions/demotions
    /// first, then three independent churn timers, then peer discovery.
    ///
    /// Backwards-compatible wrapper that calls [`compute_actions_with_blp`]
    /// with an empty big-ledger set and no active-fetch-peer exclusion.
    /// Existing callers (and unit tests) that don't track BLPs separately
    /// can keep using this entry point.
    pub fn compute_actions(
        &mut self,
        peer_manager: &PeerManager,
        local_root_groups: &[LocalRootGroupTarget],
    ) -> Vec<GovernorAction> {
        let empty: HashSet<SocketAddr> = HashSet::new();
        self.compute_actions_with_blp(
            peer_manager,
            local_root_groups,
            &empty,
            &empty,
            None,
            &empty,
        )
    }

    /// Like [`compute_actions`] but with explicit knowledge of which peers
    /// are Big Ledger Peers (BLPs) — top-90%-stake pools per
    /// `dugite_node::ledger_peers::accumulate_big_ledger_stake`. The governor enforces
    /// `target_warm_big_ledger` / `target_hot_big_ledger` minimums against
    /// this set after local-root targets and before aggregate targets.
    ///
    /// BLP minimums apply IN ADDITION to aggregate targets. A peer that's
    /// both a BLP and a local-root member is handled by the local-root pass
    /// first (highest priority), then the BLP pass tops up if needed.
    ///
    /// `fresh_inbound` is the set of inbound-duplex peers that have been
    /// connected for less than `inboundMaturePeerDelay = 15 min` (Haskell's
    /// `InboundGovernor.inboundMaturePeerDelay`).  These peers stay in the
    /// Warm state but are EXCLUDED from `Warm→Hot` promotion candidates and
    /// from BLP / non-BLP hot fill paths.  Issue #703 fix B.  Without this,
    /// every inbound connect that completes handshake is immediately
    /// promoted to Hot, exceeding `target_hot` and triggering
    /// `aboveTargetOther` demotions that drove the at-tip OOM.
    ///
    /// `active_fetch_peer` is the `SocketAddr` of the peer currently holding
    /// the BlockFetch slot (i.e. actively downloading blocks), or `None`.
    /// When set, that peer is EXCLUDED from the `aboveTargetOther`
    /// hot→warm demotion candidates regardless of score. This prevents the
    /// governor from killing a mid-download fetch every ~5 s when the hot
    /// count temporarily exceeds `target_hot` after a post-restart connect
    /// burst.  The peer is still subject to `aboveTargetLocal`, BLP-aggregate,
    /// and hot-churn demotion paths — those are lower-frequency and either
    /// topology-mandatory or long-interval (55 min churn); only the
    /// high-frequency `aboveTargetOther` path that fires every 2-second
    /// governor tick is guarded.
    ///
    /// `untrusted_established` is the set of OUTBOUND warm/hot peers that
    /// are NOT in the [`Self::sync_trusted_only`] trusted set (computed by
    /// the node via `NodePeerManager::untrusted_established_outbound()`,
    /// which has the connection-direction visibility this crate lacks).
    /// While the trusted-only clamp is active, every peer in this set is
    /// demoted straight to Cold every tick — see the "self-healing demotion"
    /// block below (#920). This is the retroactive counterpart to the
    /// promotion-only clamps above: a peer established during a CaughtUp
    /// period that later regresses is already Warm/Hot and would otherwise
    /// never be touched by the promotion-side gates alone.
    pub fn compute_actions_with_blp(
        &mut self,
        peer_manager: &PeerManager,
        local_root_groups: &[LocalRootGroupTarget],
        big_ledger_peers: &HashSet<SocketAddr>,
        fresh_inbound: &HashSet<SocketAddr>,
        active_fetch_peer: Option<SocketAddr>,
        untrusted_established: &HashSet<SocketAddr>,
    ) -> Vec<GovernorAction> {
        self.compute_actions_with_blp_at(
            Instant::now(),
            peer_manager,
            local_root_groups,
            big_ledger_peers,
            fresh_inbound,
            active_fetch_peer,
            untrusted_established,
        )
    }

    /// [`Self::compute_actions_with_blp`] at the time `now`: every churn
    /// timer and cooldown is read against `now`, so a test can run the
    /// governor on a simulated clock.
    #[allow(clippy::too_many_arguments)]
    pub fn compute_actions_with_blp_at(
        &mut self,
        now: Instant,
        peer_manager: &PeerManager,
        local_root_groups: &[LocalRootGroupTarget],
        big_ledger_peers: &HashSet<SocketAddr>,
        fresh_inbound: &HashSet<SocketAddr>,
        active_fetch_peer: Option<SocketAddr>,
        untrusted_established: &HashSet<SocketAddr>,
    ) -> Vec<GovernorAction> {
        use rand::seq::IndexedRandom;

        let mut actions = Vec::new();

        // ── Local root membership ───────────────────────────────────────
        // Computed once and used by every belowTargetOther/aboveTarget
        // path below so local root peers are excluded from aggregate
        // promotion AND demotion — they are managed exclusively by the
        // per-group belowTargetLocal/aboveTargetLocal paths. Matches
        // Haskell's `Set.\\ LocalRootPeers.keysSet` exclusion.
        let local_root_members: HashSet<SocketAddr> = local_root_groups
            .iter()
            .flat_map(|g| g.members.iter().copied())
            .collect();

        // Big ledger peers are disjoint from local roots (ouroboros-network
        // 2.1.1.0 `Governor/Types.hs` L1444-1445 asserts it; `Monitor.hs`
        // L83-86 and L382-389 restore it when local roots change). The node
        // keeps its set disjoint on insertion; here no local root is treated
        // as a big ledger peer either, so none is demoted, forgotten or
        // counted towards the big-ledger-peer targets as one.
        let big_ledger_peers: &HashSet<SocketAddr> = &big_ledger_peers
            .difference(&local_root_members)
            .copied()
            .collect();

        // ── Post-demote cooldown GC ─────────────────────────────────────
        // Mirror Haskell's `minActivateTime` housekeeping: drop expired
        // entries so the cooldown map cannot grow unbounded.
        // Local root peers are NEVER excluded by cooldown — they are
        // managed by the per-group path and must always be reconnected.
        self.recently_demoted
            .retain(|addr, expiry| now < *expiry && !local_root_members.contains(addr));

        // The ordinary (aggregate) targets count peers that are not big
        // ledger peers: ouroboros-network 2.1.1.0 `Governor/Types.hs`
        // `peerSelectionStateToView` builds `viewKnownPeers`,
        // `viewEstablishedPeers` and `viewActivePeers` from the known,
        // established and active sets minus the big ledger peers, and the
        // big ledger peers have their own targets and rules.
        let non_big = |state: PeerState| {
            peer_manager.count_by_state(state)
                - big_ledger_peers
                    .iter()
                    .filter(|a| peer_manager.get_peer(a).is_some_and(|p| p.state == state))
                    .count()
        };
        let warm_count = non_big(PeerState::Warm);
        let hot_count = non_big(PeerState::Hot);
        let cold_count = non_big(PeerState::Cold);

        // `EstablishedPeers.availableToActivate`: warm peers that are not
        // waiting out a re-promotion delay, nor still stopping.
        let not_activatable: HashSet<SocketAddr> = peer_manager
            .peers_in_state(PeerState::Warm)
            .into_iter()
            .filter(|a| {
                peer_manager
                    .get_peer(a)
                    .is_some_and(|p| !p.can_activate(now))
            })
            .collect();

        // ── Per-group local root promotions (belowTargetLocal) ─────────
        // Each local root group is checked independently against its own
        // warm and hot valency targets, matching Haskell's belowTargetLocal.
        // This runs BEFORE aggregate targets so local root deficiencies are
        // addressed with highest priority — a block producer's relays must
        // always be reconnected immediately.
        let mut already_promoted: HashSet<SocketAddr> = HashSet::new();
        // Compute eligible-to-connect set once (expensive — allocates and filters).
        let eligible_to_connect: HashSet<SocketAddr> = if local_root_groups.is_empty() {
            HashSet::new()
        } else {
            peer_manager
                .peers_eligible_to_connect()
                .into_iter()
                .collect()
        };

        for group in local_root_groups {
            // Count members that are warm or hot (established).
            let warm_or_hot_count = group
                .members
                .iter()
                .filter(|addr| {
                    peer_manager
                        .get_peer(addr)
                        .map(|p| p.state == PeerState::Warm || p.state == PeerState::Hot)
                        .unwrap_or(false)
                })
                .count();

            // Promote cold → warm if below warm_valency.
            if warm_or_hot_count < group.warm_valency {
                let needed = group.warm_valency - warm_or_hot_count;
                let mut promoted = 0;
                for addr in &cold_promotion_order(group.members.iter().copied().collect()) {
                    if promoted >= needed {
                        break;
                    }
                    if already_promoted.contains(addr) {
                        continue;
                    }
                    // Skip peers whose cold→warm promotion is already in flight.
                    if self.in_progress_promote_cold.contains(addr) || self.is_restricted(addr) {
                        continue;
                    }
                    if eligible_to_connect.contains(addr) {
                        actions.push(GovernorAction::PromoteToWarm(*addr));
                        self.in_progress_promote_cold.insert(*addr);
                        already_promoted.insert(*addr);
                        promoted += 1;
                    }
                }
            }

            // Count members that are hot.
            let hot_member_count = group
                .members
                .iter()
                .filter(|addr| {
                    peer_manager
                        .get_peer(addr)
                        .map(|p| p.state == PeerState::Hot)
                        .unwrap_or(false)
                })
                .count();

            // Promote warm → hot if below hot_valency.
            if hot_member_count < group.hot_valency {
                let needed = group.hot_valency - hot_member_count;
                let mut promoted = 0;
                for addr in
                    &warm_promotion_order(peer_manager, group.members.iter().copied().collect())
                {
                    if promoted >= needed {
                        break;
                    }
                    if already_promoted.contains(addr) {
                        continue;
                    }
                    // Skip peers whose warm→hot promotion is already in flight.
                    if self.in_progress_promote_warm.contains(addr) || self.is_restricted(addr) {
                        continue;
                    }
                    if let Some(peer) = peer_manager.get_peer(addr) {
                        if peer.state == PeerState::Warm && peer.can_activate(now) {
                            actions.push(GovernorAction::PromoteToHot(*addr));
                            self.in_progress_promote_warm.insert(*addr);
                            already_promoted.insert(*addr);
                            promoted += 1;
                        }
                    }
                }
            }
        }

        // ── Big-ledger peer targets (belowTargetBigLedger) ─────────────────
        //
        // Enforce minimums on connections to Big Ledger Peers (BLPs — the
        // top-90%-stake pools per `dugite_node::ledger_peers::accumulate_big_ledger_stake`). These
        // run AFTER local-root targets but BEFORE aggregate targets so that
        // BLP minimums are honoured even when the aggregate hot/warm count
        // is at its limit; they then count toward the aggregate too.
        //
        // Matches Haskell's `belowTarget` for big ledger peers in
        // `Ouroboros.Network.PeerSelection.Governor.{Established,Active}Peers`.
        if !big_ledger_peers.is_empty() {
            // BLP warm target: ensure at least target_warm_big_ledger BLPs
            // are warm or hot.
            let blp_warm_or_hot = big_ledger_peers
                .iter()
                .filter(|addr| {
                    peer_manager
                        .get_peer(addr)
                        .map(|p| p.state == PeerState::Warm || p.state == PeerState::Hot)
                        .unwrap_or(false)
                })
                .count();
            if blp_warm_or_hot < self.config.targets.target_warm_big_ledger {
                let needed = self.config.targets.target_warm_big_ledger - blp_warm_or_hot;
                let mut promoted = 0usize;
                let eligible_blps: Vec<SocketAddr> = peer_manager
                    .peers_eligible_to_connect()
                    .into_iter()
                    .filter(|a| big_ledger_peers.contains(a))
                    .collect();
                for addr in cold_promotion_order(eligible_blps) {
                    if promoted >= needed {
                        break;
                    }
                    if already_promoted.contains(&addr) {
                        continue;
                    }
                    if self.in_progress_promote_cold.contains(&addr) || self.is_restricted(&addr) {
                        continue;
                    }
                    // Skip peers in post-demote cooldown — see #671.
                    if self.in_cooldown(&addr, now) {
                        continue;
                    }
                    actions.push(GovernorAction::PromoteToWarm(addr));
                    self.in_progress_promote_cold.insert(addr);
                    already_promoted.insert(addr);
                    promoted += 1;
                }
            }

            // BLP hot target: ensure at least target_hot_big_ledger BLPs
            // are hot.
            //
            // Per Haskell's `belowTargetBigLedgerPeers` in
            // `Governor.ActivePeers.hs`: the predicate is purely
            // `numActiveBigLedgerPeers < targetNumberOfActiveBigLedgerPeers`
            // — there is NO check against the aggregate
            // `targetNumberOfActivePeers`. BLPs can be promoted above
            // the aggregate cap; `aboveTargetOther` then demotes
            // non-BLPs to bring the aggregate back down. This is the
            // correct semantic, and combined with the per-peer
            // post-demote cooldown added in this same fix (#671), the
            // demoted non-BLPs land in Cold with a cooldown applied,
            // which prevents the previously-observed 4-second flap
            // loop after the #516 single-use-channel TCP close.
            //
            // See:
            // https://github.com/IntersectMBO/ouroboros-network/blob/main/ouroboros-network/lib/Ouroboros/Network/PeerSelection/Governor/ActivePeers.hs#L143-L165
            let blp_hot = big_ledger_peers
                .iter()
                .filter(|addr| {
                    peer_manager
                        .get_peer(addr)
                        .map(|p| p.state == PeerState::Hot)
                        .unwrap_or(false)
                })
                .count();
            if blp_hot < self.config.targets.target_hot_big_ledger {
                let needed = self.config.targets.target_hot_big_ledger - blp_hot;
                let mut promoted = 0usize;
                let warm_blps: Vec<SocketAddr> = peer_manager
                    .peers_in_state(PeerState::Warm)
                    .into_iter()
                    .filter(|a| big_ledger_peers.contains(a) && !not_activatable.contains(a))
                    .collect();
                for addr in warm_promotion_order(peer_manager, warm_blps) {
                    if promoted >= needed {
                        break;
                    }
                    if already_promoted.contains(&addr) {
                        continue;
                    }
                    if self.in_progress_promote_warm.contains(&addr) || self.is_restricted(&addr) {
                        continue;
                    }
                    // Skip peers in post-demote cooldown — see #671.
                    if self.in_cooldown(&addr, now) {
                        continue;
                    }
                    // Skip immature inbound peers — must complete the
                    // 15-min `inboundMaturePeerDelay` before promotion.  #703 fix B.
                    if fresh_inbound.contains(&addr) {
                        continue;
                    }
                    actions.push(GovernorAction::PromoteToHot(addr));
                    self.in_progress_promote_warm.insert(addr);
                    already_promoted.insert(addr);
                    promoted += 1;
                }
            }
        }

        // ── Target-driven promotions/demotions ──────────────────────────

        // Promote cold → warm if below target (belowTargetOther cold→warm).
        // Only select peers whose exponential backoff window has elapsed
        // (matches Haskell `availableToConnect` filtered by `nextConnectTimes`).
        // Skip peers already promoted by per-group local root logic above.
        // Skip local root members — they are managed exclusively by
        // belowTargetLocal above.
        // `EstablishedPeers.belowTargetOther`: `target - numEstablishedPeers
        // - numConnectInProgress`, both counted without big ledger peers.
        let connects_in_progress = self
            .in_progress_promote_cold
            .iter()
            .filter(|a| !big_ledger_peers.contains(a))
            .count();
        if warm_count + hot_count + connects_in_progress < self.config.targets.target_warm {
            let needed =
                self.config.targets.target_warm - (warm_count + hot_count + connects_in_progress);
            let cold_peers = cold_promotion_order(peer_manager.peers_eligible_to_connect());
            let mut promoted = 0;
            for &addr in &cold_peers {
                if promoted >= needed {
                    break;
                }
                if already_promoted.contains(&addr) {
                    continue;
                }
                // Skip peers with an in-flight cold→warm promotion.
                if self.in_progress_promote_cold.contains(&addr) {
                    continue;
                }
                // Exclude local root members from aggregate promotion.
                if local_root_members.contains(&addr) {
                    continue;
                }
                // Big ledger peers are promoted by their own rule only
                // (`EstablishedPeers.belowTargetOther` draws from
                // `availableToConnect` minus the big ledger peers).
                if big_ledger_peers.contains(&addr) {
                    continue;
                }
                // Skip peers in post-demote cooldown — see #671. This is
                // the primary anti-flap site: after a demote, the #516
                // single-use-channel workaround forces the peer to Cold,
                // and without this guard the very next governor tick
                // would re-spawn a TCP reconnect and resume the cycle.
                if self.in_cooldown(&addr, now) {
                    continue;
                }
                // Trusted-only clamp during genesis sync (Haskell
                // `requiresBootstrapPeers`) — never ESTABLISH an untrusted
                // peer while the HAA closure must hold.
                if self.is_restricted(&addr) {
                    continue;
                }
                actions.push(GovernorAction::PromoteToWarm(addr));
                self.in_progress_promote_cold.insert(addr);
                already_promoted.insert(addr);
                promoted += 1;
            }
        }

        // Promote warm → hot if below target (belowTargetOther warm→hot).
        // Skip peers already promoted by per-group local root logic above.
        // Skip local root members — handled exclusively by belowTargetLocal.
        // `ActivePeers.belowTargetOther`: `numActivePeers +
        // numPromoteInProgress < target`, both without big ledger peers.
        let activations_in_progress = self
            .in_progress_promote_warm
            .iter()
            .filter(|a| !big_ledger_peers.contains(a))
            .count();
        if hot_count + activations_in_progress < self.config.targets.target_hot {
            let needed = self.config.targets.target_hot - (hot_count + activations_in_progress);
            let warm_peers =
                warm_promotion_order(peer_manager, peer_manager.peers_in_state(PeerState::Warm));
            let mut promoted = 0;
            for &addr in &warm_peers {
                if promoted >= needed {
                    break;
                }
                if not_activatable.contains(&addr) {
                    continue;
                }
                if already_promoted.contains(&addr) {
                    continue;
                }
                // Skip peers with an in-flight warm→hot promotion.
                if self.in_progress_promote_warm.contains(&addr) {
                    continue;
                }
                // Exclude local root members from aggregate promotion.
                if local_root_members.contains(&addr) {
                    continue;
                }
                // Big ledger peers are activated by their own rule only
                // (`ActivePeers.belowTargetOther` excludes them).
                if big_ledger_peers.contains(&addr) {
                    continue;
                }
                // Skip peers in post-demote cooldown — see #671.
                if self.in_cooldown(&addr, now) {
                    continue;
                }
                // Skip immature inbound peers — must complete the
                // 15-min `inboundMaturePeerDelay` before promotion.  #703 fix B.
                if fresh_inbound.contains(&addr) {
                    continue;
                }
                // Trusted-only clamp during genesis sync (Haskell
                // `requiresBootstrapPeers`) — an untrusted peer that is
                // already Warm (established before a GSM regression) must
                // not be activated while the clamp holds.
                if self.is_restricted(&addr) {
                    continue;
                }
                actions.push(GovernorAction::PromoteToHot(addr));
                self.in_progress_promote_warm.insert(addr);
                already_promoted.insert(addr);
                promoted += 1;
            }
        }

        // ── Trusted-only clamp: demote already-established untrusted
        // peers (self-healing, #920) ────────────────────────────────────
        //
        // The promotion-side clamps above only stop the governor from
        // ESTABLISHING a new untrusted peer. They cannot fix a peer that
        // was already Warm/Hot before the clamp activated — e.g. one
        // established during a CaughtUp period that later regresses to
        // Syncing/PreSyncing. Haskell's `Governor.Monitor` handles this by
        // actively demoting non-trusted peers the instant
        // `requiresBootstrapPeers` starts returning true (the ledger
        // judgement flips to TooOld): this block mirrors that.
        //
        // `untrusted_established` is precomputed by the node (direction
        // visibility lives there, not in this crate) as exactly the HAA
        // clause-(b) failure set — see
        // `NodePeerManager::untrusted_established_outbound()`. Every tick
        // the clamp is active, every entry is demoted straight to Cold: a
        // Hot peer skips the Hot→Warm step other demotion paths use,
        // because it must not remain established at all while the clamp
        // holds.
        //
        // No cooldown is recorded (unlike every other demotion path in
        // this function) — this is a planned policy teardown, not a
        // connection failure, and the peer must be immediately
        // re-promotable the instant the clamp lifts. There is also no
        // `active_fetch_peer` exclusion: an untrusted peer holding the
        // BlockFetch slot is precisely what must be torn down.
        let mut trusted_clamp_demoted: HashSet<SocketAddr> = HashSet::new();
        let mut trusted_clamp_demoted_hot = 0usize;
        if self.sync_trusted_only.is_some() {
            for &addr in untrusted_established {
                actions.push(GovernorAction::DemoteToCold(addr));
                trusted_clamp_demoted.insert(addr);
                if !big_ledger_peers.contains(&addr)
                    && peer_manager
                        .get_peer(&addr)
                        .is_some_and(|p| p.state == PeerState::Hot)
                {
                    trusted_clamp_demoted_hot += 1;
                }
            }
        }

        // Demote hot → warm if above target.
        // Local root members are excluded — they must never be demoted by
        // aggregate targets, matching Haskell's `Set.\\ LocalRootPeers.keysSet`.
        // The others go in the order of `hot_demotion_order`.
        //
        // Uses the EFFECTIVE hot count, which includes any warm→hot
        // promotions queued earlier in the same tick (BLP path, etc.).
        // This mirrors Haskell's `numActivePeers + numPromoteInProgressPeers`
        // accounting in `Governor.ActivePeers.hs` — without it, aggregate
        // demotions are delayed by one tick after a BLP swap, leaving the
        // cluster temporarily above target. The combined effect is the
        // atomic-swap behaviour the Haskell reference exhibits.
        let in_progress_warm_to_hot = self
            .in_progress_promote_warm
            .iter()
            .filter(|a| !big_ledger_peers.contains(a))
            .count();
        // Subtract peers the trusted-only clamp sweep above already demoted
        // to Cold this tick — `peer_manager` is a read-only snapshot from
        // before this tick's actions were computed, so `hot_count` still
        // counts them. Without this adjustment an active clamp inflates the
        // apparent excess and can needlessly demote a trusted peer too.
        let effective_hot_count =
            (hot_count + in_progress_warm_to_hot).saturating_sub(trusted_clamp_demoted_hot);
        if effective_hot_count > self.config.targets.target_hot {
            let excess = effective_hot_count - self.config.targets.target_hot;
            // Candidates: already-Hot peers (not local root, not BLP — BLP
            // demotion is handled by aboveTargetBigLedgerPeers below).
            // Excluding BLPs from the non-BLP demote path mirrors Haskell's
            // `aboveTargetOther` which uses `activeNonBig`.
            //
            // Fetch-floor fix: also exclude the peer that is currently the
            // active BlockFetch downloader.  Without this exclusion the governor
            // fires every ~2 s, kills the in-progress fetch, and collapses
            // sustained throughput to ~5-10 blk/s (1 range every 5 s instead
            // of sustained back-to-back batches).  The exclusion only protects
            // the peer for the duration of a single download; as soon as it
            // releases the slot (after each batch) another peer may claim it and
            // receive the same protection on the next tick.
            //
            // #909: the identity exclusion alone leaves a gap — the slot is
            // released BETWEEN batches. While syncing, `hot_demotion_order` goes by
            // fetchyness bytes, so the downloader is last then as well.
            let available: Vec<SocketAddr> = peer_manager
                .peers_in_state(PeerState::Hot)
                .into_iter()
                .filter(|addr| {
                    if local_root_members.contains(addr) {
                        return false;
                    }
                    if big_ledger_peers.contains(addr) {
                        return false;
                    }
                    // Never demote the peer currently holding the BlockFetch slot —
                    // killing a mid-download fetch resets throughput to near zero
                    // until another peer claims the slot after its 10ms poll tick.
                    if active_fetch_peer == Some(*addr) {
                        return false;
                    }
                    // Already scheduled for a straight-to-Cold demotion by
                    // the trusted-only clamp sweep above (#920) — do not
                    // also demote it Hot→Warm here.
                    !trusted_clamp_demoted.contains(addr)
                })
                .collect();
            let order = hot_demotion_order(peer_manager, self.bulk_sync_mode, available);
            for (addr, score) in order.into_iter().take(excess) {
                self.log_hot_demotion("active target", addr, score, active_fetch_peer);
                actions.push(GovernorAction::DemoteToWarm(addr));
                // Record cooldown so the demoted peer is not immediately
                // re-promoted on the next governor tick (#671).
                self.record_demote(addr, now);
            }
        }

        // ── Big ledger peers above their active and established targets ──
        self.demote_big_ledger_peers_above_target(
            peer_manager,
            active_fetch_peer,
            big_ledger_peers,
            &local_root_members,
            &trusted_clamp_demoted,
            now,
            &mut actions,
        );

        // ── aboveTargetLocal hot→warm for local root groups ────────────
        // When a local root group has MORE hot members than its hotValency,
        // the excess must be demoted. This is the ONLY path that can demote
        // topology (local root) peers — all other demotion paths exclude them.
        // Matches Haskell's `aboveTargetLocal` in `ActivePeers.hs`.
        //
        // Which ones: `hot_demotion_order`, as for every other hot peer.
        {
            for group in local_root_groups {
                let hot_members: Vec<SocketAddr> = group
                    .members
                    .iter()
                    .copied()
                    .filter(|addr| {
                        peer_manager
                            .get_peer(addr)
                            .is_some_and(|info| info.state == PeerState::Hot)
                    })
                    .collect();
                if hot_members.len() > group.hot_valency {
                    let excess = hot_members.len() - group.hot_valency;
                    let order = hot_demotion_order(peer_manager, self.bulk_sync_mode, hot_members);
                    for (addr, score) in order.into_iter().take(excess) {
                        self.log_hot_demotion("local root target", addr, score, active_fetch_peer);
                        actions.push(GovernorAction::DemoteToWarm(addr));
                        // NOTE: local root demotions intentionally do NOT
                        // record a cooldown — the per-group belowTargetLocal
                        // path must reconnect them immediately on the next
                        // tick to honour the topology's hot_valency target.
                        // Stale entries are cleared by the GC at the top of
                        // this function.
                    }
                }
            }
        }

        // The peers no churn below touches: big ledger peers have their own
        // targets, and local roots are managed per group. Membership decides,
        // not the source a peer was first learnt from.
        let not_churned: HashSet<SocketAddr> = big_ledger_peers
            .union(&local_root_members)
            .copied()
            .collect();

        // ── Hot churn ───────────────────────────────────────────────────
        // Periodically rotate one hot peer to keep the active set fresh.
        // `hot_demotion_order` and `warm_promotion_order` say which.
        // The cadence is faster while bulk-syncing (catch-up) than when caught
        // up, mirroring Haskell's BulkSync vs Deadline churn intervals.
        if now.saturating_duration_since(self.last_hot_churn) >= self.effective_hot_churn_interval()
            && hot_count > 1
        {
            // #909: the holder of the fetch slot is excluded, as in
            // `aboveTargetOther` above: at the bulk-sync cadence the rotation
            // would otherwise take out the live downloader.
            //
            // Also exclude peers the trusted-only clamp sweep already
            // demoted straight to Cold this tick (#920) — a redundant
            // `DemoteToWarm` for an already-gone connection is harmless
            // (it reconciles via `NotConnected`) but noisy, and the churn
            // slot is better spent rotating a peer that will still be
            // established next tick.
            // Big ledger peers are not churned by the ordinary churn: its
            // active target counts no big ledger peer, and cardano-node
            // churns them by lowering their own target
            // (cardano-diffusion 1.4.1.0 `Churn.hs` L417-428
            // `decreaseActiveBigLedgerPeers`).
            // Local roots are never churned: every Haskell demotion that
            // serves an aggregate target removes `LocalRootPeers.keysSet`
            // from its candidates ("For the moment we say we cannot demote
            // local root peers", ouroboros-network 2.1.1.0
            // `Governor/ActivePeers.hs` L714-721, L917-923).
            let fetch_exclusion: HashSet<SocketAddr> = active_fetch_peer
                .into_iter()
                .chain(local_root_members.iter().copied())
                .chain(trusted_clamp_demoted.iter().copied())
                .chain(big_ledger_peers.iter().copied())
                .collect();
            if let Some((churn_out, score)) =
                select_worst_hot(peer_manager, self.bulk_sync_mode, &fetch_exclusion)
            {
                self.log_hot_demotion("churn", churn_out, score, active_fetch_peer);
                actions.push(GovernorAction::DemoteToWarm(churn_out));
                self.record_demote(churn_out, now);
            }
            // Not one that is on its way already, in its cooldown (another one keeps
            // the churn productive) or a fresh inbound one (#703 fix B).
            let mut warm = peer_manager.peers_in_state(PeerState::Warm);
            warm.retain(|addr| {
                !not_churned.contains(addr)
                    && !not_activatable.contains(addr)
                    && !self.in_progress_promote_warm.contains(addr)
                    && !trusted_clamp_demoted.contains(addr)
                    && !self.in_cooldown(addr, now)
                    && !fresh_inbound.contains(addr)
                    && !self.is_restricted(addr)
            });
            if let Some(churn_in) = warm_promotion_order(peer_manager, warm).first() {
                actions.push(GovernorAction::PromoteToHot(*churn_in));
            }
            self.last_hot_churn = now;
        }

        // ── Cold churn ──────────────────────────────────────────────────
        // Forget cold peers (`cold_forget_order`) when the pool exceeds 150% of
        // max_cold. Topology peers are never forgotten (root peers from config).
        if now.saturating_duration_since(self.last_cold_churn) >= self.config.cold_churn_interval {
            let threshold = self.config.targets.max_cold * 3 / 2;
            if cold_count > threshold {
                let excess = cold_count - self.config.targets.max_cold;
                // #879: exclude big-ledger peers from cold-churn eviction so an
                // adversary flooding the cold pool cannot evict freshly-discovered
                // top-stake peers (eclipse pressure).
                let to_forget = select_cold_to_forget(peer_manager, excess, &not_churned);
                for addr in to_forget {
                    actions.push(GovernorAction::ForgetPeer(addr));
                }
            }
            self.last_cold_churn = now;
        }

        // ── Warm churn ──────────────────────────────────────────────────
        // Rotate warm peers: demote one if above target (`warm_demotion_order`),
        // promote a cold one if below (`cold_promotion_order`).
        //
        // Note: warm-churn emits `DemoteToCold` (full disconnect), not
        // `DemoteToWarm`. This is the warm-pool turnover path, not the
        // hot-flap path #671 addresses, so we do NOT record a cooldown.
        if now.saturating_duration_since(self.last_warm_churn) >= self.config.warm_churn_interval {
            // `inProgressDemoteWarm \\ bigLedgerPeersSet` (`aboveTargetOther`).
            let releasing = peer_manager
                .known_peers()
                .filter(|(a, p)| p.is_releasing() && !big_ledger_peers.contains(a))
                .count();
            if warm_count.saturating_sub(releasing) > self.config.targets.target_warm {
                let not_demoted: HashSet<SocketAddr> = not_activatable
                    .iter()
                    .copied()
                    .filter(|a| peer_manager.get_peer(a).is_some_and(|p| p.deactivating))
                    .chain(not_churned.iter().copied())
                    // `inProgressPromoteWarm` and `inProgressDemoteToCold`
                    // (`Governor/EstablishedPeers.hs` `aboveTargetOther`).
                    .chain(self.in_progress_promote_warm.iter().copied())
                    .chain(trusted_clamp_demoted.iter().copied())
                    .collect();
                if let Some(taken) = select_warm_to_demote(peer_manager, &not_demoted) {
                    actions.push(GovernorAction::DemoteToCold(taken));
                }
            }
            if warm_count < self.config.targets.target_warm {
                let mut cold = peer_manager.peers_eligible_to_connect();
                cold.retain(|addr| {
                    !not_churned.contains(addr)
                        && !self.in_progress_promote_cold.contains(addr)
                        && !self.in_cooldown(addr, now)
                        && !self.is_restricted(addr)
                });
                if let Some(taken) = cold_promotion_order(cold).first() {
                    actions.push(GovernorAction::PromoteToWarm(*taken));
                }
            }
            self.last_warm_churn = now;
        }

        // ── Peer discovery ──────────────────────────────────────────────
        // Request more peers via DNS/ledger and PeerSharing when cold pool is low.
        if cold_count < self.config.targets.max_cold / 2 {
            actions.push(GovernorAction::DiscoverMore);

            // PeerSharing active outreach: ask a random established peer that
            // shares for addresses (`availableForPeerShare`). The orchestrator
            // sends MsgShareRequest and adds routable responses to the cold set.
            // One is asked again only after a while (`setPeerShareTime`), and
            // one that dialled us only once it is no longer fresh.
            let mut sharing_peers = peer_manager.peers_with_peer_sharing(PeerState::Warm);
            sharing_peers.extend(peer_manager.peers_with_peer_sharing(PeerState::Hot));
            sharing_peers.retain(|addr| {
                // Nobody is asked while only trusted peers may be used
                // (`enableProgressMakingActions`).
                self.sync_trusted_only.is_none()
                    && !fresh_inbound.contains(addr)
                    && peer_manager
                        .get_peer(addr)
                        .is_some_and(|peer| peer.can_be_asked_for_peers(now))
            });
            if !sharing_peers.is_empty() {
                if let Some(&peer) = sharing_peers.choose(&mut rand::rng()) {
                    actions.push(GovernorAction::PeerShareRequest(peer));
                }
            }
        }

        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer::manager::PeerSource;
    use std::net::{IpAddr, Ipv4Addr};

    fn test_addr(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)), port)
    }

    #[test]
    fn promotes_cold_to_warm_when_below_target() {
        let mut pm = PeerManager::new();
        for i in 0..5u16 {
            pm.add_peer(test_addr(3000 + i), PeerSource::Dns);
        }

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 3,
                target_hot: 1,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);

        let actions = gov.compute_actions(&pm, &[]);
        let promote_warm_count = actions
            .iter()
            .filter(|a| matches!(a, GovernorAction::PromoteToWarm(_)))
            .count();
        assert_eq!(promote_warm_count, 3);
    }

    /// #703 fix B regression lock: warm peers in the fresh_inbound filter
    /// are NOT selected for Warm→Hot promotion even when hot_count is
    /// below target_hot.  Without this, every inbound-promoted-to-warm
    /// peer would immediately be re-promoted to hot, driving the at-tip
    /// OOM cycle.
    #[test]
    fn fresh_inbound_excluded_from_warm_to_hot() {
        let mut pm = PeerManager::new();
        for i in 0..3u16 {
            pm.add_peer(test_addr(3000 + i), PeerSource::Dns);
            pm.promote_to_warm(&test_addr(3000 + i));
        }
        // Mark all three peers as fresh inbound — none should be eligible.
        let mut fresh: HashSet<SocketAddr> = HashSet::new();
        for i in 0..3u16 {
            fresh.insert(test_addr(3000 + i));
        }

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 3,
                target_hot: 3,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);

        let actions =
            gov.compute_actions_with_blp(&pm, &[], &HashSet::new(), &fresh, None, &HashSet::new());
        let promote_hot_count = actions
            .iter()
            .filter(|a| matches!(a, GovernorAction::PromoteToHot(_)))
            .count();
        assert_eq!(
            promote_hot_count, 0,
            "fresh-inbound peers must not be promoted to hot"
        );
    }

    /// Once a peer matures out of the fresh-inbound set, the Warm→Hot
    /// promotion proceeds normally.
    #[test]
    fn matured_inbound_eligible_for_warm_to_hot() {
        let mut pm = PeerManager::new();
        for i in 0..3u16 {
            pm.add_peer(test_addr(3000 + i), PeerSource::Dns);
            pm.promote_to_warm(&test_addr(3000 + i));
        }
        // Empty fresh set = all peers matured.
        let fresh: HashSet<SocketAddr> = HashSet::new();

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 3,
                target_hot: 3,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);

        let actions =
            gov.compute_actions_with_blp(&pm, &[], &HashSet::new(), &fresh, None, &HashSet::new());
        let promote_hot_count = actions
            .iter()
            .filter(|a| matches!(a, GovernorAction::PromoteToHot(_)))
            .count();
        assert_eq!(promote_hot_count, 3);
    }

    /// Bulk-sync mode must select the faster bulk churn cadence; deadline mode
    /// the slower one. SIGHUP `update_churn_intervals` must update both.
    /// Mirrors Haskell's `defaultBulkChurnInterval` / `defaultDeadlineChurnInterval`.
    #[test]
    fn bulk_sync_mode_selects_bulk_churn_interval() {
        let config = GovernorConfig {
            hot_churn_interval: Duration::from_secs(3300),
            bulk_sync_churn_interval: Duration::from_secs(900),
            ..Default::default()
        };
        let mut gov = Governor::new(config);
        // Default = caught-up → deadline cadence.
        assert_eq!(
            gov.effective_hot_churn_interval(),
            Duration::from_secs(3300)
        );
        // Bulk-syncing → faster cadence.
        gov.set_bulk_sync_mode(true);
        assert_eq!(gov.effective_hot_churn_interval(), Duration::from_secs(900));
        // Back to caught-up.
        gov.set_bulk_sync_mode(false);
        assert_eq!(
            gov.effective_hot_churn_interval(),
            Duration::from_secs(3300)
        );
        // SIGHUP reload updates both cadences.
        gov.update_churn_intervals(Duration::from_secs(100), Duration::from_secs(50));
        assert_eq!(gov.effective_hot_churn_interval(), Duration::from_secs(100));
        gov.set_bulk_sync_mode(true);
        assert_eq!(gov.effective_hot_churn_interval(), Duration::from_secs(50));
    }

    /// #703 fix C: production defaults must match Haskell
    /// `defaultDeadlineTargets`.  This pins target_hot=20, target_warm=30,
    /// hot_churn_interval=3300s.
    #[test]
    fn peer_targets_haskell_defaults_pinned() {
        let t = PeerTargets::default();
        assert_eq!(t.target_hot, 20, "Haskell targetNumberOfActivePeers");
        assert_eq!(t.target_warm, 30, "Haskell targetNumberOfEstablishedPeers");
        assert_eq!(
            t.target_hot_big_ledger, 5,
            "Haskell targetNumberOfActiveBigLedgerPeers"
        );
        assert_eq!(t.max_cold, 150);

        let cfg = GovernorConfig::default();
        assert_eq!(
            cfg.hot_churn_interval,
            Duration::from_secs(3300),
            "Haskell defaultDeadlineChurnInterval (lower bound)"
        );
    }

    #[test]
    fn promotes_warm_to_hot_when_below_target() {
        let mut pm = PeerManager::new();
        for i in 0..5u16 {
            pm.add_peer(test_addr(3000 + i), PeerSource::Dns);
            pm.promote_to_warm(&test_addr(3000 + i));
        }

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 5,
                target_hot: 2,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);

        let actions = gov.compute_actions(&pm, &[]);
        let promote_hot_count = actions
            .iter()
            .filter(|a| matches!(a, GovernorAction::PromoteToHot(_)))
            .count();
        assert_eq!(promote_hot_count, 2);
    }

    #[test]
    fn discover_when_cold_pool_low() {
        let pm = PeerManager::new(); // empty = 0 cold peers

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 3,
                target_hot: 1,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);

        let actions = gov.compute_actions(&pm, &[]);
        assert!(actions.contains(&GovernorAction::DiscoverMore));
    }

    #[test]
    fn cold_churn_forgets_the_excess_but_no_topology_peer() {
        let mut pm = PeerManager::new();
        // Add 160 cold peers (> 150% of max_cold=50 → threshold=75).
        // Use Dns/Ledger sources so they're eligible for eviction.
        for i in 0..160u16 {
            let source = if i % 2 == 0 {
                PeerSource::Dns
            } else {
                PeerSource::Ledger
            };
            pm.add_peer(test_addr(3000 + i), source);
        }
        // Add one topology peer with the most failures — must not be forgotten.
        pm.add_peer(test_addr(2999), PeerSource::Topology);
        pm.get_peer_mut(&test_addr(2999)).unwrap().failure_count = 1_000;

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 10,
                target_hot: 5,
                max_cold: 50,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            // Trigger cold churn immediately.
            cold_churn_interval: Duration::ZERO,
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);
        let actions = gov.compute_actions(&pm, &[]);

        let forget_actions: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                GovernorAction::ForgetPeer(addr) => Some(*addr),
                _ => None,
            })
            .collect();

        // 161 cold peers, the topology peer among them, less max_cold.
        assert_eq!(forget_actions.len(), 111);
        assert!(!forget_actions.contains(&test_addr(2999)));
    }

    #[test]
    fn warm_churn_demotes_one_when_above_target() {
        let mut pm = PeerManager::new();
        // Create 15 warm peers (target_warm=10).
        for i in 0..15u16 {
            pm.add_peer(test_addr(3000 + i), PeerSource::Dns);
            pm.promote_to_warm(&test_addr(3000 + i));
        }

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 10,
                target_hot: 5,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            // Trigger warm churn immediately.
            warm_churn_interval: Duration::ZERO,
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);
        let actions = gov.compute_actions(&pm, &[]);

        let demote_cold: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                GovernorAction::DemoteToCold(addr) => Some(*addr),
                _ => None,
            })
            .collect();
        assert_eq!(demote_cold.len(), 1, "should demote exactly one warm peer");
    }

    #[test]
    fn warm_churn_promotes_a_cold_peer_when_below_target() {
        let mut pm = PeerManager::new();
        // 3 warm peers (below target_warm=10).
        for i in 0..3u16 {
            pm.add_peer(test_addr(3000 + i), PeerSource::Dns);
            pm.promote_to_warm(&test_addr(3000 + i));
        }
        // 20 cold peers available for promotion.
        for i in 10..30u16 {
            pm.add_peer(test_addr(3000 + i), PeerSource::Dns);
        }

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 10,
                target_hot: 5,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::ZERO,
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);
        let actions = gov.compute_actions(&pm, &[]);

        // Warm churn should emit at least one PromoteToWarm (from churn logic).
        // Note: the target-driven logic also emits promotions since warm+hot < target.
        let promote_warm_count = actions
            .iter()
            .filter(|a| matches!(a, GovernorAction::PromoteToWarm(_)))
            .count();
        // Target-driven: needs 10 - (3+0) = 7. Warm churn adds one more, and no
        // peer that is on its way already.
        assert_eq!(promote_warm_count, 8);
        let distinct: HashSet<String> = actions.iter().map(|a| format!("{a:?}")).collect();
        assert_eq!(distinct.len(), actions.len(), "{actions:?}");
    }

    #[test]
    fn peer_share_request_emitted_when_cold_low() {
        let mut pm = PeerManager::new();
        // One warm peer with peer_sharing=true, no cold peers.
        let warm_addr = test_addr(3001);
        pm.add_peer(warm_addr, PeerSource::Dns);
        pm.promote_to_warm(&warm_addr);
        pm.get_peer_mut(&warm_addr).unwrap().peer_sharing = true;

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 1,
                target_hot: 0,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);
        let actions = gov.compute_actions_with_blp_at(
            // Not before 300 s after the promotion.
            Instant::now() + Duration::from_secs(300),
            &pm,
            &[],
            &HashSet::new(),
            &HashSet::new(),
            None,
            &HashSet::new(),
        );

        assert!(
            actions
                .iter()
                .any(|a| matches!(a, GovernorAction::PeerShareRequest(_))),
            "should emit PeerShareRequest when cold pool is low and sharing peers exist"
        );
    }

    /// The peers asked for addresses in 50 decisions, 300 s after `pm` was
    /// made. The governor picks one of those it may ask at random.
    fn asked_for_peers(
        pm: &PeerManager,
        fresh_inbound: &HashSet<SocketAddr>,
        trusted: Option<HashSet<SocketAddr>>,
    ) -> HashSet<SocketAddr> {
        let mut gov = Governor::new(GovernorConfig {
            targets: PeerTargets {
                target_warm: 0,
                target_hot: 0,
                max_cold: 100,
                ..Default::default()
            },
            ..Default::default()
        });
        gov.set_sync_trusted_restriction(trusted);
        let now = Instant::now() + Duration::from_secs(300);
        let none = HashSet::new();
        (0..50)
            .flat_map(|_| {
                gov.compute_actions_with_blp_at(now, pm, &[], &none, fresh_inbound, None, &none)
            })
            .filter_map(|a| match a {
                GovernorAction::PeerShareRequest(addr) => Some(addr),
                _ => None,
            })
            .collect()
    }

    /// Every established peer that shares may be asked, a hot one too
    /// (`EstablishedPeers.availableForPeerShare`). One that dialled us may only
    /// after 15 minutes: until then cardano-node's governor does not know it
    /// (`inboundMaturePeerDelay`, ouroboros-network 2.1.1.0
    /// `InboundGovernor.hs` L85-86).
    #[test]
    fn hot_peers_are_asked_for_peers_and_fresh_inbound_ones_are_not() {
        let mut pm = PeerManager::new();
        let [warm, hot, fresh, cold] = [1, 2, 3, 4].map(test_addr);
        for addr in [warm, hot, fresh, cold] {
            pm.add_peer(addr, PeerSource::Dns);
            if addr != cold {
                pm.promote_to_warm(&addr);
            }
            pm.get_peer_mut(&addr).unwrap().peer_sharing = true;
        }
        pm.promote_to_hot(&hot);
        let asked = asked_for_peers(&pm, &HashSet::from([fresh]), None);
        assert_eq!(asked, HashSet::from([warm, hot]));
    }

    /// While the node may use trusted peers only, it asks nobody for more
    /// (`KnownPeers.belowTarget` is one of the `enableProgressMakingActions`,
    /// `not . requiresBootstrapPeers`).
    #[test]
    fn nobody_is_asked_for_peers_while_only_trusted_ones_may_be_used() {
        let mut pm = PeerManager::new();
        let trusted = test_addr(1);
        pm.add_peer(trusted, PeerSource::Dns);
        pm.promote_to_warm(&trusted);
        pm.get_peer_mut(&trusted).unwrap().peer_sharing = true;
        let only = Some(HashSet::from([trusted]));
        assert_eq!(asked_for_peers(&pm, &HashSet::new(), only), HashSet::new());
        let all = asked_for_peers(&pm, &HashSet::new(), None);
        assert_eq!(all, HashSet::from([trusted]));
    }

    #[test]
    fn peer_share_request_not_emitted_when_no_sharing_peers() {
        let mut pm = PeerManager::new();
        // Warm peer without peer_sharing.
        let warm_addr = test_addr(3001);
        pm.add_peer(warm_addr, PeerSource::Dns);
        pm.promote_to_warm(&warm_addr);
        // peer_sharing defaults to false

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 1,
                target_hot: 0,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);
        let actions = gov.compute_actions(&pm, &[]);

        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, GovernorAction::PeerShareRequest(_))),
            "should not emit PeerShareRequest when no sharing-capable peers"
        );
    }

    #[test]
    fn hot_churn_takes_the_peer_that_delivers_nothing_however_near_it_is() {
        let mut pm = PeerManager::new();
        for i in 0..3u16 {
            pm.add_peer(test_addr(3000 + i), PeerSource::Dns);
            pm.promote_to_warm(&test_addr(3000 + i));
            pm.promote_to_hot(&test_addr(3000 + i));
        }
        let (near, far) = (test_addr(3002), test_addr(3000));
        pm.get_peer_mut(&near).unwrap().update_latency(1.0);
        pm.get_peer_mut(&far).unwrap().update_latency(999.0);
        for (slot, addr) in [(1, far), (2, test_addr(3001))] {
            pm.metrics().header_delivered(addr, slot, Instant::now());
        }

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 10,
                target_hot: 5,
                max_cold: 100,
                ..Default::default()
            },
            // Trigger hot churn immediately.
            hot_churn_interval: Duration::ZERO,
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);
        let actions = gov.compute_actions(&pm, &[]);

        let demoted: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                GovernorAction::DemoteToWarm(addr) => Some(*addr),
                _ => None,
            })
            .collect();
        assert_eq!(demoted, [near]);
    }

    /// Churn and local roots, whatever source the peer was first learnt from:
    /// a local root is never rotated out of hot or warm, never forgotten, and
    /// never rotated in past its group's hot valency.
    #[test]
    fn churn_leaves_every_local_root_alone() {
        let mut pm = PeerManager::new();
        let hot_root = test_addr(4000);
        let warm_root = test_addr(4001);
        let cold_root = test_addr(4002);
        let other = test_addr(5000);
        for addr in [hot_root, warm_root, cold_root] {
            pm.add_peer(addr, PeerSource::Dns);
        }
        pm.add_peer(other, PeerSource::Topology);
        for addr in [hot_root, warm_root, other] {
            pm.promote_to_warm(&addr);
        }
        for addr in [hot_root, other] {
            pm.promote_to_hot(&addr);
        }
        let mut gov = Governor::new(GovernorConfig {
            targets: PeerTargets {
                target_warm: 0,
                target_hot: 5,
                max_cold: 0,
                ..Default::default()
            },
            hot_churn_interval: Duration::ZERO,
            bulk_sync_churn_interval: Duration::ZERO,
            cold_churn_interval: Duration::ZERO,
            warm_churn_interval: Duration::ZERO,
            demote_cooldown: Duration::from_secs(300),
        });
        let group = LocalRootGroupTarget {
            members: [hot_root, warm_root, cold_root].into(),
            warm_valency: 2,
            hot_valency: 1,
        };
        for bulk in [false, true] {
            gov.set_bulk_sync_mode(bulk);
            let actions = gov.compute_actions(&pm, std::slice::from_ref(&group));
            let on_roots: Vec<_> = actions
                .iter()
                .filter(|a| {
                    matches!(a,
                        GovernorAction::PromoteToHot(p)
                        | GovernorAction::DemoteToWarm(p)
                        | GovernorAction::DemoteToCold(p)
                        | GovernorAction::ForgetPeer(p) if group.members.contains(p))
                })
                .collect();
            assert!(on_roots.is_empty(), "bulk={bulk}: {on_roots:?}");
        }
    }

    #[test]
    fn local_root_peers_never_demoted_from_hot() {
        let mut pm = PeerManager::new();
        // 3 hot topology peers (local root members) + 2 hot ledger peers.
        // Target hot = 2.
        let local_root_addrs: Vec<_> = (0..3u16).map(|i| test_addr(4000 + i)).collect();
        for &addr in &local_root_addrs {
            pm.add_peer(addr, PeerSource::Topology);
            pm.promote_to_warm(&addr);
            pm.promote_to_hot(&addr);
        }
        for i in 0..2u16 {
            pm.add_peer(test_addr(5000 + i), PeerSource::Ledger);
            pm.promote_to_warm(&test_addr(5000 + i));
            pm.promote_to_hot(&test_addr(5000 + i));
        }

        // Register the topology peers as a local root group so they're protected.
        let local_root_group = LocalRootGroupTarget {
            members: local_root_addrs.iter().copied().collect(),
            warm_valency: 3,
            hot_valency: 3,
        };

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 10,
                target_hot: 2,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);
        let actions = gov.compute_actions(&pm, &[local_root_group]);

        let demoted: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                GovernorAction::DemoteToWarm(addr) => Some(*addr),
                _ => None,
            })
            .collect();
        // Local root members must never be demoted by aggregate targets.
        for addr in &demoted {
            assert!(
                !local_root_addrs.contains(addr),
                "local root peer should never be demoted by aggregate targets"
            );
        }
        // The 2 ledger peers should be demoted (5 hot, target 2, 3 protected).
        assert_eq!(demoted.len(), 2, "both ledger peers should be demoted");
    }

    #[test]
    fn non_local_root_topology_peers_can_be_demoted_from_hot() {
        let mut pm = PeerManager::new();
        // 2 hot topology peers (NOT local root members) + target hot = 1.
        // These are e.g. bootstrap or public root peers.
        for i in 0..2u16 {
            pm.add_peer(test_addr(4000 + i), PeerSource::Topology);
            pm.promote_to_warm(&test_addr(4000 + i));
            pm.promote_to_hot(&test_addr(4000 + i));
        }

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 10,
                target_hot: 1,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);
        // No local root groups — these topology peers are bootstrap/public root.
        let actions = gov.compute_actions(&pm, &[]);

        let demoted: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                GovernorAction::DemoteToWarm(addr) => Some(*addr),
                _ => None,
            })
            .collect();
        // Non-local-root topology peers CAN be demoted by aggregate targets.
        assert_eq!(demoted.len(), 1, "one excess hot peer should be demoted");
    }

    #[test]
    fn topology_peers_never_demoted_from_warm() {
        let mut pm = PeerManager::new();
        for i in 0..5u16 {
            pm.add_peer(test_addr(4000 + i), PeerSource::Topology);
            pm.promote_to_warm(&test_addr(4000 + i));
        }
        for i in 0..10u16 {
            pm.add_peer(test_addr(5000 + i), PeerSource::Ledger);
            pm.promote_to_warm(&test_addr(5000 + i));
        }

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 5,
                target_hot: 0,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::ZERO,
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);
        let actions = gov.compute_actions(&pm, &[]);

        let demoted: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                GovernorAction::DemoteToCold(addr) => Some(*addr),
                _ => None,
            })
            .collect();
        for addr in &demoted {
            let peer = pm.get_peer(addr).unwrap();
            assert_ne!(
                peer.source,
                PeerSource::Topology,
                "topology peer should never be demoted to cold"
            );
        }
    }

    #[test]
    fn below_target_local_promotes_deficient_group() {
        let mut pm = PeerManager::new();
        // Group A: 3 cold peers, warm_valency=2 → needs 2 promotions.
        let group_a_addrs: Vec<SocketAddr> = (0..3u16).map(|i| test_addr(4000 + i)).collect();
        for &addr in &group_a_addrs {
            pm.add_peer(addr, PeerSource::Topology);
        }
        let group_a = LocalRootGroupTarget {
            members: group_a_addrs.iter().copied().collect(),
            warm_valency: 2,
            hot_valency: 0,
        };

        // Group B: 2 peers, 1 already warm, warm_valency=1 → satisfied.
        let group_b_addrs: Vec<SocketAddr> = (0..2u16).map(|i| test_addr(5000 + i)).collect();
        for &addr in &group_b_addrs {
            pm.add_peer(addr, PeerSource::Topology);
        }
        pm.promote_to_warm(&group_b_addrs[0]);
        let group_b = LocalRootGroupTarget {
            members: group_b_addrs.iter().copied().collect(),
            warm_valency: 1,
            hot_valency: 0,
        };

        // Aggregate targets at 0 so they don't interfere.
        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 0,
                target_hot: 0,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);
        let actions = gov.compute_actions(&pm, &[group_a, group_b]);

        let promote_warm: Vec<SocketAddr> = actions
            .iter()
            .filter_map(|a| match a {
                GovernorAction::PromoteToWarm(addr) => Some(*addr),
                _ => None,
            })
            .collect();

        // Exactly 2 promotions, all from group A.
        assert_eq!(
            promote_warm.len(),
            2,
            "should promote exactly 2 from group A"
        );
        let group_a_set: HashSet<SocketAddr> = group_a_addrs.iter().copied().collect();
        for addr in &promote_warm {
            assert!(
                group_a_set.contains(addr),
                "promoted peer {addr} should be a group A member"
            );
        }
    }

    #[test]
    fn below_target_local_promotes_warm_to_hot() {
        let mut pm = PeerManager::new();
        // Group: 2 peers, both warm, hot_valency=1 → needs 1 PromoteToHot.
        let group_addrs: Vec<SocketAddr> = (0..2u16).map(|i| test_addr(6000 + i)).collect();
        for &addr in &group_addrs {
            pm.add_peer(addr, PeerSource::Topology);
            pm.promote_to_warm(&addr);
        }
        let group = LocalRootGroupTarget {
            members: group_addrs.iter().copied().collect(),
            warm_valency: 2,
            hot_valency: 1,
        };

        // Aggregate targets at 0.
        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 0,
                target_hot: 0,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);
        let actions = gov.compute_actions(&pm, &[group]);

        let promote_hot: Vec<SocketAddr> = actions
            .iter()
            .filter_map(|a| match a {
                GovernorAction::PromoteToHot(addr) => Some(*addr),
                _ => None,
            })
            .collect();

        assert_eq!(promote_hot.len(), 1, "should promote exactly 1 warm to hot");
        let group_set: HashSet<SocketAddr> = group_addrs.iter().copied().collect();
        assert!(
            group_set.contains(&promote_hot[0]),
            "promoted peer should be a group member"
        );
    }

    /// Haskell `requiresBootstrapPeers` clamping (`Cardano.Network.
    /// PeerSelection.Governor.Monitor`): while the GSM is below CaughtUp in
    /// genesis mode with bootstrap peers configured, the aggregate
    /// belowTargetOther paths must establish TRUSTED peers only (bootstrap ∪
    /// local roots). Without this the `haa_satisfied` closure ("every
    /// established outbound peer is trusted") is structurally unsatisfiable,
    /// the GSM regresses Syncing → PreSyncing, and the LoE freezes chain
    /// selection (mainnet from-genesis permanent stall, 2026-07-28).
    #[test]
    fn sync_trusted_restriction_gates_aggregate_cold_to_warm() {
        let mut pm = PeerManager::new();
        let trusted_addr = test_addr(7100);
        let public_addr = test_addr(7101);
        pm.add_peer(trusted_addr, PeerSource::Topology);
        pm.add_peer(public_addr, PeerSource::Ledger);

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 5,
                target_hot: 0,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);

        gov.set_sync_trusted_restriction(Some([trusted_addr].into_iter().collect()));
        let promoted: Vec<SocketAddr> = gov
            .compute_actions(&pm, &[])
            .iter()
            .filter_map(|a| match a {
                GovernorAction::PromoteToWarm(addr) => Some(*addr),
                _ => None,
            })
            .collect();
        assert!(
            promoted.contains(&trusted_addr),
            "trusted peer must still be promoted under the restriction"
        );
        assert!(
            !promoted.contains(&public_addr),
            "untrusted public peer must NOT be established while restricted"
        );

        // Clearing the restriction (GSM CaughtUp) restores normal behaviour.
        gov.set_sync_trusted_restriction(None);
        let promoted2: Vec<SocketAddr> = gov
            .compute_actions(&pm, &[])
            .iter()
            .filter_map(|a| match a {
                GovernorAction::PromoteToWarm(addr) => Some(*addr),
                _ => None,
            })
            .collect();
        assert!(
            promoted2.contains(&public_addr),
            "public peer promotion must resume once unrestricted"
        );
    }

    /// The trusted-only restriction must also gate aggregate warm→hot: an
    /// untrusted peer that is already Warm (e.g. established before a GSM
    /// regression) must not be promoted to Hot while the clamp is active.
    #[test]
    fn sync_trusted_restriction_gates_warm_to_hot() {
        let mut pm = PeerManager::new();
        let trusted_addr = test_addr(7110);
        let public_addr = test_addr(7111);
        pm.add_peer(trusted_addr, PeerSource::Topology);
        pm.add_peer(public_addr, PeerSource::Ledger);
        pm.promote_to_warm(&trusted_addr);
        pm.promote_to_warm(&public_addr);

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 2,
                target_hot: 2,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);
        gov.set_sync_trusted_restriction(Some([trusted_addr].into_iter().collect()));

        let hot_promoted: Vec<SocketAddr> = gov
            .compute_actions(&pm, &[])
            .iter()
            .filter_map(|a| match a {
                GovernorAction::PromoteToHot(addr) => Some(*addr),
                _ => None,
            })
            .collect();
        assert!(
            hot_promoted.contains(&trusted_addr),
            "trusted warm peer must be promoted to hot"
        );
        assert!(
            !hot_promoted.contains(&public_addr),
            "untrusted warm peer must NOT be promoted to hot while restricted"
        );
    }

    /// The restriction holds for local roots and big ledger peers as well:
    /// one outside the set is neither dialled nor activated, and holds no
    /// slot of a promotion in progress. An empty set stops every promotion.
    #[test]
    fn sync_trusted_restriction_gates_local_roots_and_big_ledger_peers() {
        let (trusted, root, big) = (test_addr(7120), test_addr(7121), test_addr(7122));
        let (warm_root, warm_big) = (test_addr(7123), test_addr(7124));
        let mut pm = PeerManager::new();
        for addr in [trusted, root, warm_root] {
            pm.add_peer(addr, PeerSource::Topology);
        }
        for addr in [big, warm_big] {
            pm.add_peer(addr, PeerSource::Ledger);
        }
        for addr in [warm_root, warm_big] {
            pm.promote_to_warm(&addr);
        }
        let groups: Vec<_> = [trusted, root, warm_root]
            .into_iter()
            .map(|addr| LocalRootGroupTarget {
                members: [addr].into(),
                warm_valency: 1,
                hot_valency: 1,
            })
            .collect();
        let bigs = HashSet::from([big, warm_big]);
        let mut gov = Governor::new(GovernorConfig::default());
        let mut promoted = |allowed: Option<HashSet<SocketAddr>>| {
            gov.set_sync_trusted_restriction(allowed);
            let none = HashSet::new();
            let mut promoted: Vec<_> = gov
                .compute_actions_with_blp(&pm, &groups, &bigs, &none, None, &none)
                .into_iter()
                .filter_map(|a| match a {
                    GovernorAction::PromoteToWarm(p) | GovernorAction::PromoteToHot(p) => Some(p),
                    _ => None,
                })
                .collect();
            promoted.sort();
            promoted
        };
        assert!(promoted(Some(HashSet::new())).is_empty());
        assert_eq!(promoted(Some([trusted].into())), [trusted]);
        // `trusted` is in progress now; the others were never.
        assert_eq!(promoted(None), [root, big, warm_root, warm_big]);
    }

    /// #920: the promotion-only clamps above cannot fix a peer that was
    /// already established BEFORE the clamp activated (e.g. during a
    /// CaughtUp period that later regresses). The governor must actively
    /// demote it — Haskell's `Governor.Monitor` target-clamping equivalent.
    /// Trusted peers driven to Hot beforehand must be left untouched, the
    /// demotion must be idempotent on a second tick, and clearing the
    /// restriction must both stop the demotion AND leave the peer
    /// immediately re-promotable (no cooldown recorded).
    #[test]
    fn sync_trusted_restriction_demotes_already_established_untrusted_peers() {
        let mut pm = PeerManager::new();
        let trusted_addr = test_addr(7120);
        let public_addr = test_addr(7121);
        pm.add_peer(trusted_addr, PeerSource::Topology);
        pm.add_peer(public_addr, PeerSource::Ledger);
        // Both peers reach Hot BEFORE the restriction is ever applied —
        // simulating establishment during a prior CaughtUp period.
        pm.promote_to_warm(&trusted_addr);
        pm.promote_to_warm(&public_addr);
        pm.promote_to_hot(&trusted_addr);
        pm.promote_to_hot(&public_addr);

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 10,
                target_hot: 10,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);

        // GSM regresses below CaughtUp: the node stores the restriction AND
        // recomputes `untrusted_established` (the node-side enumeration
        // this test stands in for).
        gov.set_sync_trusted_restriction(Some([trusted_addr].into_iter().collect()));
        let untrusted_established: HashSet<SocketAddr> = [public_addr].into_iter().collect();

        let actions = gov.compute_actions_with_blp(
            &pm,
            &[],
            &HashSet::new(),
            &HashSet::new(),
            None,
            &untrusted_established,
        );
        assert!(
            actions.contains(&GovernorAction::DemoteToCold(public_addr)),
            "the untrusted established peer must be demoted straight to Cold"
        );
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, GovernorAction::DemoteToWarm(addr) | GovernorAction::DemoteToCold(addr) if *addr == trusted_addr)),
            "the trusted peer must not be touched by the clamp demotion"
        );

        // Idempotent: a second tick (peer still Hot in this synthetic
        // harness since the caller hasn't applied the action) re-emits the
        // same demotion rather than erroring or skipping.
        let actions2 = gov.compute_actions_with_blp(
            &pm,
            &[],
            &HashSet::new(),
            &HashSet::new(),
            None,
            &untrusted_established,
        );
        assert!(actions2.contains(&GovernorAction::DemoteToCold(public_addr)));

        // No cooldown recorded for the clamp demotion — the peer must be
        // immediately re-eligible once the restriction clears.
        assert_eq!(
            gov.cooldown_size(),
            0,
            "a clamp-driven demotion must not record a post-demote cooldown"
        );

        // Clearing the restriction stops the demotion and the peer is
        // re-promotable on the very next tick (simulate: apply the
        // real-world post-demotion state — Cold, no cooldown — then clear).
        pm.demote_to_cold(&public_addr);
        gov.set_sync_trusted_restriction(None);
        let actions3 = gov.compute_actions(&pm, &[]);
        assert!(
            !actions3
                .iter()
                .any(|a| matches!(a, GovernorAction::DemoteToCold(addr) if *addr == public_addr)),
            "demotion must stop once the restriction is cleared"
        );
        assert!(
            actions3
                .iter()
                .any(|a| matches!(a, GovernorAction::PromoteToWarm(addr) if *addr == public_addr)),
            "the peer must be immediately re-promotable with no cooldown"
        );
    }

    /// Aggregate cold→warm (belowTargetOther) must NOT promote topology peers —
    /// they are managed exclusively by the per-group belowTargetLocal path.
    /// This mirrors Haskell's `belowTargetOther` which excludes
    /// `LocalRootPeers.keysSet` from its candidate set.
    #[test]
    fn aggregate_warm_promotion_excludes_local_root_peers() {
        let mut pm = PeerManager::new();

        // One topology cold peer that IS a local root member — must NOT be
        // promoted by aggregate logic (handled by belowTargetLocal instead).
        let local_root_addr = test_addr(7000);
        pm.add_peer(local_root_addr, PeerSource::Topology);

        // One topology cold peer that is NOT a local root (e.g. bootstrap) —
        // eligible for aggregate promotion.
        let bootstrap_addr = test_addr(7002);
        pm.add_peer(bootstrap_addr, PeerSource::Topology);

        // One ledger cold peer — eligible for aggregate promotion.
        let ledger_addr = test_addr(7001);
        pm.add_peer(ledger_addr, PeerSource::Ledger);

        let local_root_group = LocalRootGroupTarget {
            members: [local_root_addr].into_iter().collect(),
            warm_valency: 1,
            hot_valency: 0,
        };

        // target_warm=3, aggregate logic must skip local root member
        // but promote bootstrap and ledger peers.
        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 3,
                target_hot: 0,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);
        let actions = gov.compute_actions(&pm, &[local_root_group]);

        let promoted: Vec<SocketAddr> = actions
            .iter()
            .filter_map(|a| match a {
                GovernorAction::PromoteToWarm(addr) => Some(*addr),
                _ => None,
            })
            .collect();

        // Local root member promoted by belowTargetLocal, not aggregate.
        assert!(
            promoted.contains(&local_root_addr),
            "local root peer should be promoted (by belowTargetLocal)"
        );
        // Bootstrap peer promoted by aggregate belowTargetOther.
        assert!(
            promoted.contains(&bootstrap_addr),
            "bootstrap topology peer should be promoted by aggregate path"
        );
        // Ledger peer promoted by aggregate belowTargetOther.
        assert!(
            promoted.contains(&ledger_addr),
            "ledger peer should be promoted by aggregate path"
        );
    }

    /// Peers with an in-flight cold→warm promotion must not be promoted again
    /// on the next governor tick before `promotion_cold_completed()` is called.
    /// This prevents duplicate connection attempts when async promotions are slow.
    #[test]
    fn in_progress_cold_promotion_not_duplicated() {
        let mut pm = PeerManager::new();

        // Two ledger cold peers, both eligible.
        let addr_a = test_addr(8000);
        let addr_b = test_addr(8001);
        pm.add_peer(addr_a, PeerSource::Ledger);
        pm.add_peer(addr_b, PeerSource::Ledger);

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 2,
                target_hot: 0,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);

        // First tick — both peers are promoted (in-progress sets are populated).
        let actions1 = gov.compute_actions(&pm, &[]);
        let promoted1: Vec<SocketAddr> = actions1
            .iter()
            .filter_map(|a| match a {
                GovernorAction::PromoteToWarm(addr) => Some(*addr),
                _ => None,
            })
            .collect();
        assert_eq!(promoted1.len(), 2, "first tick should promote both peers");

        // Second tick without completing any promotions — must emit nothing new.
        // The peers are still cold (PeerManager not updated) but in-progress sets
        // prevent re-emission.
        let actions2 = gov.compute_actions(&pm, &[]);
        let promoted2: Vec<SocketAddr> = actions2
            .iter()
            .filter_map(|a| match a {
                GovernorAction::PromoteToWarm(addr) => Some(*addr),
                _ => None,
            })
            .collect();
        assert!(
            promoted2.is_empty(),
            "second tick must not re-emit PromoteToWarm while promotions are in flight"
        );

        // After completing addr_a's promotion the governor may re-evaluate it.
        gov.promotion_cold_completed(&addr_a);
        let actions3 = gov.compute_actions(&pm, &[]);
        let promoted3: Vec<SocketAddr> = actions3
            .iter()
            .filter_map(|a| match a {
                GovernorAction::PromoteToWarm(addr) => Some(*addr),
                _ => None,
            })
            .collect();
        // addr_a is eligible again; addr_b is still in-flight.
        assert_eq!(promoted3.len(), 1);
        assert_eq!(promoted3[0], addr_a);
    }

    /// Same guard for warm→hot: peers with an in-flight promotion must not be
    /// re-promoted on subsequent ticks.
    #[test]
    fn in_progress_warm_promotion_not_duplicated() {
        let mut pm = PeerManager::new();

        // Two warm ledger peers.
        let addr_a = test_addr(8100);
        let addr_b = test_addr(8101);
        pm.add_peer(addr_a, PeerSource::Ledger);
        pm.promote_to_warm(&addr_a);
        pm.add_peer(addr_b, PeerSource::Ledger);
        pm.promote_to_warm(&addr_b);

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 2,
                target_hot: 2,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);

        // First tick — both warm peers get PromoteToHot.
        let actions1 = gov.compute_actions(&pm, &[]);
        let promoted1: Vec<SocketAddr> = actions1
            .iter()
            .filter_map(|a| match a {
                GovernorAction::PromoteToHot(addr) => Some(*addr),
                _ => None,
            })
            .collect();
        assert_eq!(promoted1.len(), 2, "first tick should promote both to hot");

        // Second tick without update — must not re-emit.
        let actions2 = gov.compute_actions(&pm, &[]);
        let promoted2: Vec<SocketAddr> = actions2
            .iter()
            .filter_map(|a| match a {
                GovernorAction::PromoteToHot(addr) => Some(*addr),
                _ => None,
            })
            .collect();
        assert!(
            promoted2.is_empty(),
            "second tick must not re-emit PromoteToHot while promotions are in flight"
        );

        // After completing addr_b, it becomes eligible again.
        gov.promotion_warm_completed(&addr_b);
        let actions3 = gov.compute_actions(&pm, &[]);
        let promoted3: Vec<SocketAddr> = actions3
            .iter()
            .filter_map(|a| match a {
                GovernorAction::PromoteToHot(addr) => Some(*addr),
                _ => None,
            })
            .collect();
        assert_eq!(promoted3.len(), 1);
        assert_eq!(promoted3[0], addr_b);
    }

    /// aboveTargetLocal: when a local root group has more hot members than
    /// its hotValency, the excess (worst-scoring) must be demoted to warm.
    /// This is the ONLY path that can demote topology peers.
    #[test]
    fn above_target_local_hot_demotes_excess() {
        let mut pm = PeerManager::new();

        // Two topology peers both promoted to Hot.
        let good_addr = test_addr(9000); // delivers first → keep
        let bad_addr = test_addr(9001); // near, but delivers nothing → demote

        pm.add_peer(good_addr, PeerSource::Topology);
        pm.promote_to_warm(&good_addr);
        pm.promote_to_hot(&good_addr);
        pm.get_peer_mut(&good_addr).unwrap().update_latency(999.0);
        pm.metrics().block_delivered(good_addr, 1, Instant::now());

        pm.add_peer(bad_addr, PeerSource::Topology);
        pm.promote_to_warm(&bad_addr);
        pm.promote_to_hot(&bad_addr);
        pm.get_peer_mut(&bad_addr).unwrap().update_latency(5.0);

        // Group hot_valency=1 → 2 hot members, excess=1.
        let group = LocalRootGroupTarget {
            members: [good_addr, bad_addr].iter().copied().collect(),
            warm_valency: 2,
            hot_valency: 1,
        };

        // Aggregate targets high so they don't interfere.
        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 10,
                target_hot: 10,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);
        let actions = gov.compute_actions(&pm, &[group]);

        let demoted: Vec<SocketAddr> = actions
            .iter()
            .filter_map(|a| match a {
                GovernorAction::DemoteToWarm(addr) => Some(*addr),
                _ => None,
            })
            .collect();

        // Exactly one demotion: the worst-scoring peer.
        assert_eq!(demoted.len(), 1, "should demote exactly 1 excess hot peer");
        assert_eq!(
            demoted[0], bad_addr,
            "the worse-scoring peer should be demoted"
        );
        // The good peer must not be demoted.
        assert!(
            !demoted.contains(&good_addr),
            "better-scoring topology peer must be retained"
        );
    }

    /// Big-ledger peer minimum is honoured even when the aggregate target
    /// has been satisfied by non-BLP peers.
    #[test]
    fn blp_warm_target_promotes_blp_cold_peers() {
        let mut pm = PeerManager::new();

        // 3 non-BLP cold peers (already enough to satisfy aggregate warm=3)
        // — but the BLP minimum demands 2 BLP warm too.
        for i in 0..3u16 {
            pm.add_peer(test_addr(3000 + i), PeerSource::Ledger);
            pm.promote_to_warm(&test_addr(3000 + i));
        }

        // 4 BLP cold peers, none warm yet.
        let blp_addrs: Vec<SocketAddr> = (0..4u16).map(|i| test_addr(4000 + i)).collect();
        for &addr in &blp_addrs {
            pm.add_peer(addr, PeerSource::Ledger);
        }

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 3,
                target_hot: 0,
                max_cold: 100,
                target_warm_big_ledger: 2,
                target_hot_big_ledger: 0,
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);
        let blp_set: HashSet<SocketAddr> = blp_addrs.iter().copied().collect();
        let actions = gov.compute_actions_with_blp(
            &pm,
            &[],
            &blp_set,
            &::std::collections::HashSet::new(),
            None,
            &::std::collections::HashSet::new(),
        );

        let promoted_warm: Vec<SocketAddr> = actions
            .iter()
            .filter_map(|a| match a {
                GovernorAction::PromoteToWarm(addr) => Some(*addr),
                _ => None,
            })
            .collect();

        // The BLP minimum forces 2 promotions even though aggregate warm
        // (already 3) is at target_warm. Promotions must target BLPs.
        assert_eq!(promoted_warm.len(), 2, "BLP minimum should promote 2 BLPs");
        for addr in &promoted_warm {
            assert!(
                blp_set.contains(addr),
                "BLP-target promotions must select BLP candidates only"
            );
        }
    }

    /// Big-ledger HOT target promotes warm BLPs to hot until the minimum is met.
    #[test]
    fn blp_hot_target_promotes_warm_blps() {
        let mut pm = PeerManager::new();

        // 3 warm BLP peers, none hot yet.
        let blp_addrs: Vec<SocketAddr> = (0..3u16).map(|i| test_addr(5000 + i)).collect();
        for &addr in &blp_addrs {
            pm.add_peer(addr, PeerSource::Ledger);
            pm.promote_to_warm(&addr);
        }

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 10,
                target_hot: 0, // aggregate hot disabled
                max_cold: 100,
                target_warm_big_ledger: 0,
                target_hot_big_ledger: 2,
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);
        let blp_set: HashSet<SocketAddr> = blp_addrs.iter().copied().collect();
        let actions = gov.compute_actions_with_blp(
            &pm,
            &[],
            &blp_set,
            &::std::collections::HashSet::new(),
            None,
            &::std::collections::HashSet::new(),
        );

        let promoted_hot: Vec<SocketAddr> = actions
            .iter()
            .filter_map(|a| match a {
                GovernorAction::PromoteToHot(addr) => Some(*addr),
                _ => None,
            })
            .collect();

        assert_eq!(promoted_hot.len(), 2, "BLP hot minimum should promote 2");
        for addr in &promoted_hot {
            assert!(
                blp_set.contains(addr),
                "BLP-target promotions must target BLPs"
            );
        }
    }

    /// Empty BLP set must be a no-op — the governor must behave exactly as
    /// the legacy `compute_actions` entry point.
    #[test]
    fn blp_empty_set_behaves_like_legacy_compute_actions() {
        let mut pm = PeerManager::new();
        for i in 0..3u16 {
            pm.add_peer(test_addr(6000 + i), PeerSource::Ledger);
        }

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 2,
                target_hot: 0,
                max_cold: 100,
                target_warm_big_ledger: 5, // would be active if BLPs known
                target_hot_big_ledger: 5,
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);
        let actions = gov.compute_actions_with_blp(
            &pm,
            &[],
            &HashSet::new(),
            &HashSet::new(),
            None,
            &HashSet::new(),
        );

        let promoted_warm = actions
            .iter()
            .filter(|a| matches!(a, GovernorAction::PromoteToWarm(_)))
            .count();

        // Should respect target_warm=2 only (no BLP-driven promotions).
        assert_eq!(
            promoted_warm, 2,
            "empty BLP set must not trigger BLP promotions"
        );
    }

    // ─────────────────────────────────────────────────────────────────────
    // Issue #671 — hot-churn cadence regression tests
    //
    // These tests reproduce the bug where the governor demoted hot peers
    // every ~4 seconds (per peer) when the cluster was at steady-state with
    // target_hot reached. Root cause: the BLP hot-promotion path
    // (lines 380–403) has no aggregate guard, so it could push hot_count
    // above target_hot, which then made Site A (lines 483–503) demote on
    // the same tick. The demoted peer was reconnected on the next tick,
    // re-promoted, then re-demoted, producing a 4-second flap.
    //
    // Acceptance: in steady state (counts at target), the governor must
    // emit ZERO DemoteToWarm actions over many consecutive ticks.
    // ─────────────────────────────────────────────────────────────────────

    /// Helper: mark a peer as hot with measured (good) latency so it scores
    /// above the default-0.5 unknown-latency baseline.
    fn make_hot(pm: &mut PeerManager, addr: SocketAddr, latency_ms: f64) {
        pm.add_peer(addr, PeerSource::Ledger);
        pm.promote_to_warm(&addr);
        pm.promote_to_hot(&addr);
        if let Some(p) = pm.get_peer_mut(&addr) {
            p.update_latency(latency_ms);
        }
    }

    /// Helper: mark a peer as warm with measured latency.
    fn make_warm(pm: &mut PeerManager, addr: SocketAddr, latency_ms: f64) {
        pm.add_peer(addr, PeerSource::Ledger);
        pm.promote_to_warm(&addr);
        if let Some(p) = pm.get_peer_mut(&addr) {
            p.update_latency(latency_ms);
        }
    }

    /// At steady state (hot_count == target_hot, blp_hot == target_hot_blp),
    /// the governor must NOT demote any peer on a single tick.
    #[test]
    fn issue_671_steady_state_emits_no_demotions() {
        let mut pm = PeerManager::new();
        let mut blp_set: HashSet<SocketAddr> = HashSet::new();

        // 5 BLP hot peers
        for i in 0..5u16 {
            let addr = test_addr(4000 + i);
            make_hot(&mut pm, addr, 100.0);
            blp_set.insert(addr);
        }
        // 10 non-BLP hot peers
        for i in 0..10u16 {
            make_hot(&mut pm, test_addr(5000 + i), 100.0);
        }
        // Plus a healthy warm pool of additional BLPs so the BLP-promotion
        // path has somewhere to "want to" go if it were unconstrained
        for i in 0..10u16 {
            let addr = test_addr(6000 + i);
            make_warm(&mut pm, addr, 100.0);
            blp_set.insert(addr);
        }
        // Plus extra warm non-BLPs to satisfy target_warm
        for i in 0..30u16 {
            make_warm(&mut pm, test_addr(7000 + i), 100.0);
        }

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 40,
                target_hot: 15,
                max_cold: 85,
                target_warm_big_ledger: 10,
                target_hot_big_ledger: 5,
            },
            // Long intervals so timer-gated churn doesn't fire mid-test.
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);

        let actions = gov.compute_actions_with_blp(
            &pm,
            &[],
            &blp_set,
            &::std::collections::HashSet::new(),
            None,
            &::std::collections::HashSet::new(),
        );

        let demotes: Vec<_> = actions
            .iter()
            .filter(|a| matches!(a, GovernorAction::DemoteToWarm(_)))
            .collect();
        assert!(
            demotes.is_empty(),
            "steady-state tick must not demote any peer — got {} demote(s): {:?}",
            demotes.len(),
            demotes
        );
    }

    /// BLPs below their own active target are promoted
    /// (`belowTargetBigLedgerPeers`, `ActivePeers.hs` L143-165), and the
    /// ordinary active target counts no BLP (`peerSelectionStateToView`
    /// builds `viewActivePeers` without them): 15 ordinary hot peers at
    /// the ordinary target of 15 stay hot while 5 BLPs are promoted. Tick
    /// 2 is stable: nothing demoted, nothing re-promoted.
    #[test]
    fn issue_671_blp_under_target_promotes_without_demoting_ordinary_peers() {
        let mut pm = PeerManager::new();
        let mut blp_set: HashSet<SocketAddr> = HashSet::new();

        // 15 non-BLP hot peers — at aggregate target, but BLPs at 0.
        for i in 0..15u16 {
            make_hot(&mut pm, test_addr(5000 + i), 100.0);
        }
        // 5 warm BLPs available for promotion.
        for i in 0..5u16 {
            let addr = test_addr(4000 + i);
            make_warm(&mut pm, addr, 100.0);
            blp_set.insert(addr);
        }
        // Extra warm pool so cold→warm refill paths have somewhere to go.
        for i in 0..30u16 {
            make_warm(&mut pm, test_addr(7000 + i), 100.0);
        }

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 40,
                target_hot: 15,
                max_cold: 85,
                target_warm_big_ledger: 5,
                target_hot_big_ledger: 5,
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            // Cooldown is what stops the flap.
            demote_cooldown: Duration::from_secs(300),
        };
        let mut gov = Governor::new(config);

        // Tick 1: 5 BLPs promoted; the ordinary peers are at their target.
        let actions = gov.compute_actions_with_blp(
            &pm,
            &[],
            &blp_set,
            &::std::collections::HashSet::new(),
            None,
            &::std::collections::HashSet::new(),
        );
        let blp_promotes = actions
            .iter()
            .filter(|a| matches!(a, GovernorAction::PromoteToHot(addr) if blp_set.contains(addr)))
            .count();
        let non_blp_demotes = actions
            .iter()
            .filter(|a| matches!(a, GovernorAction::DemoteToWarm(addr) if !blp_set.contains(addr)))
            .count();
        assert_eq!(
            blp_promotes, 5,
            "tick 1: expected 5 BLP promotions, got {blp_promotes}"
        );
        assert_eq!(
            non_blp_demotes, 0,
            "tick 1: expected no non-BLP demotion, got {non_blp_demotes}"
        );

        // Apply the tick 1 actions to the peer manager so tick 2 sees
        // the updated state. The #516 workaround moves demoted peers to
        // Cold (not Warm), so we mirror that here. We must also clear
        // the governor's `in_progress_promote_warm` set via
        // `promotion_warm_completed`, mirroring the lifecycle's
        // bookkeeping after the protocol task starts.
        for action in &actions {
            match action {
                GovernorAction::PromoteToHot(addr) => {
                    pm.promote_to_hot(addr);
                    gov.promotion_warm_completed(addr);
                }
                GovernorAction::DemoteToWarm(addr) => {
                    pm.demote_to_cold(addr); // #516 workaround behaviour
                }
                _ => {}
            }
        }

        assert_eq!(gov.cooldown_size(), 0, "nothing was demoted");

        // Tick 2: every target is met: no demotion, no reconnect.
        let actions2 = gov.compute_actions_with_blp(
            &pm,
            &[],
            &blp_set,
            &::std::collections::HashSet::new(),
            None,
            &::std::collections::HashSet::new(),
        );
        let bad_reconnects = actions2
            .iter()
            .filter(|a| match a {
                GovernorAction::PromoteToWarm(addr) => {
                    !blp_set.contains(addr) && (5000..5015).contains(&addr.port())
                }
                _ => false,
            })
            .count();
        assert_eq!(
            bad_reconnects, 0,
            "tick 2: no recently-demoted non-BLP should be reconnected (flap loop)"
        );
        let demotes_tick2 = actions2
            .iter()
            .filter(|a| matches!(a, GovernorAction::DemoteToWarm(_)))
            .count();
        assert_eq!(demotes_tick2, 0, "tick 2: hot at target, must not demote");
    }

    /// Multi-tick steady state must remain stable: across 30 consecutive
    /// governor ticks at target, the total demote count must be 0.
    /// This is the canonical regression test for the 4-second flap loop.
    #[test]
    fn issue_671_30_consecutive_ticks_at_steady_state_emit_no_demotions() {
        let mut pm = PeerManager::new();
        let mut blp_set: HashSet<SocketAddr> = HashSet::new();
        for i in 0..5u16 {
            let addr = test_addr(4000 + i);
            make_hot(&mut pm, addr, 100.0);
            blp_set.insert(addr);
        }
        for i in 0..15u16 {
            make_hot(&mut pm, test_addr(5000 + i), 100.0);
        }
        for i in 0..10u16 {
            let addr = test_addr(6000 + i);
            make_warm(&mut pm, addr, 100.0);
            blp_set.insert(addr);
        }
        for i in 0..30u16 {
            make_warm(&mut pm, test_addr(7000 + i), 100.0);
        }

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 40,
                target_hot: 15,
                max_cold: 85,
                target_warm_big_ledger: 10,
                target_hot_big_ledger: 5,
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);

        let mut total_demotes = 0usize;
        for tick in 0..30 {
            let actions = gov.compute_actions_with_blp(
                &pm,
                &[],
                &blp_set,
                &::std::collections::HashSet::new(),
                None,
                &::std::collections::HashSet::new(),
            );
            let demotes = actions
                .iter()
                .filter(|a| matches!(a, GovernorAction::DemoteToWarm(_)))
                .count();
            if demotes > 0 {
                panic!(
                    "tick {}: governor emitted {} DemoteToWarm at steady state — full action list: {:?}",
                    tick, demotes, actions
                );
            }
            total_demotes += demotes;
        }
        assert_eq!(
            total_demotes, 0,
            "expected 0 demotes across 30 steady-state ticks"
        );
    }

    /// After a hot→warm demote, the #516 single-use-channel workaround
    /// closes the TCP connection — the peer transitions Hot→Cold in the
    /// PeerManager. On the next governor tick, the `belowTargetOther`
    /// cold→warm promotion path MUST exclude the recently-demoted peer
    /// during the cooldown window. Otherwise we re-open the TCP, the
    /// peer transitions Cold→Warm→Hot, the aboveTarget condition fires
    /// again, and we demote again — the canonical 4-second flap.
    ///
    /// This test exercises the realistic lifecycle: dugite never
    /// manually re-promotes a cooldowned peer, the GOVERNOR is what
    /// decides, and the cooldown filter in the cold→warm path is the
    /// thing that breaks the cycle.
    #[test]
    fn issue_671_cooldown_blocks_cold_to_warm_reconnect() {
        let mut pm = PeerManager::new();
        let blp_set: HashSet<SocketAddr> = HashSet::new();

        // 16 non-BLP hot peers — above target_hot=15.
        for i in 0..16u16 {
            make_hot(&mut pm, test_addr(5000 + i), 100.0);
        }

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 40,
                target_hot: 15,
                max_cold: 85,
                target_warm_big_ledger: 0,
                target_hot_big_ledger: 0,
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(300),
        };
        let mut gov = Governor::new(config);

        // Tick 1: governor sees 16 hot, target 15 — demote one.
        let actions = gov.compute_actions_with_blp(
            &pm,
            &[],
            &blp_set,
            &::std::collections::HashSet::new(),
            None,
            &::std::collections::HashSet::new(),
        );
        let victims: Vec<SocketAddr> = actions
            .iter()
            .filter_map(|a| match a {
                GovernorAction::DemoteToWarm(addr) => Some(*addr),
                _ => None,
            })
            .collect();
        assert_eq!(victims.len(), 1, "tick 1: expected exactly 1 demote");
        let victim = victims[0];

        // Apply the #516 workaround: lifecycle closes TCP, peer goes Cold.
        pm.demote_to_cold(&victim);

        // Tick 2: governor sees only 15 hot. belowTargetOther cold→warm
        // would normally reconnect the cold peer to satisfy target_warm.
        // The cooldown filter MUST prevent that.
        let actions2 = gov.compute_actions_with_blp(
            &pm,
            &[],
            &blp_set,
            &::std::collections::HashSet::new(),
            None,
            &::std::collections::HashSet::new(),
        );
        let victim_reconnects: Vec<_> = actions2
            .iter()
            .filter(|a| matches!(a, GovernorAction::PromoteToWarm(addr) if *addr == victim))
            .collect();
        assert!(
            victim_reconnects.is_empty(),
            "tick 2: recently-demoted peer {} was scheduled for reconnect — flap loop. \
             Actions: {:?}",
            victim,
            actions2
        );

        // And the governor must not emit another demote.
        let demotes2: Vec<_> = actions2
            .iter()
            .filter(|a| matches!(a, GovernorAction::DemoteToWarm(_)))
            .collect();
        assert!(
            demotes2.is_empty(),
            "tick 2: hot at target, must not demote — got {:?}",
            demotes2
        );
    }

    /// 1000-tick fuzz: drive a realistic steady-state cluster through
    /// many governor evaluations. With the #671 fix in place (cooldown +
    /// in-progress accounting), the total demote count across 1000
    /// ticks must be 0. Without the fix the preprod soak showed 264
    /// demotes in 31 minutes (~10 ticks × 60 sec = 600 ticks), so this
    /// test is the canonical regression for the production bug.
    #[test]
    fn issue_671_long_run_demote_rate_is_bounded() {
        let mut pm = PeerManager::new();
        let mut blp_set: HashSet<SocketAddr> = HashSet::new();
        for i in 0..5u16 {
            let addr = test_addr(4000 + i);
            make_hot(&mut pm, addr, 100.0);
            blp_set.insert(addr);
        }
        for i in 0..10u16 {
            make_hot(&mut pm, test_addr(5000 + i), 100.0);
        }
        for i in 0..10u16 {
            let addr = test_addr(6000 + i);
            make_warm(&mut pm, addr, 100.0);
            blp_set.insert(addr);
        }
        for i in 0..30u16 {
            make_warm(&mut pm, test_addr(7000 + i), 100.0);
        }

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 40,
                target_hot: 15,
                max_cold: 85,
                target_warm_big_ledger: 10,
                target_hot_big_ledger: 5,
            },
            // Long enough that timer-gated churn never fires in this test.
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(300),
        };
        let mut gov = Governor::new(config);

        let mut total_demotes = 0usize;
        for _ in 0..1000 {
            let actions = gov.compute_actions_with_blp(
                &pm,
                &[],
                &blp_set,
                &::std::collections::HashSet::new(),
                None,
                &::std::collections::HashSet::new(),
            );
            // Mirror lifecycle: apply promotions, treat DemoteToWarm as
            // Cold (the #516 single-use-channel workaround).
            for action in &actions {
                match action {
                    GovernorAction::PromoteToWarm(addr) => {
                        pm.promote_to_warm(addr);
                        gov.promotion_cold_completed(addr);
                    }
                    GovernorAction::PromoteToHot(addr) => {
                        pm.promote_to_hot(addr);
                        gov.promotion_warm_completed(addr);
                    }
                    GovernorAction::DemoteToWarm(addr) => {
                        pm.demote_to_cold(addr);
                        total_demotes += 1;
                    }
                    GovernorAction::DemoteToCold(addr) => {
                        pm.demote_to_cold(addr);
                    }
                    _ => {}
                }
            }
        }

        assert_eq!(
            total_demotes, 0,
            "1000-tick steady-state run produced {total_demotes} demote(s) — flap regression"
        );
    }

    // ── Fetch-floor fix tests ─────────────────────────────────────────────────
    //
    // These tests lock in the behaviour that `aboveTargetOther` does NOT demote
    // the peer currently holding the BlockFetch slot, while still demoting other
    // excess hot peers.  A regression here would re-introduce the ~5-second
    // fetch interruption that caps mainnet sync at ~5-10 blk/s.

    /// aboveTargetOther must NOT demote the active fetcher when hot_count is
    /// above target_hot, but MUST still demote other excess hot peers.
    ///
    /// Scenario: 3 hot peers, target_hot=2.  One peer is the active fetcher.
    /// Expected: the non-fetching excess peer is demoted; the fetcher is spared.
    #[test]
    fn above_target_other_spares_active_fetcher() {
        let mut pm = PeerManager::new();
        let fetcher_addr = test_addr(3001);
        let excess_addr = test_addr(3002);
        let kept_addr = test_addr(3003);

        for addr in [fetcher_addr, excess_addr, kept_addr] {
            pm.add_peer(addr, PeerSource::Dns);
            pm.promote_to_warm(&addr);
            pm.promote_to_hot(&addr);
        }
        // The fetcher is the only one that delivered nothing, so without the
        // exclusion it would be the one to go.
        for addr in [excess_addr, kept_addr] {
            pm.metrics().block_delivered(addr, 1, Instant::now());
        }

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 10,
                target_hot: 2,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);

        let actions = gov.compute_actions_with_blp(
            &pm,
            &[],
            &HashSet::new(),
            &HashSet::new(),
            Some(fetcher_addr), // active fetcher
            &HashSet::new(),
        );

        let demoted: Vec<SocketAddr> = actions
            .iter()
            .filter_map(|a| match a {
                GovernorAction::DemoteToWarm(addr) => Some(*addr),
                _ => None,
            })
            .collect();

        assert_eq!(
            demoted.len(),
            1,
            "exactly one excess peer should be demoted"
        );
        assert!(
            !demoted.contains(&fetcher_addr),
            "active fetcher must NOT be demoted by aboveTargetOther"
        );
    }

    /// #909: BETWEEN batches the fetch slot is released, so `active_fetch_peer`
    /// is `None` and the identity exclusion cannot help. In bulk-sync mode the
    /// ranking itself must protect the downloader: `hot_demotion_order` sorts by
    /// `fetchynessBytes` ascending, mirroring Haskell's
    /// `simpleChurnModePeerSelectionPolicy` under `FetchModeBulkSync`.
    ///
    /// The downloader is given the WORST latency on purpose — that is exactly
    /// what happens in production, because its keepalive pings queue behind its
    /// own 2048-block payload stream, and it is why a ranking by latency once
    /// demoted the busiest peer mid-sync.
    #[test]
    fn bulk_sync_above_target_other_demotes_by_fetchyness_not_latency() {
        let downloader = test_addr(3001);
        let idle_a = test_addr(3002);
        let idle_b = test_addr(3003);

        let build = || {
            let mut pm = PeerManager::new();
            for addr in [downloader, idle_a, idle_b] {
                pm.add_peer(addr, PeerSource::Dns);
                pm.promote_to_warm(&addr);
                pm.promote_to_hot(&addr);
            }
            // Downloader: awful RTT (self-inflicted), all the bytes.
            pm.get_peer_mut(&downloader)
                .unwrap()
                .update_latency(2_000.0);
            pm.record_fetched_bytes(&downloader, 64 * 1024 * 1024);
            // Idle peers: pristine RTT, no bytes.
            pm.get_peer_mut(&idle_a).unwrap().update_latency(20.0);
            pm.get_peer_mut(&idle_b).unwrap().update_latency(25.0);
            // At the tip these two are the ones that deliver first.
            pm.metrics().header_delivered(idle_a, 1, Instant::now());
            pm.metrics().header_delivered(idle_b, 2, Instant::now());
            pm
        };

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 10,
                target_hot: 2,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };

        let demotions = |gov: &mut Governor, pm: &PeerManager| -> Vec<SocketAddr> {
            gov.compute_actions_with_blp(
                pm,
                &[],
                &HashSet::new(),
                &HashSet::new(),
                None,
                &HashSet::new(),
            )
            .iter()
            .filter_map(|a| match a {
                GovernorAction::DemoteToWarm(addr) => Some(*addr),
                _ => None,
            })
            .collect()
        };

        // At the tip the bytes do not count: the peer that is never first goes.
        let pm = build();
        let mut gov = Governor::new(config.clone());
        gov.set_bulk_sync_mode(false);
        let demoted = demotions(&mut gov, &pm);
        assert_eq!(demoted, vec![downloader]);

        // Bulk sync: the peer that fetched nothing goes, NOT the downloader.
        let pm = build();
        let mut gov = Governor::new(config);
        gov.set_bulk_sync_mode(true);
        let demoted = demotions(&mut gov, &pm);
        assert_eq!(demoted.len(), 1, "exactly one excess peer is demoted");
        assert!(
            !demoted.contains(&downloader),
            "bulk-sync demotion must not evict the peer serving the blocks; got {demoted:?}"
        );
    }

    /// When `active_fetch_peer` is `None` (no fetch in progress), `aboveTargetOther`
    /// demotes excess peers normally — the fix must not suppress legitimate demotions.
    #[test]
    fn above_target_other_demotes_normally_when_no_active_fetcher() {
        let mut pm = PeerManager::new();
        for i in 0..3u16 {
            pm.add_peer(test_addr(3000 + i), PeerSource::Dns);
            pm.promote_to_warm(&test_addr(3000 + i));
            pm.promote_to_hot(&test_addr(3000 + i));
        }

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 10,
                target_hot: 1,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);

        let actions = gov.compute_actions_with_blp(
            &pm,
            &[],
            &HashSet::new(),
            &HashSet::new(),
            None, // no active fetcher
            &HashSet::new(),
        );

        let demoted: Vec<SocketAddr> = actions
            .iter()
            .filter_map(|a| match a {
                GovernorAction::DemoteToWarm(addr) => Some(*addr),
                _ => None,
            })
            .collect();

        // 3 hot, target 1 → 2 excess should be demoted.
        assert_eq!(
            demoted.len(),
            2,
            "without an active fetcher, all excess hot peers should be demoted"
        );
    }

    /// When the active fetcher is the ONLY hot peer above target, the governor
    /// emits NO demotion (can't demote the fetcher, no other excess).
    #[test]
    fn above_target_other_emits_no_demotion_when_only_fetcher_is_excess() {
        let mut pm = PeerManager::new();
        let fetcher_addr = test_addr(3001);
        pm.add_peer(fetcher_addr, PeerSource::Dns);
        pm.promote_to_warm(&fetcher_addr);
        pm.promote_to_hot(&fetcher_addr);
        // One additional hot peer at target.
        let ok_addr = test_addr(3002);
        pm.add_peer(ok_addr, PeerSource::Dns);
        pm.promote_to_warm(&ok_addr);
        pm.promote_to_hot(&ok_addr);

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 10,
                target_hot: 1, // 2 hot, target 1 → 1 excess, but it's the fetcher
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = Governor::new(config);

        let actions = gov.compute_actions_with_blp(
            &pm,
            &[],
            &HashSet::new(),
            &HashSet::new(),
            Some(fetcher_addr),
            &HashSet::new(),
        );

        let demoted: Vec<SocketAddr> = actions
            .iter()
            .filter_map(|a| match a {
                GovernorAction::DemoteToWarm(addr) => Some(*addr),
                _ => None,
            })
            .collect();

        // The excess is the fetcher (protected) and the non-fetcher (ok_addr).
        // Since excess=1 and the first candidate is excluded (fetcher), the next
        // candidate ok_addr should be demoted instead.
        assert_eq!(
            demoted.len(),
            1,
            "the non-fetcher excess peer should be demoted"
        );
        assert!(
            !demoted.contains(&fetcher_addr),
            "fetcher must not be demoted"
        );
        assert!(demoted.contains(&ok_addr), "non-fetcher should be demoted");
    }

    // ── Big ledger peers above their active and established targets ──────
    //
    // ouroboros-network 2.1.1.0 `Governor/ActivePeers.hs`
    // `aboveTargetBigLedgerPeers` (L657) and `Governor/EstablishedPeers.hs`
    // `aboveTargetBigLedgerPeers` (L780).

    fn blp_governor(target_warm_blp: usize, target_hot_blp: usize) -> Governor {
        Governor::new(GovernorConfig {
            targets: PeerTargets {
                target_warm: 100,
                target_hot: 100,
                max_cold: 1000,
                target_warm_big_ledger: target_warm_blp,
                target_hot_big_ledger: target_hot_blp,
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        })
    }

    /// `hot` hot and `warm` warm big ledger peers, with a hot and a warm
    /// ordinary peer beside them.
    fn blp_peers(hot: u16, warm: u16) -> (PeerManager, HashSet<SocketAddr>) {
        let mut pm = PeerManager::new();
        let mut blps = HashSet::new();
        for i in 0..hot + warm {
            let a = test_addr(4000 + i);
            pm.add_peer(a, PeerSource::Ledger);
            pm.promote_to_warm(&a);
            if i < hot {
                pm.promote_to_hot(&a);
            }
            blps.insert(a);
        }
        for (port, to_hot) in [(5000, true), (5001, false)] {
            let a = test_addr(port);
            pm.add_peer(a, PeerSource::Dns);
            pm.promote_to_warm(&a);
            if to_hot {
                pm.promote_to_hot(&a);
            }
        }
        (pm, blps)
    }

    fn demotions(actions: &[GovernorAction]) -> (Vec<SocketAddr>, Vec<SocketAddr>) {
        let mut to_warm = Vec::new();
        let mut to_cold = Vec::new();
        for a in actions {
            match a {
                GovernorAction::DemoteToWarm(x) => to_warm.push(*x),
                GovernorAction::DemoteToCold(x) => to_cold.push(*x),
                _ => {}
            }
        }
        (to_warm, to_cold)
    }

    /// Ten hot big ledger peers, target five (Genesis sync targets giving
    /// way to the caught-up ones): five of them are demoted to warm, and no
    /// ordinary peer.
    #[test]
    fn hot_big_ledger_peers_above_their_target_are_demoted_to_warm() {
        let (pm, blps) = blp_peers(10, 0);
        let mut gov = blp_governor(100, 5);
        let actions =
            gov.compute_actions_with_blp(&pm, &[], &blps, &HashSet::new(), None, &HashSet::new());
        let (to_warm, to_cold) = demotions(&actions);
        assert_eq!(to_warm.len(), 5, "{actions:?}");
        assert!(to_warm.iter().all(|a| blps.contains(a)), "{to_warm:?}");
        assert!(to_cold.is_empty(), "{to_cold:?}");
    }

    /// A hot big ledger peer that is a local root is not demoted by this
    /// rule (`Set.\\ LocalRootPeers.keysSet localRootPeers`).
    #[test]
    fn a_hot_big_ledger_local_root_is_not_demoted_above_target() {
        let (pm, blps) = blp_peers(2, 0);
        let mut sorted: Vec<SocketAddr> = blps.iter().copied().collect();
        sorted.sort();
        let group = LocalRootGroupTarget {
            members: sorted.iter().copied().collect(),
            warm_valency: 2,
            hot_valency: 2,
        };
        let mut gov = blp_governor(100, 1);
        let actions = gov.compute_actions_with_blp(
            &pm,
            &[group],
            &blps,
            &HashSet::new(),
            None,
            &HashSet::new(),
        );
        let (to_warm, _) = demotions(&actions);
        assert!(to_warm.is_empty(), "{actions:?}");
    }

    /// Ten warm and two hot big ledger peers, established target five:
    /// `min(12 - 5, 12 - 2) = 7` warm ones are demoted to cold, no hot one.
    #[test]
    fn warm_big_ledger_peers_above_the_established_target_are_demoted_to_cold() {
        let (pm, blps) = blp_peers(2, 10);
        // The ordinary active target (100) is far above the active count:
        // the ordinary rule never promotes a warm big ledger peer, but it
        // promotes the warm ordinary peer, and cardano-node subtracts every
        // warm-to-hot promotion in progress, ordinary ones included
        // (`EstablishedPeers.hs` L846-850): seven above the target, six
        // demoted.
        let mut gov = blp_governor(5, 2);
        let actions =
            gov.compute_actions_with_blp(&pm, &[], &blps, &HashSet::new(), None, &HashSet::new());
        let ordinary_to_hot = actions
            .iter()
            .filter(|a| matches!(a, GovernorAction::PromoteToHot(x) if !blps.contains(x)))
            .count();
        assert_eq!(ordinary_to_hot, 1, "{actions:?}");
        let (to_warm, to_cold) = demotions(&actions);
        assert!(to_warm.is_empty(), "{to_warm:?}");
        assert_eq!(to_cold.len(), 7 - ordinary_to_hot, "{actions:?}");
        for a in &to_cold {
            assert!(blps.contains(a));
            assert_eq!(pm.get_peer(a).unwrap().state, PeerState::Warm);
        }
    }

    /// The ordinary active rule counts the promotions in progress
    /// (`ActivePeers.belowTargetOther`: `numActivePeers +
    /// numPromoteInProgress < targetNumberOfActivePeers`): one hot peer,
    /// target three, two promotions started and not yet complete: the next
    /// tick starts no other, and neither does a tick after the target
    /// drops to two (one hot plus two in progress is above it).
    #[test]
    fn an_activation_in_progress_counts_toward_the_active_target() {
        let mut pm = PeerManager::new();
        make_hot(&mut pm, test_addr(5000), 100.0);
        for i in 0..3u16 {
            make_warm(&mut pm, test_addr(7000 + i), 100.0);
        }
        let mut gov = blp_governor(0, 0);
        gov.config.targets.target_warm = 4;
        gov.config.targets.target_hot = 3;
        let to_hot = |actions: &[GovernorAction]| {
            actions
                .iter()
                .filter(|a| matches!(a, GovernorAction::PromoteToHot(_)))
                .count()
        };
        let empty = HashSet::new();
        let first = gov.compute_actions_with_blp(&pm, &[], &empty, &empty, None, &empty);
        assert_eq!(to_hot(&first), 2, "{first:?}");
        let second = gov.compute_actions_with_blp(&pm, &[], &empty, &empty, None, &empty);
        assert_eq!(to_hot(&second), 0, "{second:?}");
        gov.config.targets.target_hot = 2;
        let third = gov.compute_actions_with_blp(&pm, &[], &empty, &empty, None, &empty);
        assert_eq!(to_hot(&third), 0, "{third:?}");
    }

    /// The warm rule demotes at most the warm ones: `min(established -
    /// target, established - active)`, less every warm-to-hot promotion in
    /// progress (`EstablishedPeers.hs` L846-850). Three hot and two warm big
    /// ledger peers, established target one, active target three, and the
    /// ordinary warm peer promoted this tick: `min(4, 2) - 1 = 1` is
    /// demoted, not `4 - 1` capped at the two warm ones.
    #[test]
    fn the_warm_rule_counts_only_the_warm_big_ledger_peers() {
        let (pm, blps) = blp_peers(3, 2);
        let mut gov = blp_governor(1, 3);
        let actions =
            gov.compute_actions_with_blp(&pm, &[], &blps, &HashSet::new(), None, &HashSet::new());
        let ordinary_to_hot = actions
            .iter()
            .filter(|a| matches!(a, GovernorAction::PromoteToHot(x) if !blps.contains(x)))
            .count();
        assert_eq!(ordinary_to_hot, 1, "{actions:?}");
        let (to_warm, to_cold) = demotions(&actions);
        assert!(to_warm.is_empty(), "{actions:?}");
        assert_eq!(to_cold.len(), 1, "{actions:?}");
    }

    /// Hot big ledger peers count as established but are never picked by
    /// the warm rule: with every established one hot, `established -
    /// active = 0` and nothing is demoted to cold.
    #[test]
    fn the_established_rule_never_demotes_a_hot_big_ledger_peer() {
        let (pm, blps) = blp_peers(6, 0);
        let mut gov = blp_governor(2, 10);
        let actions =
            gov.compute_actions_with_blp(&pm, &[], &blps, &HashSet::new(), None, &HashSet::new());
        let (to_warm, to_cold) = demotions(&actions);
        assert!(to_warm.is_empty() && to_cold.is_empty(), "{actions:?}");
    }

    /// Big ledger peers the trusted-only clamp already demotes to cold this
    /// tick count against the excess (`inProgressDemoteToCold`): three hot,
    /// target two, one of them untrusted, demotes no other.
    #[test]
    fn big_ledger_peers_demoting_to_cold_count_against_the_excess() {
        let (pm, blps) = blp_peers(3, 0);
        let mut sorted: Vec<SocketAddr> = blps.iter().copied().collect();
        sorted.sort();
        let mut gov = blp_governor(100, 2);
        gov.set_sync_trusted_restriction(Some(sorted[1..].iter().copied().collect()));
        let untrusted: HashSet<SocketAddr> = [sorted[0]].into_iter().collect();
        let actions =
            gov.compute_actions_with_blp(&pm, &[], &blps, &HashSet::new(), None, &untrusted);
        let (to_warm, to_cold) = demotions(&actions);
        assert!(to_warm.is_empty(), "{actions:?}");
        assert_eq!(to_cold, vec![sorted[0]], "{actions:?}");
    }

    /// Warm big ledger peers the trusted-only clamp already demotes to cold
    /// this tick count against the warm excess too (`Set.size
    /// (Set.intersection warmBigLedgerPeers inProgressDemoteToCold)`):
    /// four warm, established target two, one untrusted: the clamp demotes
    /// it and the rule `min(2, 4) - 1 = 1` more, three warm ones left.
    #[test]
    fn warm_big_ledger_peers_demoting_to_cold_count_against_the_excess() {
        let (pm, blps) = blp_peers(0, 4);
        let mut sorted: Vec<SocketAddr> = blps.iter().copied().collect();
        sorted.sort();
        let mut gov = blp_governor(2, 0);
        gov.config.targets.target_hot = 1;
        let trusted: HashSet<SocketAddr> = sorted[1..]
            .iter()
            .copied()
            .chain([test_addr(5000), test_addr(5001)])
            .collect();
        gov.set_sync_trusted_restriction(Some(trusted));
        let untrusted: HashSet<SocketAddr> = [sorted[0]].into_iter().collect();
        let actions =
            gov.compute_actions_with_blp(&pm, &[], &blps, &HashSet::new(), None, &untrusted);
        let (to_warm, to_cold) = demotions(&actions);
        assert!(to_warm.is_empty(), "{actions:?}");
        assert!(to_cold.contains(&sorted[0]), "{actions:?}");
        assert_eq!(
            to_cold.iter().filter(|a| blps.contains(a)).count(),
            2,
            "{actions:?}"
        );
    }

    /// Warm peers whose release has not completed count against the warm excess
    /// (`Set.size inProgressDemoteWarm`), and are not picked again: four warm,
    /// established target two. The ordinary active target is met, since a promotion in
    /// progress would count too (`Set.size inProgressPromoteWarm`).
    #[test]
    fn big_ledger_peers_in_release_count_against_the_excess() {
        for releasing in 0..=2 {
            let (mut pm, blps) = blp_peers(0, 4);
            let mut sorted: Vec<SocketAddr> = blps.iter().copied().collect();
            sorted.sort();
            for addr in &sorted[..releasing] {
                pm.begin_release(addr);
            }
            let mut gov = blp_governor(2, 0);
            gov.config.targets.target_hot = 1;
            let none = HashSet::new();
            let actions = gov.compute_actions_with_blp(&pm, &[], &blps, &none, None, &none);
            let (_, to_cold) = demotions(&actions);
            assert_eq!(to_cold.len(), 2 - releasing, "{releasing}: {actions:?}");
            assert!(to_cold.iter().all(|a| !sorted[..releasing].contains(a)));
        }
    }

    /// The same for the churn of ordinary warm peers: two warm, target one.
    #[test]
    fn a_warm_peer_in_release_counts_against_the_excess() {
        for releasing in [false, true] {
            let mut pm = PeerManager::new();
            for port in [5000, 5001] {
                pm.add_peer(test_addr(port), PeerSource::Dns);
                pm.promote_to_warm(&test_addr(port));
            }
            if releasing {
                pm.begin_release(&test_addr(5000));
            }
            let mut gov = blp_governor(0, 0);
            gov.config.targets.target_warm = 1;
            gov.config.targets.target_hot = 0;
            gov.config.warm_churn_interval = Duration::ZERO;
            let none = HashSet::new();
            let actions = gov.compute_actions_with_blp(&pm, &[], &none, &none, None, &none);
            let (_, to_cold) = demotions(&actions);
            assert_eq!(to_cold.len(), usize::from(!releasing), "{actions:?}");
        }
    }

    /// A local root that the node's set also names as a big ledger peer is
    /// not one to the governor (local roots and big ledger peers are
    /// disjoint, `Governor/Types.hs` L1444-1445): three warm big ledger
    /// peers, one of them a local root, established target two: two big
    /// ledger peers are established, so none is demoted, and the local root
    /// never is.
    #[test]
    fn a_local_root_never_counts_or_is_demoted_as_a_big_ledger_peer() {
        let (pm, blps) = blp_peers(0, 3);
        let mut sorted: Vec<SocketAddr> = blps.iter().copied().collect();
        sorted.sort();
        let group = LocalRootGroupTarget {
            members: [sorted[0]].into_iter().collect(),
            warm_valency: 1,
            hot_valency: 0,
        };
        let mut gov = blp_governor(2, 0);
        // At the hot target (the ordinary hot peer): nothing is promoted.
        gov.config.targets.target_hot = 1;
        for _ in 0..20 {
            let actions = gov.compute_actions_with_blp(
                &pm,
                std::slice::from_ref(&group),
                &blps,
                &HashSet::new(),
                None,
                &HashSet::new(),
            );
            let (to_warm, to_cold) = demotions(&actions);
            assert!(to_warm.is_empty() && to_cold.is_empty(), "{actions:?}");
        }
    }

    /// The ordinary (aggregate) rules never promote a big ledger peer:
    /// `EstablishedPeers.belowTargetOther` and `ActivePeers.belowTargetOther`
    /// draw from sets without big ledger peers. With the big-ledger-peer
    /// targets met, three cold and three warm big ledger peers stay where they
    /// are however far below its own targets the aggregate is.
    #[test]
    fn the_ordinary_rules_never_promote_a_big_ledger_peer() {
        let mut pm = PeerManager::new();
        let mut blps = HashSet::new();
        for i in 0..6u16 {
            let a = test_addr(4100 + i);
            pm.add_peer(a, PeerSource::Ledger);
            if i >= 3 {
                pm.promote_to_warm(&a);
            }
            blps.insert(a);
        }
        // Big-ledger-peer targets: three established, none active, so their
        // own rules ask for nothing.
        let mut gov = blp_governor(3, 0);
        let actions =
            gov.compute_actions_with_blp(&pm, &[], &blps, &HashSet::new(), None, &HashSet::new());
        for a in &actions {
            if let GovernorAction::PromoteToWarm(x) | GovernorAction::PromoteToHot(x) = a {
                assert!(!blps.contains(x), "{actions:?}");
            }
        }
    }

    /// Big ledger peers do not count toward the ordinary targets
    /// (`peerSelectionStateToView` counts the established and active sets
    /// minus the big ledger peers): ten hot big ledger peers (their target
    /// ten) and one hot ordinary peer, ordinary active target five, demote
    /// nothing.
    #[test]
    fn big_ledger_peers_do_not_count_toward_the_ordinary_targets() {
        let (pm, blps) = blp_peers(10, 0);
        let mut gov = blp_governor(100, 10);
        gov.config.targets.target_hot = 5;
        let actions =
            gov.compute_actions_with_blp(&pm, &[], &blps, &HashSet::new(), None, &HashSet::new());
        let (to_warm, to_cold) = demotions(&actions);
        assert!(to_warm.is_empty() && to_cold.is_empty(), "{actions:?}");
    }

    /// The ordinary hot churn never takes a big ledger peer out, even when
    /// they are the worst hot peers, and never puts one in: five hot big
    /// ledger peers with a 5 s latency, two hot ordinary peers, the churn
    /// interval elapsed on the governor's clock. cardano-node churns big
    /// ledger peers only by lowering their own target (`Churn.hs` L417-428).
    #[test]
    fn hot_churn_never_takes_out_a_big_ledger_peer() {
        let mut pm = PeerManager::new();
        let mut blps = HashSet::new();
        for i in 0..5u16 {
            let a = test_addr(4200 + i);
            pm.add_peer(a, PeerSource::Ledger);
            pm.promote_to_warm(&a);
            pm.promote_to_hot(&a);
            pm.get_peer_mut(&a).unwrap().latency_ms = Some(5000.0);
            blps.insert(a);
        }
        let warm_blp = test_addr(4210);
        pm.add_peer(warm_blp, PeerSource::Ledger);
        pm.promote_to_warm(&warm_blp);
        pm.get_peer_mut(&warm_blp).unwrap().latency_ms = Some(1.0);
        blps.insert(warm_blp);
        for port in [5100u16, 5101] {
            let a = test_addr(port);
            pm.add_peer(a, PeerSource::Dns);
            pm.promote_to_warm(&a);
            pm.promote_to_hot(&a);
            pm.get_peer_mut(&a).unwrap().latency_ms = Some(50.0);
        }
        // Targets met everywhere, so only the churn acts.
        let mut gov = blp_governor(6, 5);
        gov.config.targets.target_hot = 2;
        gov.config.targets.target_warm = 2;
        gov.config.hot_churn_interval = Duration::from_secs(60);
        let later = Instant::now() + Duration::from_secs(61);
        let actions = gov.compute_actions_with_blp_at(
            later,
            &pm,
            &[],
            &blps,
            &HashSet::new(),
            None,
            &HashSet::new(),
        );
        let (to_warm, _) = demotions(&actions);
        assert_eq!(to_warm.len(), 1, "the churn ran: {actions:?}");
        assert!(!blps.contains(&to_warm[0]), "{actions:?}");
        for a in &actions {
            if let GovernorAction::PromoteToHot(x) = a {
                assert!(!blps.contains(x), "{actions:?}");
            }
        }
    }
}
