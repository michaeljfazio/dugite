//! Node-level networking orchestration.
//!
//! This module bridges the new dugite-network crate's protocol primitives
//! with the node's high-level connection management. It defines the types
//! and orchestration logic that are specific to the node's needs (topology
//! management, peer lifecycle, block fetch coordination, N2C server, etc.)
//! without polluting the network protocol crate with node concerns.
//!
//! ## Architecture
//! ```text
//! dugite-network (protocol primitives)
//!   ├── Bearer (TCP/Unix transport)
//!   ├── Mux (multiplexer)
//!   ├── Protocols (ChainSync, BlockFetch, etc.)
//!   └── PeerManager (basic cold/warm/hot lifecycle)
//!
//! dugite-node::networking (this module, node-level orchestration)
//!   ├── NodePeerManager (wraps PeerManager + connection tracking)
//!   ├── NodeServer (TCP/Unix listener orchestration)
//!   ├── PeerConnection (per-peer protocol bundle)
//!   └── SyncClient (pipelined ChainSync + BlockFetch coordination)
//! ```

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use super::connection_lifecycle::REPROMOTE_ERROR_DELAY;

use dugite_network::address::{canonical, is_non_public_ip, nat64_ipv4};
use dugite_network::connection::state::{
    ConnectionManagerCounters, ConnectionState, DataFlow, Provenance,
};
use dugite_network::peer::manager::MAX_COLD_PEER_FAILURES;
use dugite_network::{PeerManager, PeerSource, PeerState};

// ─── Configuration Types ─────────────────────────────────────────────────────

/// Diffusion mode — whether the node accepts inbound connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffusionMode {
    /// Only initiate outbound connections (relay behind NAT).
    InitiatorOnly,
    /// Both initiate outbound and accept inbound connections.
    InitiatorAndResponder,
}

use crate::ledger_peers::LedgerPeersKind;
pub use crate::ledger_peers::UseLedgerPeers;
pub use crate::topology::UseBootstrapPeers;

/// Haskell `AssociationMode` (ouroboros-network 2.1.1.0
/// `Ouroboros/Network/PeerSelection/Governor/Types.hs` L725-744): a node that
/// can only ever be connected to its local roots (a block producer or a
/// hidden relay) is `LocalRootsOnly`; every other node is `Unrestricted`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssociationMode {
    LocalRootsOnly,
    Unrestricted,
}

/// Haskell `readAssociationMode` (cardano-diffusion 1.4.1.0
/// `Cardano/Network/PeerSelection/Governor/Types.hs` L184-203):
///
/// ```text
/// case (useLedgerPeers, peerSharing, useBootstrapPeers) of
///   (DontUseLedgerPeers, PeerSharingDisabled, DontUseBootstrapPeers)
///     -> LocalRootsOnly
///   (DontUseLedgerPeers, PeerSharingDisabled, UseBootstrapPeers config)
///     |  null config
///     -> LocalRootsOnly
///   _ -> Unrestricted
/// ```
///
/// `peer_sharing` is the node's own PeerSharing setting (cardano-node
/// `ncPeerSharing`, passed to the governor as `dcPeerSharing`), i.e. dugite's
/// `NodeConfig::effective_peer_sharing`.
pub fn read_association_mode(
    use_ledger_peers: UseLedgerPeers,
    peer_sharing: bool,
    use_bootstrap_peers: UseBootstrapPeers,
) -> AssociationMode {
    match (use_ledger_peers, peer_sharing, use_bootstrap_peers) {
        (UseLedgerPeers::Dont, false, UseBootstrapPeers::DontUseBootstrapPeers) => {
            AssociationMode::LocalRootsOnly
        }
        (
            UseLedgerPeers::Dont,
            false,
            UseBootstrapPeers::UseBootstrapPeers { access_points: 0 },
        ) => AssociationMode::LocalRootsOnly,
        _ => AssociationMode::Unrestricted,
    }
}

/// Haskell `requiresBootstrapPeers` (cardano-diffusion 1.4.1.0
/// `api/lib/Cardano/Network/PeerSelection/Bootstrap.hs` L44-46):
///
/// ```text
/// requiresBootstrapPeers :: UseBootstrapPeers -> LedgerStateJudgement -> Bool
/// requiresBootstrapPeers _ubp YoungEnough = False
/// requiresBootstrapPeers ubp  TooOld      = isBootstrapPeersEnabled ubp
///
/// isBootstrapPeersEnabled DontUseBootstrapPeers = False
/// isBootstrapPeersEnabled _                     = True
/// ```
///
/// Whether the node is in the sensitive state in which the governor
/// establishes trusted peers only. Without bootstrap peers configured it is
/// never in it, whatever its local roots.
pub fn requires_bootstrap_peers(
    use_bootstrap_peers: UseBootstrapPeers,
    ledger_too_old: bool,
) -> bool {
    ledger_too_old && use_bootstrap_peers != UseBootstrapPeers::DontUseBootstrapPeers
}

/// The number at which the GSM takes the HAA for satisfied, see
/// [`NodePeerManager::gsm_active_blp_signal`]: the configured
/// `MinBigLedgerPeersForTrustedState`, or 1 if that is 0, so that there is a number
/// for "not satisfied".
pub fn gsm_min_active_blp(configured: usize) -> usize {
    configured.max(1)
}

/// Configuration for the node's peer management.
///
/// `diffusion_mode`, `peer_sharing_enabled`, `use_ledger_peers` and
/// `use_bootstrap_peers` are read by [`NodePeerManager`]; the last three are
/// the inputs of the HAA association mode ([`read_association_mode`]). The
/// target fields are populated from live config at construction (`Node::run`,
/// see `node/mod.rs`) but not consulted here: governor targets flow through
/// the separate `PeerTargets`/`Governor::update_targets` path instead (see
/// `node/mod.rs`'s governor tick), and `network_magic` is threaded directly
/// to the handshake call sites. Kept (not deleted) because real config values
/// already flow into them at construction.
#[derive(Debug, Clone)]
pub struct PeerManagerConfig {
    /// Diffusion mode (InitiatorOnly or InitiatorAndResponder).
    pub diffusion_mode: DiffusionMode,
    /// The node's own PeerSharing setting (`NodeConfig::effective_peer_sharing`:
    /// the `PeerSharing` config key, else disabled for a block producer and
    /// enabled for a relay, the cardano-node `POM.hs` default).
    pub peer_sharing_enabled: bool,
    /// Topology `useLedgerAfterSlot`, as `readAssociationMode` reads it.
    pub use_ledger_peers: UseLedgerPeers,
    /// Topology `bootstrapPeers`, as configured.
    pub use_bootstrap_peers: UseBootstrapPeers,
    /// Target number of hot (active) peers. Not yet read back by
    /// `NodePeerManager` — see the struct-level doc comment.
    #[allow(dead_code)]
    pub target_hot_peers: usize,
    /// Target number of warm (established but not active) peers. Not yet
    /// read back by `NodePeerManager` — see the struct-level doc comment.
    #[allow(dead_code)]
    pub target_warm_peers: usize,
    /// Target number of known (cold + warm + hot) peers. Not yet read back
    /// by `NodePeerManager` — see the struct-level doc comment.
    #[allow(dead_code)]
    pub target_known_peers: usize,
    /// Network magic for handshake validation. Not yet read back by
    /// `NodePeerManager` — see the struct-level doc comment.
    #[allow(dead_code)]
    pub network_magic: u64,
}

impl Default for PeerManagerConfig {
    fn default() -> Self {
        Self {
            diffusion_mode: DiffusionMode::InitiatorAndResponder,
            peer_sharing_enabled: true,
            use_ledger_peers: UseLedgerPeers::Dont,
            use_bootstrap_peers: UseBootstrapPeers::DontUseBootstrapPeers,
            target_hot_peers: 5,
            target_warm_peers: 10,
            target_known_peers: 100,
            network_magic: 2,
        }
    }
}

/// Direction of a peer connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionDirection {
    Outbound,
    Inbound,
}

/// A local root peer group from the topology configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalRootGroupInfo {
    /// Name of the group (for logging/display).
    pub name: String,
    /// Resolved addresses of peers in this group.
    pub addrs: Vec<SocketAddr>,
    /// Target number of hot peers in this group.
    pub hot_valency: usize,
    /// Target number of warm peers in this group.
    pub warm_valency: usize,
    /// Per-group diffusion mode override. None = use node-level default.
    pub diffusion_mode: Option<DiffusionMode>,
    /// Whether peers in this group are behind a firewall (inbound-only).
    pub behind_firewall: bool,
    /// Topology `trustable` (default false). Only trustable local roots are in
    /// Haskell's `trustableLocalRootSet` (cardano-diffusion 1.4.1.0
    /// `LocalRootPeers.trustableKeysSet`), the set the HAA and the sync-time
    /// trusted-only clamp accept.
    pub trustable: bool,
}

/// The advertise flag of a configured local root.
struct LocalRootFlag {
    host: String,
    port: u16,
    advertise: bool,
    /// What the name last resolved to. Empty if it never did.
    addrs: Vec<SocketAddr>,
}

// ─── Announcement Types ──────────────────────────────────────────────────────

// RollbackAnnouncement is defined in dugite-network alongside BlockAnnouncement
// and re-exported as `dugite_network::RollbackAnnouncement`.  The node crate
// uses that type directly for broadcast channels shared between sync and the
// ChainSync/LocalChainSync servers.

// ─── Sync Client Types ───────────────────────────────────────────────────────

/// Information about a Byron Epoch Boundary Block (EBB).
///
/// Byron EBBs share a slot with the first block of the epoch and need
/// special handling during sync.
///
/// Its only consumer is `sync::Node::process_forward_blocks`, which is
/// itself dead code (superseded by `apply_fetched_block`; see the "no
/// callers" note at `sync.rs:1039`) — not a networking-rewrite promise.
/// Tracked for cleanup alongside that function (#1003 follow-up).
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct EbbInfo {
    /// Slot of the EBB (same as the first block of the epoch).
    pub slot: u64,
    /// Hash of the EBB.
    pub hash: [u8; 32],
    /// Epoch number this EBB marks the boundary of.
    pub epoch: u64,
}

// ─── Node Peer Manager ───────────────────────────────────────────────────────

/// Node-level peer manager wrapping the network crate's PeerManager.
///
/// Adds connection state tracking (matching Haskell's `ConnectionManager`),
/// big ledger peer classification, local root group management, diffusion
/// mode, rate limiting, and other node-specific peer management concerns.
///
/// Each connection is tracked via a `ConnectionState` from the network crate,
/// enabling correct `ConnectionManagerCounters` computation that matches
/// the Haskell `connectionStateToCounters` behaviour.
pub struct NodePeerManager {
    /// The underlying protocol-level peer manager.
    pub inner: PeerManager,
    /// Configuration.
    pub config: PeerManagerConfig,
    /// Unix-seconds of the last HAA-failure diagnostic (0 = never) — throttles
    /// the `haa_satisfied` diagnostics to one per 30 s; the predicate is called
    /// from several hot paths per tick and would otherwise log-storm.
    haa_warn_last_secs: std::sync::atomic::AtomicU64,
    /// Whether the sync-time trusted-only clamp is currently in force,
    /// mirrored from the governor tick's `BootstrapPeersOnly::allowed`
    /// result (`Some` ⇒ true). Read ONLY by `haa_satisfied`'s failure
    /// diagnostics to pick WARN vs debug severity (#931); it has no effect
    /// on the predicate's return value or on clamp enforcement (which lives
    /// in the governor filter and the connection-lifecycle chokepoints).
    sync_trusted_clamp_active: std::sync::atomic::AtomicBool,
    /// Whether the node runs in Ouroboros Genesis consensus mode
    /// (`ConsensusMode = Genesis`) — the `consensusMode` dimension of the
    /// Haskell `outboundConnectionsState` case split that
    /// [`Self::haa_satisfied`] mirrors (#933). Set once at startup from
    /// `node/mod.rs` via [`Self::set_genesis_mode`] (same mirroring pattern
    /// as the #931 clamp flag above); `false` = Praos, the dugite default,
    /// matching `ConsensusMode::default()`.
    genesis_mode: std::sync::atomic::AtomicBool,
    /// Per-connection state machine (Haskell ConnectionManager state).
    ///
    /// Tracks the lifecycle state of each connection. Used to compute
    /// `ConnectionManagerCounters` via `to_counters()`.
    conn_states: HashMap<SocketAddr, ConnectionState>,
    /// The peers whose own connection our governor has taken for its promotion to warm,
    /// until it gives them up or they are gone. See [`Self::connection_state`].
    acquired: std::collections::HashSet<SocketAddr>,
    /// Our own listen address (to prevent self-connections).
    local_addr: Option<SocketAddr>,
    /// Configured local root peer groups.
    local_root_groups: Vec<LocalRootGroupInfo>,
    /// The advertise flags of the topology in force, also after a reload.
    local_root_flags: Vec<LocalRootFlag>,
    /// Where local roots that were not to be advertised have been: the topology
    /// no longer has them, or their names have moved.
    formerly_hidden: std::collections::HashSet<SocketAddr>,
    /// The public roots of the topology in force that are to be advertised.
    advertised_public_roots: std::collections::HashSet<SocketAddr>,
    /// Hot peers that a topology reload took out of the local roots, to be
    /// demoted by the next governor tick.
    removed_hot_roots: Vec<SocketAddr>,
    /// The known big ledger peers: the big-ledger part of cardano-node's
    /// `publicRootPeers`. Filled only by big-ledger-peer requests
    /// ([`Self::complete_big_ledger_peer_request`]); emptied only by
    /// forgetting a peer (above target, or after repeated failures).
    big_ledger_peers: std::collections::HashSet<SocketAddr>,
    /// The state of big-ledger-peer requests.
    big_ledger_peer_requests: PeerRequests,
    /// The state of the requests for public roots.
    public_root_requests: PeerRequests,
    /// Set of bootstrap peer addresses (topology `bootstrapPeers`, always
    /// trustable). Mirrors Haskell's bootstrap-peer set used by
    /// `outboundConnectionsState`: in `UseBootstrapPeers` mode the
    /// Honest-Availability-Assumption is satisfied by >=1 active (hot) bootstrap
    /// peer (plus the "all established peers are trusted" invariant). Without
    /// this, a from-genesis node with only bootstrap peers and no
    /// `peerSnapshotFile` can never satisfy the HAA and stalls in PreSyncing.
    bootstrap_peer_addrs: std::collections::HashSet<SocketAddr>,
    /// The ones of [`Self::bootstrap_peer_addrs`] that a bootstrap peer's name resolved
    /// to before, and does no longer. They stay for as long as we are connected to them.
    former_bootstrap_peers: std::collections::HashSet<SocketAddr>,
    /// Peers that are known only for having been bootstrap peers. They are forgotten when
    /// they have no connection any more, unless something else names them before.
    forget_when_closed: std::collections::HashSet<SocketAddr>,
    /// When [`Self::adopt_inbound_peers`] may take the next ones.
    next_adoption: Option<std::time::Instant>,
    /// Whether the topology's bootstrap peers are peers now. See
    /// [`Self::use_bootstrap_peers`].
    bootstrap_peers_in_use: bool,
    /// How often a reload has brought other `bootstrapPeers`.
    bootstrap_peers_changes: u64,
    /// Inbound-duplex peers awaiting `inboundMaturePeerDelay`.
    ///
    /// Mirrors Haskell's `freshDuplexPeers` (OrdPSQ keyed by `(SocketAddr,
    /// arrival_time)`).  Peers are inserted on the first inbound `Duplex`
    /// handshake and removed once 15 minutes have elapsed.  While in this
    /// set, the governor excludes them from `Warm→Hot` promotion candidates
    /// to prevent the at-tip OOM cycle (#703).  Outbound-initiated peers do
    /// NOT enter this set — they go straight through the maturation window.
    fresh_inbound: HashMap<SocketAddr, std::time::Instant>,
    /// Optional GSM event sender — when set, `peer_disconnected()` emits
    /// `GsmEvent::PeerDisconnected` so the GSM actor can update its peer
    /// tracking (LoE, GDD). `None` when GSM is not wired (e.g. in tests).
    gsm_event_tx: Option<tokio::sync::mpsc::Sender<crate::gsm::GsmEvent>>,
    /// When each peer's last failure was recorded, for the
    /// one-failure-per-connection-attempt dedupe in [`Self::peer_failed`] (#908).
    last_failure_at: HashMap<SocketAddr, std::time::Instant>,
    /// When each peer's failure count is cleared: cardano-node's
    /// `clearFailCountTimes` (`State/KnownPeers.hs`), set 120 s after a
    /// warm→hot promotion succeeds, dropped by a failure in between.
    clear_fail_count_at: HashMap<SocketAddr, std::time::Instant>,
    /// `AllowNonPublicLedgerPeers`: ledger and big ledger peers at non-public
    /// IPs are accepted (devnets). Off by default.
    allow_non_public_ledger_peers: bool,
    /// The secret order in which peers are shared, and since when: see
    /// [`Self::peers_to_share`].
    share_order: (std::hash::RandomState, std::time::Instant),
}

/// The most addresses one answer has (`ps_POLICY_PEER_SHARE_MAX_PEERS`,
/// ouroboros-network 2.1.1.0 `PeerSharing.hs` L171-174).
const PEER_SHARE_MAX_PEERS: u8 = 10;

/// How long the same addresses are given (`ps_POLICY_PEER_SHARE_STICKY_TIME`,
/// L164-169), in seconds.
const PEER_SHARE_STICKY_SECS: u64 = 823;

/// cardano-node's `policyClearFailCountDelay` (ouroboros-network 2.1.1.0
/// `Diffusion/Policies.hs` L171): a peer's failure count is cleared this long
/// after it was made hot.
pub const CLEAR_FAIL_COUNT_DELAY: std::time::Duration = std::time::Duration::from_secs(120);

/// cardano-node's `bigLedgerPeerRetryTime`, `bigLedgerPeerBackoffs` and
/// `inProgressBigLedgerPeersReq` (`Governor/Types.hs` L1147-1149: retry time
/// `Time 0`, so the first request is immediate, and no backoff), or the same three
/// for the public roots.
#[derive(Debug, Default, Clone)]
pub struct PeerRequests {
    /// `None` until the first request completes.
    pub retry_at: Option<std::time::Instant>,
    pub backoffs: i32,
    pub in_progress: bool,
}

impl PeerRequests {
    fn due(&self, now: std::time::Instant) -> bool {
        !self.in_progress && self.retry_at.is_none_or(|at| now >= at)
    }
}

/// The answer to a request for ledger peers (cardano-node's
/// `requestPublicRootPeers`, ouroboros-network 2.1.1.0
/// `PeerSelectionActions.hs` L151-169).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerPeerAnswer {
    /// The ledger-peers worker's `Just (peers, ttl)`: big ledger peers.
    BigLedgerPeers(std::collections::BTreeSet<SocketAddr>, std::time::Duration),
    /// The same for ordinary ledger peers.
    LedgerPeers(std::collections::BTreeSet<SocketAddr>, std::time::Duration),
    /// The worker's `Nothing` (no source yet): the configured public roots,
    /// resolved, and their TTL (`PublicRootPeers.empty extraPeers`).
    PublicRoots(std::collections::BTreeSet<SocketAddr>, std::time::Duration),
}

/// Collapse window for [`NodePeerManager::peer_failed`] (#908).
///
/// The unit Haskell's outbound governor backs off on is a failed *connection
/// attempt*, not an error report: `jobPromoteColdPeer` applies exactly one
/// `nextConnectTimes` entry per attempt. A single dugite teardown can raise two
/// reports — a bad block it served, or the density rule, and the connection-lifecycle
/// GC that reaps the now-dead mux — so without a collapse window one death would
/// double-count towards both the exponential backoff exponent and the
/// `MAX_COLD_PEER_FAILURES` forget threshold.
///
/// Distinct attempts are always separated by at least `COLD_RETRY_BASE_SECS`
/// (5 s) of backoff, so this window can never merge two genuine attempts.
pub(super) const PEER_FAILURE_COLLAPSE_WINDOW: std::time::Duration =
    std::time::Duration::from_secs(2);

/// Maturation delay applied to inbound-duplex peers before they become
/// eligible for `Warm→Hot` promotion by the outbound peer-selection
/// governor.  Matches Haskell `inboundMaturePeerDelay = 15 * 60` in
/// `ouroboros-network/framework/lib/Ouroboros/Network/InboundGovernor.hs`
/// (#703 fix B).
pub const INBOUND_MATURE_PEER_DELAY: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// `inboundPeersRetryDelay` (ouroboros-network 2.1.1.0 `Diffusion/Policies.hs` L69-70).
const ADOPTION_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// `maxInboundPeers` (L75-76).
const MAX_ADOPTED_AT_ONCE: usize = 10;

/// What the log says after a failure of a peer ([`NodePeerManager::next_dial`]).
/// A field that is `None` is left out of the line.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct NextDial {
    /// Seconds until the governor may dial the peer again, the random part
    /// included, to a tenth. `None`: it does not wait, or has forgotten the peer.
    pub delay_secs: Option<f64>,
    /// Failures in a row. `None`: the governor has forgotten the peer.
    pub failures: Option<u32>,
}

impl NodePeerManager {
    /// Create a new node peer manager with the given configuration.
    pub fn new(config: PeerManagerConfig) -> Self {
        Self {
            inner: PeerManager::new(),
            config,
            haa_warn_last_secs: std::sync::atomic::AtomicU64::new(0),
            sync_trusted_clamp_active: std::sync::atomic::AtomicBool::new(false),
            genesis_mode: std::sync::atomic::AtomicBool::new(false),
            conn_states: HashMap::new(),
            acquired: std::collections::HashSet::new(),
            local_addr: None,
            local_root_groups: Vec::new(),
            local_root_flags: Vec::new(),
            formerly_hidden: std::collections::HashSet::new(),
            advertised_public_roots: std::collections::HashSet::new(),
            removed_hot_roots: Vec::new(),
            big_ledger_peers: std::collections::HashSet::new(),
            big_ledger_peer_requests: PeerRequests::default(),
            public_root_requests: PeerRequests::default(),
            bootstrap_peer_addrs: std::collections::HashSet::new(),
            former_bootstrap_peers: std::collections::HashSet::new(),
            forget_when_closed: std::collections::HashSet::new(),
            next_adoption: None,
            bootstrap_peers_in_use: true,
            bootstrap_peers_changes: 0,
            fresh_inbound: HashMap::new(),
            gsm_event_tx: None,
            last_failure_at: HashMap::new(),
            clear_fail_count_at: HashMap::new(),
            allow_non_public_ledger_peers: false,
            share_order: (Default::default(), std::time::Instant::now()),
        }
    }

    /// A warm→hot promotion of `addr` succeeded at `now`: it is hot, and its
    /// failure count is cleared [`CLEAR_FAIL_COUNT_DELAY`] later, unless it
    /// fails first (ouroboros-network 2.1.1.0 `Governor/ActivePeers.hs`
    /// L575-577 `KnownPeers.setClearFailCountTime peeraddr
    /// (policyClearFailCountDelay `addTime` now)`).
    pub fn peer_activated(&mut self, addr: &SocketAddr, now: std::time::Instant) {
        self.inner.promote_to_hot(addr);
        if self.inner.get_peer(addr).is_some() {
            self.clear_fail_count_at
                .insert(*addr, now + CLEAR_FAIL_COUNT_DELAY);
        }
    }

    /// Clear the failure counts that are due at `now` (`KnownPeers.setCurrentTime`,
    /// run at every governor step: `State/KnownPeers.hs` L307-345).
    pub fn clear_due_fail_counts(&mut self, now: std::time::Instant) {
        let due: Vec<SocketAddr> = self
            .clear_fail_count_at
            .iter()
            .filter(|(_, &at)| at <= now)
            .map(|(a, _)| *a)
            .collect();
        for a in due {
            self.clear_fail_count_at.remove(&a);
            if let Some(p) = self.inner.get_peer_mut(&a) {
                p.failure_count = 0;
            }
        }
    }

    /// Set of inbound peers still within the `inboundMaturePeerDelay` window,
    /// computed against `now`.  This is a read-only filter — matured entries
    /// remain in the underlying map but are excluded from the returned set
    /// (they are cleared on `peer_disconnected`, so the map size is bounded
    /// by the connected-peer count).
    ///
    /// Used by the governor to exclude immature peers from `Warm→Hot`
    /// promotion.  O(N) where N = number of in-flight inbound peers,
    /// bounded by the established-peer cap.  Issue #703 fix B.
    pub fn fresh_inbound_set(
        &self,
        now: std::time::Instant,
    ) -> std::collections::HashSet<SocketAddr> {
        self.fresh_inbound
            .iter()
            .filter_map(|(addr, &arrival)| {
                if now.duration_since(arrival) < INBOUND_MATURE_PEER_DELAY {
                    Some(*addr)
                } else {
                    None
                }
            })
            .collect()
    }

    /// Drop matured entries from the fresh-inbound map.
    ///
    /// `peer_disconnected` already clears entries when peers leave, but for a
    /// long-running inbound connection an entry sits in the map — matured,
    /// but present — for the connection's entire lifetime, since maturity
    /// alone never removes it (`fresh_inbound_set` filters matured entries
    /// out at read time rather than popping them). Without this call the
    /// per-tick `fresh_inbound_set` scan grows with the count of ALL inbound
    /// peers ever accepted this run, not just the currently-immature ones.
    ///
    /// Mirrors upstream `Ouroboros.Network.InboundGovernor`'s
    /// `maturedPeers`/`OrdPSQ.atMostView`, which eagerly pops entries out of
    /// `freshDuplexPeers` into `matureDuplexPeers` on its own wake arm inside
    /// the governor's main STM loop — not a read-time filter. Called once per
    /// governor tick from `Node::run` (`node/mod.rs`).
    pub fn gc_fresh_inbound(&mut self, now: std::time::Instant) -> usize {
        let before = self.fresh_inbound.len();
        self.fresh_inbound
            .retain(|_, &mut arrival| now.duration_since(arrival) < INBOUND_MATURE_PEER_DELAY);
        before - self.fresh_inbound.len()
    }

    /// Read-only count of in-flight (still-immature) inbound peers — for
    /// diagnostics + metrics. Exercised directly by unit tests below; no
    /// production caller currently reads the count (only the set via
    /// `fresh_inbound_set`).
    #[allow(dead_code)]
    pub fn fresh_inbound_count(&self) -> usize {
        self.fresh_inbound.len()
    }

    /// Set the GSM event sender so `peer_disconnected()` emits events.
    pub fn set_gsm_event_tx(&mut self, tx: tokio::sync::mpsc::Sender<crate::gsm::GsmEvent>) {
        self.gsm_event_tx = Some(tx);
    }

    /// `AllowNonPublicLedgerPeers`: accept ledger and big ledger peers at
    /// non-public IPs. The own-address and port-0 checks stay.
    pub fn set_allow_non_public_ledger_peers(&mut self, allow: bool) {
        self.allow_non_public_ledger_peers = allow;
    }

    /// Whether ledger and big ledger peers at non-public IPs are accepted.
    #[cfg(test)]
    pub(crate) fn allows_non_public_ledger_peers(&self) -> bool {
        self.allow_non_public_ledger_peers
    }

    /// Set our own listen address.
    pub fn set_local_addr(&mut self, addr: SocketAddr) {
        self.local_addr = Some(addr);
    }

    /// Check whether `addr` is our own listen address.
    ///
    /// Handles the wildcard bind case: when we listen on `0.0.0.0:P`, any
    /// address with a loopback or unspecified IP and the same port is treated
    /// as self (e.g. `127.0.0.1:P`, `[::1]:P`).  An exact match is also
    /// accepted for non-wildcard binds.
    ///
    /// Our address may also be spelled as NAT64 (`64:ff9b::a.b.c.d`). A 6to4 address
    /// names a network behind an IPv4 address, not that host, so it is not us.
    fn is_self_addr(&self, addr: SocketAddr) -> bool {
        let Some(local) = self.local_addr else {
            return false;
        };
        // `::ffff:a.b.c.d` reaches the same host as `a.b.c.d`: compare the
        // canonical forms, so a mapped spelling of our own address (or of
        // loopback, under a wildcard bind) is still ourselves.
        let local_ip = local.ip().to_canonical();
        let ip = match addr.ip() {
            IpAddr::V6(v6) => nat64_ipv4(v6).map_or(addr.ip().to_canonical(), IpAddr::V4),
            v4 => v4,
        };
        if local.port() != addr.port() {
            return false;
        }
        local_ip == ip || (local_ip.is_unspecified() && (ip.is_loopback() || ip.is_unspecified()))
    }

    /// Get the diffusion mode.
    pub fn diffusion_mode(&self) -> DiffusionMode {
        self.config.diffusion_mode
    }

    /// Add a peer from the topology configuration (a local or public root).
    ///
    /// Roots and big ledger peers are disjoint, as in cardano-node: a peer
    /// that becomes a root, at startup, on a re-resolution or on a SIGHUP
    /// reload, is no longer a big ledger peer (ouroboros-network 2.1.1.0
    /// `PublicRootPeers.fromDisjointSets` L154-158, `Governor/Monitor.hs`
    /// L382-389), and a peer already known from the ledger or peer sharing
    /// becomes a root.
    pub fn add_config_peer(&mut self, addr: SocketAddr) {
        let addr = canonical(addr);
        if self.is_self_addr(addr) {
            return;
        }
        self.big_ledger_peers.remove(&addr);
        self.inner.add_peer(addr, PeerSource::Topology);
        if let Some(p) = self.inner.get_peer_mut(&addr) {
            p.former_local_root = false;
            if matches!(p.source, PeerSource::Ledger | PeerSource::PeerSharing) {
                p.source = PeerSource::Topology;
            }
        }
        self.debug_assert_big_ledger_peers_disjoint();
    }

    /// Big ledger peers that are also roots: a local root, a bootstrap peer,
    /// or a peer known from the topology or DNS. Always empty: cardano-node
    /// asserts the big ledger peers disjoint from the local roots
    /// (cardano-diffusion 1.4.1.0 `Governor/Types.hs` L1444-1445) and from
    /// the other public roots (`PublicRootPeers.invariant` L102-114), and the
    /// insertions here keep it so.
    pub fn big_ledger_root_overlap(&self) -> Vec<SocketAddr> {
        let local: std::collections::HashSet<SocketAddr> = self
            .local_root_groups
            .iter()
            .flat_map(|g| g.addrs.iter().copied())
            .collect();
        let mut overlap: Vec<SocketAddr> =
            self.big_ledger_peers
                .iter()
                .filter(|a| {
                    local.contains(a)
                        || self.bootstrap_peer_addrs.contains(a)
                        || self.inner.get_peer(a).is_some_and(|p| {
                            matches!(p.source, PeerSource::Topology | PeerSource::Dns)
                        })
                })
                .copied()
                .collect();
        overlap.sort();
        overlap
    }

    /// In debug builds, check [`Self::big_ledger_root_overlap`] is empty.
    fn debug_assert_big_ledger_peers_disjoint(&self) {
        if cfg!(debug_assertions) {
            let overlap = self.big_ledger_root_overlap();
            assert!(
                overlap.is_empty(),
                "big ledger peers that are also roots: {overlap:?}"
            );
        }
    }

    /// Add a local root peer group. The node replaces the whole list
    /// ([`Self::set_local_root_groups`]); tests build theirs with this.
    #[cfg(test)]
    pub fn add_local_root_group(&mut self, group: LocalRootGroupInfo) {
        for &addr in &group.addrs {
            self.add_config_peer(addr);
        }
        // A named group is replaced in place, a blank name always appends.
        if !group.name.is_empty() {
            if let Some(existing) = self
                .local_root_groups
                .iter_mut()
                .find(|g| g.name == group.name)
            {
                *existing = group;
                self.debug_assert_big_ledger_peers_disjoint();
                return;
            }
        }
        self.local_root_groups.push(group);
        self.debug_assert_big_ledger_peers_disjoint();
    }

    /// Replace the local root groups, whole. Returns whether they changed.
    ///
    /// ouroboros-network 2.1.1.0 `Governor/Monitor.hs` `localRoots`: a removed
    /// root stays a known peer and keeps its connection; if it is hot it is
    /// demoted to warm ([`Self::take_removed_hot_roots`]). From then on the churn may
    /// close it, unless it is one of `other_roots`, the bootstrap peers and public roots
    /// of the topology in force.
    pub fn set_local_root_groups(
        &mut self,
        groups: Vec<LocalRootGroupInfo>,
        other_roots: &std::collections::HashSet<SocketAddr>,
    ) -> bool {
        if groups == self.local_root_groups {
            return false;
        }
        for group in &groups {
            for &addr in &group.addrs {
                self.add_config_peer(addr);
            }
        }
        let before = std::mem::replace(&mut self.local_root_groups, groups);
        let roots = self.local_root_addrs();
        for group in before {
            for addr in group.addrs {
                if roots.contains(&addr) {
                    continue;
                }
                if let Some(p) = self.inner.get_peer_mut(&addr) {
                    p.former_local_root = !other_roots.contains(&addr);
                    if p.state == PeerState::Hot {
                        self.removed_hot_roots.push(addr);
                    }
                }
            }
        }
        self.debug_assert_big_ledger_peers_disjoint();
        true
    }

    /// The hot peers that ceased to be local roots since the last call, less
    /// those that are roots again or no longer hot.
    pub fn take_removed_hot_roots(&mut self) -> Vec<SocketAddr> {
        let roots = self.local_root_addrs();
        let mut removed = std::mem::take(&mut self.removed_hot_roots);
        removed.retain(|addr| {
            !roots.contains(addr)
                && self
                    .inner
                    .get_peer(addr)
                    .is_some_and(|p| p.state == PeerState::Hot)
        });
        removed
    }

    /// Get the configured local root groups.
    pub fn local_root_groups(&self) -> &[LocalRootGroupInfo] {
        &self.local_root_groups
    }

    /// Take the advertise flags of `groups`, the local roots of the topology now
    /// in force. A name that was there before keeps its addresses, and an IP
    /// address needs no resolution. The others wait for
    /// [`Self::local_root_resolved`].
    pub fn set_local_root_flags(&mut self, groups: &[crate::topology::LocalRootGroup]) {
        let before = std::mem::take(&mut self.local_root_flags);
        for group in groups {
            for ap in &group.access_points {
                let addrs = match ap.address.parse::<IpAddr>() {
                    Ok(ip) => vec![canonical(SocketAddr::new(ip, ap.port))],
                    Err(_) => before
                        .iter()
                        .find(|r| r.host == ap.address && r.port == ap.port)
                        .map(|r| r.addrs.clone())
                        .unwrap_or_default(),
                };
                self.local_root_flags.push(LocalRootFlag {
                    host: ap.address.clone(),
                    port: ap.port,
                    advertise: group.advertise,
                    addrs,
                });
            }
        }
        let hidden = before.into_iter().filter(|r| !r.advertise);
        self.formerly_hidden.extend(hidden.flat_map(|r| r.addrs));
        self.drop_advertised_from_formerly_hidden();
    }

    /// Take the public roots of the topology in force, as they resolve now, that
    /// are to be advertised.
    pub fn set_advertised_public_roots(&mut self, addrs: std::collections::HashSet<SocketAddr>) {
        self.advertised_public_roots = addrs;
    }

    /// `host` has resolved to `addrs`.
    pub fn local_root_resolved(&mut self, host: &str, port: u16, addrs: &[SocketAddr]) {
        for root in &mut self.local_root_flags {
            if root.host == host && root.port == port {
                let before = std::mem::replace(&mut root.addrs, addrs.to_vec());
                if !root.advertise {
                    self.formerly_hidden.extend(before);
                }
            }
        }
        self.drop_advertised_from_formerly_hidden();
    }

    /// The operator has decided anew about these addresses.
    fn drop_advertised_from_formerly_hidden(&mut self) {
        for root in self.local_root_flags.iter().filter(|r| r.advertise) {
            for addr in &root.addrs {
                self.formerly_hidden.remove(addr);
            }
        }
    }

    /// Whether the topology in force has a local root at `addr`.
    pub fn is_local_root(&self, addr: &SocketAddr) -> bool {
        self.local_root_flags.iter().any(|r| r.addrs.contains(addr))
    }

    /// Whether a local root group has a peer with this IP. The N2N accept loop
    /// asks for each connection: the per-IP rate limit does not apply to one.
    pub fn is_static_topology_ip(&self, ip: IpAddr) -> bool {
        self.local_root_groups
            .iter()
            .any(|g| g.addrs.iter().any(|a| a.ip() == ip))
    }

    /// Add a peer discovered from ledger state.
    ///
    /// Pool-registered relay addresses on the public network must be
    /// publicly routable. Reject any non-public IP (loopback, RFC1918,
    /// link-local, etc.) — accepting them would let a misconfigured or
    /// adversarial pool registration redirect us to internal hosts.
    ///
    /// Returns whether the address passed these checks. One that did not may still
    /// be known, from an inbound connection, and must not become a ledger peer.
    pub fn add_ledger_peer(&mut self, addr: SocketAddr) -> bool {
        let addr = canonical(addr);
        if self.is_self_addr(addr) {
            return false;
        }
        if is_non_public_ip(addr.ip()) && !self.allow_non_public_ledger_peers {
            return false;
        }
        // #880: reject port 0 — an undialable address the governor would
        // otherwise burn a connect attempt on every promotion tick.
        if addr.port() == 0 {
            return false;
        }
        self.inner.add_peer(addr, PeerSource::Ledger);
        true
    }

    /// Add a peer received via PeerSharing.
    ///
    /// Peer-sharing publishes candidate peers across the public diffusion
    /// network. Non-public IPs (loopback, RFC1918, link-local, multicast,
    /// CGNAT, etc.) MUST NEVER be accepted from this source — an
    /// adversarial peer could otherwise advertise internal addresses to
    /// redirect honest nodes onto local intranet hosts. Static-topology
    /// loopback peers (co-located BP+relay) are added via
    /// [`add_local_root_group`] and are not subject to this filter.
    pub fn add_shared_peer(&mut self, addr: SocketAddr) {
        let addr = canonical(addr);
        if self.is_self_addr(addr) {
            return;
        }
        if is_non_public_ip(addr.ip()) {
            return;
        }
        // #880: reject port 0 — an undialable address the governor would
        // otherwise burn a connect attempt on.
        if addr.port() == 0 {
            return;
        }
        self.inner.add_peer(addr, PeerSource::PeerSharing);
        self.named_by(&addr, PeerSource::PeerSharing);
    }

    /// `source` names a peer that was to be forgotten: it stays.
    fn named_by(&mut self, addr: &SocketAddr, source: PeerSource) {
        if self.forget_when_closed.remove(addr) {
            if let Some(p) = self.inner.get_peer_mut(addr) {
                p.source = source;
            }
        }
    }

    /// Mark a peer as a big ledger peer (tests; the governor's requests add
    /// them through [`Self::complete_big_ledger_peer_request`]).
    #[cfg(test)]
    pub fn add_big_ledger_peer(&mut self, addr: SocketAddr) {
        self.big_ledger_peers.insert(addr);
    }

    /// `BigLedgerPeers.belowTarget`'s guards (ouroboros-network 2.1.1.0
    /// `Governor/BigLedgerPeers.hs` L62-93): progress-making actions enabled,
    /// fewer known big ledger peers than `target_known`, no request in
    /// progress, and the retry time reached. Returns the request size,
    /// `target_known - known`.
    pub fn big_ledger_peer_request_due(
        &self,
        now: std::time::Instant,
        target_known: usize,
        enabled: bool,
    ) -> Option<usize> {
        let missing = target_known.saturating_sub(self.big_ledger_peers.len());
        (enabled && missing > 0 && self.big_ledger_peer_requests.due(now)).then_some(missing)
    }

    /// `RootPeers.belowTarget`'s guards (ouroboros-network 2.1.1.0
    /// `Governor/RootPeers.hs` L49-85): fewer root peers than `target`, no request in
    /// progress, and the retry time reached. Returns how many are missing.
    pub fn public_root_request_due(&self, now: std::time::Instant, target: usize) -> Option<usize> {
        let missing = target.saturating_sub(self.root_peer_count());
        (missing > 0 && self.public_root_requests.due(now)).then_some(missing)
    }

    /// `numberOfRootPeers` (`Governor/Types.hs` L1244, L1276): the local roots, the
    /// public roots and the ledger peers, big ones too. A local root that a reload
    /// took out of the topology still counts here.
    fn root_peer_count(&self) -> usize {
        self.inner
            .known_peers()
            .filter(|(addr, _)| self.is_root(addr))
            .count()
    }

    fn is_root(&self, addr: &SocketAddr) -> bool {
        self.big_ledger_peers.contains(addr)
            || self.bootstrap_peer_addrs.contains(addr)
            || self
                .inner
                .get_peer(addr)
                .is_some_and(|p| p.source != PeerSource::PeerSharing)
    }

    fn requests(&mut self, kind: LedgerPeersKind) -> &mut PeerRequests {
        match kind {
            LedgerPeersKind::All => &mut self.public_root_requests,
            LedgerPeersKind::Big => &mut self.big_ledger_peer_requests,
        }
    }

    /// Mark a request as started (`inProgressBigLedgerPeersReq`,
    /// `inProgressPublicRootsReq`).
    pub fn begin_ledger_peer_request(&mut self, kind: LedgerPeersKind) {
        self.requests(kind).in_progress = true;
    }

    /// [`Self::complete_ledger_peer_request`] for big ledger peers.
    #[cfg(test)]
    pub fn complete_big_ledger_peer_request(
        &mut self,
        now: std::time::Instant,
        answer: LedgerPeerAnswer,
    ) -> Vec<SocketAddr> {
        self.complete_ledger_peer_request(LedgerPeersKind::Big, now, answer)
    }

    /// The answer to a request of `kind` (`jobReqBigLedgerPeers`' completion,
    /// `BigLedgerPeers.hs` L164-226, and `jobReqPublicRootPeers`', `RootPeers.hs`
    /// L150-230).
    ///
    /// New peers are the answer minus every local root and every public root
    /// already known (ledger, big ledger, bootstrap, configured): a peer that
    /// is already one of those keeps its class (`PublicRootPeers.mergeG`).
    /// Peers known only through peer sharing take the answer's class: big or
    /// ordinary ledger peers, or, for the public roots answered when the worker has no
    /// source, public roots (never big ledger peers). With no new peer the
    /// backoff grows and the next request waits `2^min n 8` s; otherwise it
    /// waits the answer's TTL. Returns the peers added.
    pub fn complete_ledger_peer_request(
        &mut self,
        kind: LedgerPeersKind,
        now: std::time::Instant,
        answer: LedgerPeerAnswer,
    ) -> Vec<SocketAddr> {
        // The ledger peers' kind, or none for public roots.
        let (addrs, ttl, ledger) = match answer {
            LedgerPeerAnswer::BigLedgerPeers(a, t) => (a, t, Some(LedgerPeersKind::Big)),
            LedgerPeerAnswer::LedgerPeers(a, t) => (a, t, Some(LedgerPeersKind::All)),
            LedgerPeerAnswer::PublicRoots(a, t) => (a, t, None),
        };
        // `BigLedgerPeers.hs` L172-175: the answer minus the local roots
        // and every public root (bootstrap and configured peers, ordinary
        // ledger peers, known big ledger peers). Local and public roots are
        // known with a source other than peer sharing.
        let mut added = Vec::new();
        for addr in addrs.into_iter().map(canonical) {
            if self.is_root(&addr) {
                if ledger.is_none() {
                    self.named_by(&addr, PeerSource::Topology);
                } else if self.forget_when_closed.contains(&addr) && self.add_ledger_peer(addr) {
                    self.named_by(&addr, PeerSource::Ledger);
                }
                continue;
            }
            if let Some(ledger) = ledger {
                // Pool relays are registered by anyone: the ledger-peer
                // address checks (own address, non-public IP, port 0) apply.
                if !self.add_ledger_peer(addr) {
                    continue;
                }
                if let Some(p) = self.inner.get_peer_mut(&addr) {
                    match ledger {
                        LedgerPeersKind::Big => {
                            self.big_ledger_peers.insert(addr);
                        }
                        LedgerPeersKind::All => p.source = PeerSource::Ledger,
                    }
                    added.push(addr);
                }
            } else {
                self.add_config_peer(addr);
                if let Some(p) = self.inner.get_peer_mut(&addr) {
                    p.source = PeerSource::Topology;
                    added.push(addr);
                }
            }
        }
        let r = self.requests(kind);
        r.in_progress = false;
        let wait = if added.is_empty() {
            r.backoffs = r.backoffs.max(0) + 1;
            std::time::Duration::from_secs(1u64 << r.backoffs.min(8))
        } else {
            r.backoffs = 0;
            ttl
        };
        r.retry_at = Some(now + wait);
        self.debug_assert_big_ledger_peers_disjoint();
        added
    }

    /// A request that failed with an exception (`jobReqBigLedgerPeers`' handler,
    /// `BigLedgerPeers.hs` L136-162; `RootPeers.hs` L117-148): the
    /// backoff moves one step the failure way, `min backoffs 0 - 1`, and the
    /// next request waits `2^min |backoffs| 8` s.
    pub fn fail_ledger_peer_request(&mut self, kind: LedgerPeersKind, now: std::time::Instant) {
        let r = self.requests(kind);
        r.in_progress = false;
        r.backoffs = r.backoffs.min(0) - 1;
        let wait = std::time::Duration::from_secs(1u64 << r.backoffs.unsigned_abs().min(8));
        r.retry_at = Some(now + wait);
    }

    /// `BigLedgerPeers.aboveTarget` (`BigLedgerPeers.hs` L229-305): while more
    /// big ledger peers are known than `target_known` and than are
    /// established, forget cold ones (never warm or hot, never one with a
    /// promotion in progress) down to the target. The ones forgotten are the
    /// lowest of `r / (failures + 1)` for a uniform `r` (`coldForgetPolicy`,
    /// `Diffusion/Policies.hs` L191-229). Returns the peers forgotten.
    pub fn forget_big_ledger_peers_above_target(
        &mut self,
        target_known: usize,
        promotions_in_progress: &std::collections::HashSet<SocketAddr>,
        rng: &mut impl rand::RngCore,
    ) -> Vec<SocketAddr> {
        let known = self.big_ledger_peers.len();
        let established: std::collections::HashSet<SocketAddr> = self
            .big_ledger_peers
            .iter()
            .filter(|a| {
                self.inner
                    .get_peer(a)
                    .is_some_and(|p| matches!(p.state, PeerState::Warm | PeerState::Hot))
            })
            .copied()
            .collect();
        if known <= target_known || known <= established.len() {
            return Vec::new();
        }
        let mut available: Vec<(u32, SocketAddr)> = self
            .big_ledger_peers
            .iter()
            .filter(|a| !established.contains(a) && !promotions_in_progress.contains(a))
            .map(|a| {
                let failures = self.inner.get_peer(a).map_or(0, |p| p.failure_count);
                (rng.next_u32() / failures.saturating_add(1), *a)
            })
            .collect();
        available.sort();
        let forget: Vec<SocketAddr> = available
            .into_iter()
            .take(known - target_known)
            .map(|(_, a)| a)
            .collect();
        for a in &forget {
            self.inner.remove_peer(a);
            self.big_ledger_peers.remove(a);
            self.last_failure_at.remove(a);
            self.clear_fail_count_at.remove(a);
        }
        forget
    }

    /// Mark a peer as a bootstrap peer (topology `bootstrapPeers`). Bootstrap
    /// peers are always trustable and satisfy the `UseBootstrapPeers` HAA path
    /// (see [`Self::haa_satisfied`]).
    ///
    /// A bootstrap peer is never a big ledger peer (cardano-diffusion keeps
    /// bootstrap peers in `extraPeers`, which `fromDisjointSets` removes from
    /// the big ledger peers).
    pub fn add_bootstrap_peer(&mut self, addr: SocketAddr) {
        self.big_ledger_peers.remove(&addr);
        self.bootstrap_peer_addrs.insert(addr);
        self.debug_assert_big_ledger_peers_disjoint();
    }

    /// The bootstrap peers of the topology in force are at `addrs`, and their names
    /// resolved to `former` before. An address of neither is a bootstrap peer no longer:
    /// the operator has taken it out. A former one stays until our connection to it ends,
    /// so that other answers of a name server take no trust from the peer we sync from.
    ///
    /// Two differences to cardano-node (cardano-diffusion 1.4.1.0 `Governor/Monitor.hs`):
    ///
    /// - It keeps an established peer that a reload took out in the set as well
    ///   (`nonEstablishedBootstrapPeers`, L432-437). The same reload sets every target to
    ///   0 when the chain is too old, which ends that connection too, and the peer is
    ///   forgotten then. We never give up the connection to a bootstrap peer, so for us
    ///   the peer must stop being one. (cardano-node keeps the connection if it knows no
    ///   peer but bootstrap peers: its state is clean before the targets take effect.)
    /// - A former address may be dialled again there until it is forgotten.
    ///
    /// As there (`monitorLedgerStateJudgement`, L567-590, and the known peers' target of
    /// 0), a peer that is a bootstrap peer no longer does not stay a known one. It is
    /// forgotten once it has no connection, unless it is one of `other_roots`, the
    /// topology's local and public roots, or the ledger or peer sharing names it.
    pub fn retain_bootstrap_peers(
        &mut self,
        addrs: &std::collections::HashSet<SocketAddr>,
        former: &std::collections::HashSet<SocketAddr>,
        other_roots: &std::collections::HashSet<SocketAddr>,
    ) {
        self.forget_when_closed.extend(
            self.bootstrap_peer_addrs
                .difference(addrs)
                .filter(|addr| !self.former_bootstrap_peers.contains(addr)),
        );
        self.forget_when_closed
            .retain(|addr| !addrs.contains(addr) && !other_roots.contains(addr));
        let established: std::collections::HashSet<_> =
            self.established_outbound().into_iter().collect();
        self.bootstrap_peer_addrs.retain(|addr| {
            addrs.contains(addr) || (former.contains(addr) && established.contains(addr))
        });
        self.former_bootstrap_peers = self
            .bootstrap_peer_addrs
            .difference(addrs)
            .copied()
            .collect();
        let closed: Vec<SocketAddr> = self
            .forget_when_closed
            .iter()
            .filter(|addr| !self.conn_states.contains_key(addr))
            .copied()
            .collect();
        for addr in closed {
            self.forget_failed(&addr);
        }
    }

    pub(crate) fn is_bootstrap_peer(&self, addr: &SocketAddr) -> bool {
        self.bootstrap_peer_addrs.contains(addr)
    }

    /// Our connection to the peer has ended.
    fn forget_former_bootstrap_peer(&mut self, addr: &SocketAddr) {
        if self.former_bootstrap_peers.remove(addr) {
            self.bootstrap_peer_addrs.remove(addr);
        }
    }

    /// Whether the topology's bootstrap peers are peers now.
    pub fn bootstrap_peers_in_use(&self) -> bool {
        self.bootstrap_peers_in_use
    }

    /// The bootstrap peers are asked for only while they are required
    /// (cardano-diffusion 1.4.1.0 `PeerSelectionActions.hs` L71-79), and the ones that
    /// are not established are forgotten when they are required no longer
    /// (`Governor/Monitor.hs`, `monitorLedgerStateJudgement`). Whether that changes
    /// anything: the topology's roots have to be published again then.
    pub fn use_bootstrap_peers(
        &mut self,
        required: bool,
        in_flight: &std::collections::HashSet<SocketAddr>,
    ) -> bool {
        if self.bootstrap_peers_in_use == required {
            return false;
        }
        self.bootstrap_peers_in_use = required;
        let forgotten = !required && self.forget_bootstrap_peers(in_flight);
        required || forgotten
    }

    /// Forget the bootstrap peers that are neither established nor in `in_flight`.
    /// Whether there was one.
    fn forget_bootstrap_peers(
        &mut self,
        in_flight: &std::collections::HashSet<SocketAddr>,
    ) -> bool {
        let gone: Vec<SocketAddr> = self
            .bootstrap_peer_addrs
            .iter()
            .filter(|addr| !in_flight.contains(addr))
            .filter(|addr| {
                self.inner
                    .get_peer(addr)
                    .is_none_or(|p| p.state == PeerState::Cold)
            })
            .copied()
            .collect();
        for addr in &gone {
            self.forget_failed(addr);
        }
        !gone.is_empty()
    }

    /// A reload brings other `bootstrapPeers`: the old ones are forgotten, unless they
    /// are established (`Governor/Monitor.hs`, `monitorBootstrapPeersFlag`).
    pub fn forget_replaced_bootstrap_peers(&mut self) {
        self.forget_bootstrap_peers(&Default::default());
    }

    /// The new `bootstrapPeers` of a reload are in force.
    pub fn bootstrap_peers_changed(&mut self) {
        self.bootstrap_peers_changes += 1;
    }

    pub fn bootstrap_peers_changes(&self) -> u64 {
        self.bootstrap_peers_changes
    }

    /// `publicRootBackoffs = 0`, `publicRootRetryTime = now`.
    pub fn ask_for_public_roots_now(&mut self) {
        self.public_root_requests.backoffs = 0;
        self.public_root_requests.retry_at = None;
    }

    /// Read-only view of all known big-ledger peers.
    ///
    /// Consumed by the governor to enforce
    /// `target_warm_big_ledger`/`target_hot_big_ledger` minimums separately
    /// from the aggregate peer targets.
    pub fn big_ledger_peers(&self) -> &std::collections::HashSet<SocketAddr> {
        &self.big_ledger_peers
    }

    /// The peer has no connection any more.
    fn forget_connections(&mut self, addr: &SocketAddr) {
        self.conn_states.remove(addr);
        self.acquired.remove(addr);
        self.forget_former_bootstrap_peer(addr);
        if self.forget_when_closed.contains(addr) {
            self.forget_failed(addr);
        }
    }

    /// The connections that this peer has with us serve the peer only: they cannot be
    /// acquired, and the peer is not adopted.
    pub fn inbound_is_unidirectional(&mut self, addr: &SocketAddr) {
        if let Some(state) = self.conn_states.get_mut(addr) {
            *state = ConnectionState::InboundIdle(DataFlow::Unidirectional);
        }
    }

    /// Our governor has this peer from now on, over whichever connection. One that is not
    /// known was forgotten while it was dialled, and does not come back as a root.
    pub fn peer_established(&mut self, addr: &SocketAddr) {
        if self.inner.get_peer(addr).is_none() {
            self.inner.add_peer(*addr, PeerSource::PeerSharing);
        }
        self.inner.promote_to_warm(addr);
        self.fresh_inbound.remove(addr);
    }

    /// Our governor has taken the connection that this peer opened. The peer can be had at
    /// its address: `setSuccessfulConnectionFlag` (ouroboros-network 2.1.1.0
    /// `Governor/EstablishedPeers.hs` L607).
    pub fn connection_acquired(&mut self, addr: &SocketAddr) {
        self.peer_established(addr);
        self.inner.peer_reached(addr);
        self.acquired.insert(*addr);
    }

    /// Whether our governor has this peer.
    pub fn is_established(&self, addr: &SocketAddr) -> bool {
        self.inner
            .get_peer(addr)
            .is_some_and(|p| matches!(p.state, PeerState::Warm | PeerState::Hot))
    }

    /// Keep some of the peers that dialled us, also once their connection has ended.
    /// Returns how many.
    ///
    /// As cardano-node ("light peer sharing", ouroboros-network 2.1.1.0
    /// `Governor/KnownPeers.hs` L96-143): with peer sharing on, and while fewer than
    /// `target` peers are known, every 60 s up to 10 of those whose duplex connection is
    /// 15 minutes old. So they never take another peer's place. It tosses a coin between
    /// this and asking peers for addresses, and tosses again at its next step; here both
    /// go on side by side. A peer that is adopted is cold: whether we use its connection
    /// is the governor's choice, as for any peer it knows.
    pub fn adopt_inbound_peers(&mut self, now: std::time::Instant, target: usize) -> usize {
        use rand::seq::IteratorRandom as _;
        if !self.config.peer_sharing_enabled || self.next_adoption.is_some_and(|at| now < at) {
            return 0;
        }
        let known = self
            .inner
            .total_peers()
            .saturating_sub(self.big_ledger_peers.len());
        let room = target.saturating_sub(known).min(MAX_ADOPTED_AT_ONCE);
        let fresh = self.fresh_inbound_set(now);
        let adopted = self
            .conn_states
            .iter()
            .filter(|(_, state)| {
                matches!(
                    state,
                    ConnectionState::InboundIdle(DataFlow::Duplex)
                        | ConnectionState::InboundState(DataFlow::Duplex)
                )
            })
            .map(|(addr, _)| *addr)
            .filter(|addr| self.inner.get_peer(addr).is_none() && !fresh.contains(addr))
            .choose_multiple(&mut rand::rng(), room);
        for addr in &adopted {
            self.inner.add_peer(*addr, PeerSource::PeerSharing);
            self.inner.peer_reached(addr);
        }
        if !adopted.is_empty() {
            self.next_adoption = Some(now + ADOPTION_INTERVAL);
        }
        adopted.len()
    }

    /// The state of a peer's connection as cardano-node counts it.
    ///
    /// When the governor promotes a peer over a connection which that peer opened,
    /// the connection manager acquires it (`acquireOutboundConnection`,
    /// ouroboros-network 2.1.1.0 `ConnectionManager/Core.hs` L1335-1367:
    /// `InboundState Duplex` becomes `DuplexState`), and the peer is in the
    /// governor's established set from then on.
    fn connection_state(&self, addr: &SocketAddr) -> Option<ConnectionState> {
        let state = *self.conn_states.get(addr)?;
        let acquired = matches!(
            state,
            ConnectionState::InboundIdle(DataFlow::Duplex)
                | ConnectionState::InboundState(DataFlow::Duplex)
        ) && self.acquired.contains(addr);
        Some(if acquired {
            ConnectionState::DuplexConn
        } else {
            state
        })
    }

    fn connection_states(&self) -> impl Iterator<Item = ConnectionState> + '_ {
        self.conn_states
            .keys()
            .filter_map(|addr| self.connection_state(addr))
    }

    /// Mark a peer as connected.
    ///
    /// Sets the connection state to `OutboundIdle(Duplex)` or
    /// `InboundIdle(Duplex)` depending on direction; see
    /// [`Self::inbound_is_unidirectional`].
    ///
    /// Only a peer that we dialled is established by it. One that dialled us stays what it
    /// was to our governor: unknown, or cold. cardano-node's governor learns of an inbound
    /// connection in two ways only, [`Self::adopt_inbound_peers`] and its own promotion of
    /// a peer it knows, which then takes that connection
    /// ([`Self::connection_acquired`]).
    pub fn peer_connected(&mut self, addr: &SocketAddr, direction: ConnectionDirection) {
        if direction == ConnectionDirection::Outbound {
            self.peer_established(addr);
        }
        let state = match direction {
            ConnectionDirection::Outbound => ConnectionState::OutboundIdle(DataFlow::Duplex),
            ConnectionDirection::Inbound => ConnectionState::InboundIdle(DataFlow::Duplex),
        };
        self.conn_states.insert(*addr, state);
        // Track inbound-duplex arrival for the maturation gate (#703 fix B).
        // Outbound peers always enter via known-topology / ledger / DNS
        // sources, so they have already had time to be evaluated.  Inbound
        // peers can arrive from anywhere on the public internet and need
        // the 15-min cooling-off before becoming eligible for hot
        // promotion.  Local-root inbound peers are exempt — the topology
        // file is the operator's trusted whitelist and hot_valency must be
        // honoured immediately.
        if direction == ConnectionDirection::Inbound
            && !self
                .local_root_groups
                .iter()
                .any(|g| g.addrs.iter().any(|a| a == addr))
        {
            self.fresh_inbound
                .entry(*addr)
                .or_insert_with(std::time::Instant::now);
        }
    }

    /// Mark a peer as disconnected.
    ///
    /// Demotes the peer to cold and removes connection state. Also emits
    /// `GsmEvent::PeerDisconnected` to the GSM actor (if wired) so that
    /// the LoE and GDD peer tracking are updated.
    ///
    /// Mirrors Haskell's `ConnectionState::TerminatedState` transition.
    /// On the governor side this is the `PeerCooling → PeerCold`
    /// completion (matching `cooling_to_cold`). For paths that bypass
    /// `mark_terminating` (e.g. remote-initiated TCP close detected by
    /// `cleanup_dead_connections`, or peer-forget without prior
    /// terminating), the underlying `demote_to_cold` accepts every
    /// transition source (Warm/Hot/Cooling/Cold), so this is robust
    /// against the entry path.
    pub fn peer_disconnected(&mut self, addr: &SocketAddr) {
        // Fast path: if the peer is in Cooling (mark_terminating was
        // called first), this completes the Cooling → Cold transition
        // cleanly. Otherwise (e.g. detected from cleanup_dead_connections
        // without a prior governor-initiated mark_terminating),
        // demote_to_cold handles Hot/Warm → Cold directly.
        if !self.inner.cooling_to_cold(addr) {
            self.inner.demote_to_cold(addr);
        }
        self.forget_connections(addr);
        // Clear any fresh-inbound tracking — if they reconnect we restart
        // the maturation window cleanly.
        self.fresh_inbound.remove(addr);
        // Notify the GSM actor so it can deregister the peer from density tracking.
        if let Some(ref tx) = self.gsm_event_tx {
            if let Err(e) = tx.try_send(crate::gsm::GsmEvent::PeerDisconnected { addr: *addr }) {
                tracing::debug!(%addr, "GSM PeerDisconnected event dropped: {e}");
            }
        }
    }

    /// Record a connection failure.
    ///
    /// Applies exponential backoff via `PeerInfo::record_failure()`. For
    /// non-root peers (Ledger, PeerSharing), permanently removes the peer
    /// on the failure after `MAX_COLD_PEER_FAILURES` consecutive ones, matching
    /// Haskell's `policyMaxConnectionRetries = 5` forget policy.
    ///
    /// Topology and Dns peers are never forgotten — they are retried
    /// indefinitely at the 160s backoff cap (matching Haskell local/public
    /// root peer behaviour).
    ///
    /// Repeat calls within [`PEER_FAILURE_COLLAPSE_WINDOW`] collapse into the
    /// first: one teardown can be reported by both the protocol task and the
    /// dead-connection GC, and Haskell backs off per connection *attempt* (#908).
    pub fn peer_failed(&mut self, addr: &SocketAddr) {
        self.record_end(addr, None);
    }

    /// The peer could not be promoted because of the connection that it has with us. That
    /// counts like a failed dial, and the connection stays the peer's.
    pub fn acquisition_failed(&mut self, addr: &SocketAddr) {
        self.fail_but_stay_connected(addr, Self::peer_failed);
    }

    /// The connection that our governor had with this peer has failed, and the peer has
    /// another one with us, which stays the peer's.
    pub fn established_peer_lost(&mut self, addr: &SocketAddr, last_run: std::time::Duration) {
        self.fail_but_stay_connected(addr, |pm, a| pm.established_peer_failed(a, last_run));
    }

    fn fail_but_stay_connected(
        &mut self,
        addr: &SocketAddr,
        fail: impl FnOnce(&mut Self, &SocketAddr),
    ) {
        let state = self.conn_states.get(addr).copied();
        fail(self, addr);
        if let Some(state) = state {
            self.conn_states.insert(*addr, state);
        }
    }

    /// The connection of an established peer has failed. That counts like a failed
    /// dial, but the delay before the next one does not grow: 10 s
    /// (`repromoteErrorDelay`), or `last_run` if that is more, the delay that a protocol
    /// which had ended asks for, plus 0.1 to 4 s, however often it has happened
    /// (ouroboros-network 2.1.1.0 `Governor/Monitor.hs` L146-201; the delay that
    /// doubles is `Governor/EstablishedPeers.hs` L525-530, for a dial).
    pub fn established_peer_failed(&mut self, addr: &SocketAddr, last_run: std::time::Duration) {
        let fuzz = rand::Rng::random_range(&mut rand::rng(), 0.1..4.0);
        let delay = REPROMOTE_ERROR_DELAY.max(last_run) + std::time::Duration::from_secs_f64(fuzz);
        self.record_end(addr, Some(delay));
    }

    /// `delay`: before the next dial, if not the one that grows with the count.
    fn record_end(&mut self, addr: &SocketAddr, delay: Option<std::time::Duration>) {
        if !self.count_failure(addr) {
            // Same teardown, second reporter — the backoff and forget
            // accounting have already been applied for this attempt.
            // Still ensure the peer is out of the established pool.
            self.forget_connections(addr);
            self.inner.demote_to_cold(addr);
            return;
        }

        self.forget_connections(addr);
        if self.failed_too_often(addr) {
            self.forget_failed(addr);
        } else {
            self.inner.demote_to_cold(addr);
            if let (Some(delay), Some(peer)) = (delay, self.inner.get_peer_mut(addr)) {
                peer.next_connect_after = Some(std::time::Instant::now() + delay);
            }
        }
    }

    /// When the governor may dial `addr` again, read back from what it goes by
    /// (`peers_eligible_to_connect`). cardano-node logs the same
    /// (`KnownPeers.lookupConnectTime` in ouroboros-network 2.1.1.0
    /// `Governor/EstablishedPeers.hs`, `jobPromoteColdPeer`).
    pub fn next_dial(&self, addr: &SocketAddr) -> NextDial {
        let Some(peer) = self.inner.get_peer(addr) else {
            return NextDial::default();
        };
        let now = std::time::Instant::now();
        let wait = peer
            .next_connect_after
            .and_then(|at| at.checked_duration_since(now));
        NextDial {
            delay_secs: wait.map(|w| (w.as_secs_f64() * 10.0).round() / 10.0),
            failures: Some(peer.failure_count),
        }
    }

    /// Whether the failures counted so far are too many for the peer to stay
    /// known. `KnownPeers.reportFailures` (ouroboros-network 2.1.1.0
    /// `State/KnownPeers.hs` L452-505): the peer is forgotten when its count
    /// BEFORE the last failure had already reached `policyMaxConnectionRetries`
    /// (5) — on the sixth failure in a row — unless it is a local or public root.
    pub fn failed_too_often(&self, addr: &SocketAddr) -> bool {
        self.inner.get_peer(addr).is_some_and(|p| {
            p.failure_count > MAX_COLD_PEER_FAILURES
                && !matches!(p.source, PeerSource::Topology | PeerSource::Dns)
        })
    }

    /// Remove a peer that [`Self::failed_too_often`] from the known set. It will
    /// only re-appear if re-discovered via ledger or peer sharing.
    pub fn forget_failed(&mut self, addr: &SocketAddr) {
        self.inner.remove_peer(addr);
        // #879: keep the BLP/bootstrap address sets in sync with the peer
        // table. Leaving a forgotten peer in `big_ledger_peers` bloats the
        // set with stale entries that mis-feed `is_big_ledger_peer` and the
        // demote-exclusion set.
        self.big_ledger_peers.remove(addr);
        self.bootstrap_peer_addrs.remove(addr);
        self.former_bootstrap_peers.remove(addr);
        self.forget_when_closed.remove(addr);
        self.last_failure_at.remove(addr);
        self.clear_fail_count_at.remove(addr);
    }

    /// Count a failure of a peer: its fail count, the backoff that follows from
    /// it. The peer keeps its state, and is not forgotten: it
    /// may have another connection. `false`: this teardown is counted already.
    pub fn count_failure(&mut self, addr: &SocketAddr) -> bool {
        let now = std::time::Instant::now();
        if let Some(&last) = self.last_failure_at.get(addr) {
            if now.duration_since(last) < PEER_FAILURE_COLLAPSE_WINDOW {
                return false;
            }
        }
        // Bound the map: entries older than the collapse window carry no
        // information, and cold-churn `ForgetPeer` removes peers via
        // `inner.remove_peer` without passing through here.
        if self.last_failure_at.len() > 1_024 {
            self.last_failure_at
                .retain(|_, &mut t| now.duration_since(t) < PEER_FAILURE_COLLAPSE_WINDOW);
        }
        self.last_failure_at.insert(*addr, now);

        // A failure also drops a pending clear of the count
        // (`KnownPeers.incrementFailCount`).
        self.clear_fail_count_at.remove(addr);
        if let Some(peer) = self.inner.get_peer_mut(addr) {
            peer.record_failure();
        }
        true
    }

    /// A peer has got or lost one of two connections. `ours`: one that we opened
    /// is there, `theirs`: one that the peer opened. Both together count as
    /// Haskell's `DuplexState`. Whether the one that is left is idle or active is
    /// not kept: nothing that reads the state tells them apart.
    pub fn connections_changed(&mut self, addr: &SocketAddr, ours: bool, theirs: bool) {
        if let Some(state) = self.conn_states.get_mut(addr) {
            *state = match (ours, theirs) {
                (true, true) => ConnectionState::DuplexConn,
                (true, false) => ConnectionState::OutboundIdle(DataFlow::Duplex),
                (false, _) => ConnectionState::InboundIdle(DataFlow::Duplex),
            };
        }
        // As a peer that we dialled first.
        if ours {
            self.fresh_inbound.remove(addr);
        } else {
            self.forget_former_bootstrap_peer(addr);
        }
    }

    /// Our governor has given the peer up and the peer keeps its connection:
    /// `DuplexState` becomes `InboundState Duplex` (`ConnectionManager/Core.hs`
    /// L1968-1986), and the peer is cold. It counts as outbound again when it is promoted
    /// again.
    pub fn outbound_released(&mut self, addr: &SocketAddr) {
        self.acquired.remove(addr);
        self.inner.demote_to_cold(addr);
        self.connections_changed(addr, false, true);
    }

    /// Transition an outbound idle connection to active (initiator protocols running).
    ///
    /// Called when promoting warm → hot on an outbound connection.
    /// `OutboundIdle(Duplex)` → `OutboundDup`, `OutboundIdle(Unidirectional)` → `OutboundUni`.
    pub fn mark_outbound_active(&mut self, addr: &SocketAddr) {
        if let Some(state) = self.conn_states.get(addr) {
            let new_state = match state {
                ConnectionState::OutboundIdle(DataFlow::Duplex) => ConnectionState::OutboundDup,
                ConnectionState::OutboundIdle(DataFlow::Unidirectional) => {
                    ConnectionState::OutboundUni
                }
                // Already active or duplex — leave unchanged.
                _ => return,
            };
            self.conn_states.insert(*addr, new_state);
        }
    }

    /// Transition an inbound idle connection to active (responder protocols running).
    ///
    /// Called when promoting warm → hot on an inbound connection.
    /// `InboundIdle(df)` → `InboundState(df)`.
    pub fn mark_inbound_active(&mut self, addr: &SocketAddr) {
        if let Some(state) = self.conn_states.get(addr) {
            let new_state = match state {
                ConnectionState::InboundIdle(df) => ConnectionState::InboundState(*df),
                _ => return,
            };
            self.conn_states.insert(*addr, new_state);
        }
    }

    /// Transition a connection to terminating state.
    ///
    /// Called before `conn.shutdown()` during demotion to cold or cleanup.
    /// The connection will be removed via `peer_disconnected()` after shutdown.
    ///
    /// Mirrors Haskell's `ConnectionState::TerminatingState` transition. The
    /// outbound governor's analogue (`PeerStatus::PeerCooling`) is set
    /// here on the `PeerManager` side so `updateUnlessCoolingOrCold`
    /// blocks re-promotion while the shutdown is in flight. The
    /// `PeerCooling → PeerCold` transition fires later in
    /// `peer_disconnected`, which mirrors Haskell's
    /// `TerminatingState → TerminatedState`.
    pub fn mark_terminating(&mut self, addr: &SocketAddr) {
        if self.conn_states.contains_key(addr) {
            self.conn_states
                .insert(*addr, ConnectionState::TerminatingConn);
        }
        // Hot/Warm → Cooling (governor view). No-op for peers that
        // are already in Cold or Cooling (e.g. forget-peer path that
        // hit a previously-failed cold peer).
        self.inner.demote_to_cooling(addr);
    }

    /// Check if a connection is inbound (for directing state transitions).
    pub fn is_inbound(&self, addr: &SocketAddr) -> bool {
        self.conn_states
            .get(addr)
            .and_then(|s| s.provenance())
            .is_some_and(|p| p == Provenance::Inbound)
    }

    /// Record a handshake RTT measurement.
    pub fn record_handshake_rtt(&mut self, addr: &SocketAddr, rtt_ms: f64) {
        if let Some(peer) = self.inner.get_peer_mut(addr) {
            peer.update_latency(rtt_ms);
        }
    }

    /// Record a measured BlockFetch throughput sample (bytes/second) for a peer
    /// — the bandwidth half of the GSV estimate used to pick the fetch peer.
    pub fn update_peer_fetch_bandwidth(&mut self, addr: &SocketAddr, bytes_per_sec: f64) {
        self.inner.update_fetch_bandwidth(addr, bytes_per_sec);
    }

    /// Record `bytes` delivered by a completed BlockFetch range — the
    /// `fetchynessBytes` metric that ranks hot-demotion candidates while
    /// bulk-syncing (#909).
    pub fn record_peer_fetched_bytes(&mut self, addr: &SocketAddr, bytes: u64) {
        self.inner.record_fetched_bytes(addr, bytes);
    }

    /// Rolling-window bytes fetched from a peer (Haskell `fetchynessBytes`).
    pub fn peer_fetchyness_bytes(&self, addr: &SocketAddr) -> u64 {
        self.inner.get_fetchyness_bytes(addr)
    }

    /// Whether no peer in `others` is known to serve blocks faster
    /// than `addr`.
    pub fn is_fastest_fetch_peer(&self, addr: &SocketAddr, others: &[SocketAddr]) -> bool {
        self.inner.is_fastest_fetch_peer(addr, others)
    }

    /// Collect current EWMA latency values (ms) for all connected peers
    /// (warm or hot) that have at least one RTT measurement.
    pub fn connected_peer_latencies(&self) -> Vec<f64> {
        use dugite_network::peer::PeerState;
        self.inner
            .peers_in_state(PeerState::Warm)
            .iter()
            .chain(self.inner.peers_in_state(PeerState::Hot).iter())
            .filter_map(|addr| self.inner.get_peer(addr).and_then(|p| p.latency_ms))
            .collect()
    }

    // ─── Counting ───

    pub fn cold_peer_count(&self) -> usize {
        self.inner.count_by_state(PeerState::Cold)
    }
    pub fn warm_peer_count(&self) -> usize {
        self.inner.count_by_state(PeerState::Warm)
    }
    pub fn hot_peer_count(&self) -> usize {
        self.inner.count_by_state(PeerState::Hot)
    }
    /// The peers with a connection, whoever opened it. Those that dialled us and that our
    /// governor does not have are not among the warm and hot ones.
    pub fn connected_peer_count(&self) -> usize {
        self.conn_states.len()
    }
    /// Count outbound connections (including DuplexConn, which counts as both).
    pub fn outbound_peer_count(&self) -> usize {
        self.connection_states()
            .filter(|s| {
                matches!(
                    s,
                    ConnectionState::OutboundIdle(_)
                        | ConnectionState::OutboundUni
                        | ConnectionState::OutboundDup
                        | ConnectionState::DuplexConn
                )
            })
            .count()
    }
    /// Count inbound connections (including DuplexConn, which counts as both).
    pub fn inbound_peer_count(&self) -> usize {
        self.connection_states()
            .filter(|s| {
                matches!(
                    s,
                    ConnectionState::InboundIdle(_)
                        | ConnectionState::InboundState(_)
                        | ConnectionState::DuplexConn
                )
            })
            .count()
    }
    /// Count duplex connections (negotiated Duplex DataFlow or in DuplexConn state).
    pub fn duplex_peer_count(&self) -> usize {
        self.connection_states()
            .filter(|s| s.data_flow() == Some(DataFlow::Duplex))
            .count()
    }

    /// Compute aggregated connection manager counters matching Haskell's
    /// `ConnectionManagerCounters`.
    pub fn connection_manager_counters(&self) -> ConnectionManagerCounters {
        self.connection_states().map(|s| s.to_counters()).sum()
    }
    pub fn active_big_ledger_peer_count(&self) -> usize {
        // Haskell HAA: `activeNumBigLedgerPeers >= minNumberOfBigLedgerPeers`
        // counts ACTIVE (hot) big-ledger connections only — a warm BLP is
        // established but not serving ChainSync and gives no availability
        // guarantee (audit gsm-07/blockfetch-08).
        self.big_ledger_peers
            .iter()
            .filter(|addr| {
                self.inner
                    .get_peer(addr)
                    .is_some_and(|p| p.state == PeerState::Hot)
            })
            .count()
    }

    /// The addresses of every configured local root (topology `localRoots`),
    /// trustable or not.
    fn local_root_addrs(&self) -> std::collections::HashSet<SocketAddr> {
        self.local_root_groups
            .iter()
            .flat_map(|g| g.addrs.iter().copied())
            .collect()
    }

    /// Haskell `trustableLocalRootSet` (cardano-diffusion 1.4.1.0
    /// `LocalRootPeers.trustableKeysSet`): the addresses of the local-root
    /// groups configured with `trustable: true`. A local root without it is
    /// NOT trusted.
    fn trustable_local_root_addrs(&self) -> std::collections::HashSet<SocketAddr> {
        self.local_root_groups
            .iter()
            .filter(|g| g.trustable)
            .flat_map(|g| g.addrs.iter().copied())
            .collect()
    }

    /// Haskell's `PeerTrustable` of a peer we have hot protocols with: whether
    /// it is a trustable local root.
    pub(crate) fn is_trustable_local_root(&self, addr: &SocketAddr) -> bool {
        self.local_root_groups
            .iter()
            .any(|g| g.trustable && g.addrs.contains(addr))
    }

    /// The trusted external peer set: bootstrap peers ∪ trustable local roots
    /// (Haskell `viewEstablishedBootstrapPeers ∪ trustableLocalRootSet`; the
    /// governor's sensitive-state set is the same, cardano-diffusion 1.4.1.0
    /// `Governor/Monitor.hs` L656-659: bootstrap peers `<>`
    /// `clampToTrustable localRootPeers`).
    ///
    /// This is the set `haa_satisfied`'s bootstrap branch checks its closure
    /// against, and the set the sync-time clamp keeps while it holds
    /// (`BootstrapPeersOnly::allowed`): the two must stay in
    /// lockstep or the HAA closure becomes unsatisfiable again.
    pub fn trusted_peer_addrs(&self) -> std::collections::HashSet<SocketAddr> {
        let mut trusted = self.trustable_local_root_addrs();
        trusted.extend(self.bootstrap_peer_addrs.iter().copied());
        trusted
    }

    /// Whether `addr` is an OUTBOUND connection (Haskell's outbound governor
    /// only tracks connections it established or acquired; other peers that
    /// connected TO us are not in its `establishedPeers`).
    pub(crate) fn is_outbound_conn(&self, addr: &SocketAddr) -> bool {
        matches!(
            self.connection_state(addr),
            Some(
                ConnectionState::OutboundIdle(_)
                    | ConnectionState::OutboundUni
                    | ConnectionState::OutboundDup
                    | ConnectionState::DuplexConn
            )
        )
    }

    /// OUTBOUND established (warm + hot) peers.
    fn established_outbound(&self) -> Vec<SocketAddr> {
        let mut established = self.inner.peers_in_state(PeerState::Warm);
        established.extend(self.inner.peers_in_state(PeerState::Hot));
        established
            .into_iter()
            .filter(|a| self.is_outbound_conn(a))
            .collect()
    }

    /// Haskell `viewEstablishedPeers` as `outboundConnectionsState` receives
    /// it: the outbound governor's established peers MINUS the established
    /// big-ledger peers (ouroboros-network 2.1.1.0
    /// `PeerSelection/Governor/Types.hs` L1251, L1315 `establishedPeersSet =
    /// establishedSet Set.\\ establishedBigLedgerPeersSet`). Haskell keeps
    /// local roots and big-ledger peers disjoint, so a big-ledger address
    /// that is also a local root counts as a local root and stays in.
    fn view_established_peers(&self) -> Vec<SocketAddr> {
        let local_roots = self.local_root_addrs();
        self.established_outbound()
            .into_iter()
            .filter(|a| !self.big_ledger_peers.contains(a) || local_roots.contains(a))
            .collect()
    }

    /// The set of OUTBOUND established (warm + hot) peers that are NOT in
    /// the trusted set ([`Self::trusted_peer_addrs`]), big-ledger peers
    /// included.
    ///
    /// The governor's self-healing demotion sweep (#920) demotes exactly
    /// these while the sync-time clamp holds, which is only while bootstrap
    /// peers are required (`BootstrapPeersOnly::allowed`). The HAA
    /// bootstrap branch's clause (b) is this set without the big-ledger peers
    /// (Haskell `viewEstablishedPeers` excludes them): it fails if and only if
    /// this set has a member that is not a big-ledger peer.
    ///
    /// Used both by the per-tick governor enforcement (which demotes every
    /// entry straight to Cold while the sync-time clamp holds — see
    /// `Governor::compute_actions_with_blp`), see `bootstrap_peers.rs`.
    pub fn untrusted_established_outbound(&self) -> Vec<SocketAddr> {
        let trusted = self.trusted_peer_addrs();
        self.established_outbound()
            .into_iter()
            .filter(|a| !trusted.contains(a))
            .collect()
    }

    /// The outbound established peers that are no bootstrap peers, trustable local roots
    /// included: what has to end before a node whose chain has become too old connects
    /// again (cardano-diffusion 1.4.1.0 `Governor/Monitor.hs`,
    /// `waitForSystemToQuiesce`, when the local roots are empty).
    pub fn established_but_bootstrap_peers(&self) -> std::collections::HashSet<SocketAddr> {
        self.established_outbound()
            .into_iter()
            .filter(|a| !self.bootstrap_peer_addrs.contains(a))
            .collect()
    }

    /// Replace the topology's association-mode inputs, `useLedgerAfterSlot`
    /// and `bootstrapPeers`, after a topology reload (SIGHUP); the next
    /// [`Self::association_mode`] reads them.
    pub fn set_topology_association_inputs(
        &mut self,
        use_ledger_peers: UseLedgerPeers,
        use_bootstrap_peers: UseBootstrapPeers,
    ) {
        self.config.use_ledger_peers = use_ledger_peers;
        self.config.use_bootstrap_peers = use_bootstrap_peers;
    }

    /// The HAA association mode, derived from the configuration exactly as
    /// Haskell `readAssociationMode` derives it — see
    /// [`read_association_mode`]. The topology inputs follow a SIGHUP reload
    /// ([`Self::set_topology_association_inputs`]).
    pub fn association_mode(&self) -> AssociationMode {
        read_association_mode(
            self.config.use_ledger_peers,
            self.config.peer_sharing_enabled,
            self.config.use_bootstrap_peers,
        )
    }

    /// Honest-Availability-Assumption satisfaction (Haskell
    /// `outboundConnectionsState` → `TrustedStateWithExternalPeers`).
    ///
    /// Mirrors Haskell's INDEPENDENT case split over `(associationMode,
    /// bootstrapPeersFlag, consensusMode)` — cardano-diffusion 1.4.1.0
    /// (cardano-node 11.2.4)
    /// `Cardano/Network/PeerSelection/Governor/Types.hs` L59-118
    /// `outboundConnectionsState`. The branches are genuinely alternative
    /// code paths, NOT layered AND/OR clauses (#933). The association mode is
    /// DERIVED from the configuration ([`Self::association_mode`], Haskell
    /// `readAssociationMode`), never configured directly:
    ///
    /// - `(LocalRootsOnly, _, _)` — no ledger peers, peer sharing off and no
    ///   (or an empty list of) bootstrap peers: a block producer or a hidden
    ///   relay. Satisfied iff `viewEstablishedPeers ⊆ trustableLocalRootSet`
    ///   — every outbound established peer (big-ledger peers aside) is a
    ///   TRUSTABLE local root. Vacuously true with no established peer, as
    ///   Haskell's `Set.isSubsetOf` is. See
    ///   [`Self::haa_satisfied_local_roots_only`].
    /// - `(Unrestricted, UseBootstrapPeers{}, _)` — bootstrap peers
    ///   configured, EITHER consensus mode: `viewEstablishedPeers ⊆
    ///   bootstrap ∪ trustable local roots` AND ≥1 hot outbound bootstrap
    ///   peer — see [`Self::haa_satisfied_via_bootstrap`].
    /// - `(Unrestricted, DontUseBootstrapPeers, PraosMode)` →
    ///   `UntrustedState`, unconditionally — and SILENTLY: this is normal
    ///   cardano-node operation (nothing in Haskell warns here), see #931.
    /// - `(Unrestricted, DontUseBootstrapPeers, GenesisMode)` → satisfied
    ///   iff ≥ `min_active_blp` ACTIVE (hot) big-ledger peers, and NOTHING
    ///   else — Haskell's branch reads only `activeNumBigLedgerPeers`,
    ///   ignoring `viewEstablishedPeers` and local-root trust completely
    ///   (big-ledger peers ARE the trust source in this mode).
    pub fn haa_satisfied(&self, min_active_blp: usize) -> bool {
        // bootstrapPeersFlag ≙ topology `bootstrapPeers` as configured;
        // consensusMode ≙ the startup mirror set by `set_genesis_mode`.
        let use_bootstrap_peers = matches!(
            self.config.use_bootstrap_peers,
            UseBootstrapPeers::UseBootstrapPeers { .. }
        );
        match (
            self.association_mode(),
            use_bootstrap_peers,
            self.genesis_mode(),
        ) {
            // (LocalRootsOnly, _, _)
            (AssociationMode::LocalRootsOnly, _, _) => self.haa_satisfied_local_roots_only(),
            // (Unrestricted, UseBootstrapPeers{}, _)
            (AssociationMode::Unrestricted, true, _) => self.haa_satisfied_via_bootstrap(),
            // (Unrestricted, DontUseBootstrapPeers, PraosMode) →
            // UntrustedState. Silent — Haskell treats this as normal
            // operation; at most a throttled debug for observability.
            (AssociationMode::Unrestricted, false, false) => {
                if self.haa_warn_permitted() {
                    tracing::debug!(
                        "HAA not satisfied: Praos mode without bootstrap \
                         peers is UntrustedState unconditionally (Haskell \
                         outboundConnectionsState — normal, silent)"
                    );
                }
                false
            }
            // (Unrestricted, DontUseBootstrapPeers, GenesisMode) →
            // active-BLP quorum only.
            (AssociationMode::Unrestricted, false, true) => {
                self.active_big_ledger_peer_count() >= min_active_blp
            }
        }
    }

    /// The `active_blp_count` the SyncStatus emitter (`node/mod.rs`) sends the
    /// GSM: at least [`gsm_min_active_blp`], its gate from PreSyncing to Syncing, if
    /// and only if [`Self::haa_satisfied`] holds (Haskell
    /// `TrustedStateWithExternalPeers`). Else the active big ledger peers, but never
    /// so many that the gate opens: outside the Genesis branch of the HAA no number
    /// of them does (a Praos relay has five and is in `UntrustedState`).
    pub fn gsm_active_blp_signal(&self, min_active_blp: usize) -> usize {
        let gate = gsm_min_active_blp(min_active_blp);
        if self.haa_satisfied(min_active_blp) {
            gate
        } else {
            self.active_big_ledger_peer_count().min(gate - 1)
        }
    }

    /// The `(LocalRootsOnly, _, _)` branch of [`Self::haa_satisfied`]:
    /// Haskell `viewEstablishedPeers `Set.isSubsetOf` trustableLocalRootSet`.
    fn haa_satisfied_local_roots_only(&self) -> bool {
        let trustable = self.trustable_local_root_addrs();
        self.view_established_peers()
            .iter()
            .all(|a| trustable.contains(a))
    }

    /// The `(Unrestricted, UseBootstrapPeers{}, _)` branch of
    /// [`Self::haa_satisfied`]: every OUTBOUND established (warm+hot) peer
    /// must be in `bootstrap ∪ trustable local roots` (Haskell
    /// `viewEstablishedPeers ⊆ viewEstablishedBootstrapPeers <>
    /// trustableLocalRootSet`, big-ledger peers aside) AND at least one hot
    /// outbound BOOTSTRAP peer must exist (Haskell `not (Set.null
    /// viewActiveBootstrapPeers)`).
    ///
    /// Carries the #931 clamp-gated clause (a)/(b) failure diagnostics —
    /// they only ever made sense in this branch (the clamp exists exactly
    /// when this branch's closure is being enforced by the governor).
    fn haa_satisfied_via_bootstrap(&self) -> bool {
        // Trusted external set = bootstrap peers ∪ trustable local roots
        // (Haskell `viewEstablishedBootstrapPeers ∪ trustableLocalRootSet`).
        // Kept in lockstep with the governor's sync-time trusted-only clamp
        // via the shared `trusted_peer_addrs()` — see that method's docs.
        let trusted = self.trusted_peer_addrs();
        // Haskell `outboundConnectionsState` assesses only OUTBOUND-initiated
        // connections — peers that connect TO us (inbound) are not part of
        // the honest-availability assessment of our own chain. Without this
        // restriction an inbound peer (e.g. a downstream node) flaps the HAA.
        let is_outbound = |a: &SocketAddr| self.is_outbound_conn(a);
        // At least one ACTIVE (hot) outbound BOOTSTRAP peer — Haskell
        // `not (Set.null viewActiveBootstrapPeers)` is specific to bootstrap
        // peers; a hot trustable local root satisfies the CLOSURE clause but
        // not this one (tightened to exact Haskell semantics in #933's
        // integration pass — previously any hot trusted peer counted).
        let hot_peers = self.inner.peers_in_state(PeerState::Hot);
        let any_hot_trusted = hot_peers
            .iter()
            .any(|a| is_outbound(a) && self.bootstrap_peer_addrs.contains(a));
        // #931: the clause (a)/(b) failure diagnostics WARN only while the
        // sync-time trusted-only clamp is actually in force. Haskell
        // reference: `outboundConnectionsState`'s `(Unrestricted,
        // DontUseBootstrapPeers, PraosMode)` branch is `UntrustedState` — a
        // normal, SILENT state in cardano-node (nothing warns about
        // untrusted established peers there). A node that is caught up has
        // no clamp, so an unconditional WARN here fired on perfectly normal
        // ledger-peer establishment.
        let diag_level = haa_diagnostic_level(self.sync_trusted_clamp_active());
        if !any_hot_trusted {
            if self.haa_warn_permitted() {
                match diag_level {
                    HaaDiagnosticLevel::Warn => tracing::warn!(
                        hot_total = hot_peers.len(),
                        trusted_total = trusted.len(),
                        hot_sample = ?hot_peers.iter().take(5).collect::<Vec<_>>(),
                        "HAA clause (a) failed while the sync-time \
                         trusted-only clamp is active: no hot outbound \
                         bootstrap peer"
                    ),
                    HaaDiagnosticLevel::Debug => tracing::debug!(
                        hot_total = hot_peers.len(),
                        trusted_total = trusted.len(),
                        hot_sample = ?hot_peers.iter().take(5).collect::<Vec<_>>(),
                        "HAA clause (a) not satisfied: no hot outbound \
                         bootstrap peer — no \
                         sync-time clamp active; normal once caught up \
                         (Haskell UntrustedState is silent)"
                    ),
                }
            }
            return false;
        }
        // Every OUTBOUND established (warm + hot) peer must be trusted (Haskell
        // `viewEstablishedPeers ⊆ viewEstablishedBootstrapPeers ∪ trustableLocalRootSet`),
        // where `viewEstablishedPeers` leaves the big-ledger peers out.
        let untrusted_established: Vec<SocketAddr> = self
            .view_established_peers()
            .into_iter()
            .filter(|a| !trusted.contains(a))
            .collect();
        if !untrusted_established.is_empty() {
            if self.haa_warn_permitted() {
                match diag_level {
                    HaaDiagnosticLevel::Warn => tracing::warn!(
                        untrusted_count = untrusted_established.len(),
                        trusted_total = trusted.len(),
                        untrusted_sample =
                            ?untrusted_established.iter().take(5).collect::<Vec<_>>(),
                        "HAA clause (b) failed: untrusted outbound peer(s) \
                         are established while the sync-time trusted-only \
                         clamp is active — the per-tick governor sweep \
                         (#920) should demote them next tick"
                    ),
                    HaaDiagnosticLevel::Debug => tracing::debug!(
                        untrusted_count = untrusted_established.len(),
                        trusted_total = trusted.len(),
                        untrusted_sample =
                            ?untrusted_established.iter().take(5).collect::<Vec<_>>(),
                        "HAA clause (b) not satisfied: untrusted outbound \
                         peer(s) established with no sync-time clamp active \
                         — normal ledger-peer operation (Haskell \
                         UntrustedState is silent in Praos mode)"
                    ),
                }
            }
            return false;
        }
        true
    }

    /// Mirror of the governor tick's sync-time trusted-only clamp state
    /// (#931): `active` = `BootstrapPeersOnly::allowed` returned
    /// `Some`. Diagnostics-only — see the `sync_trusted_clamp_active` field
    /// docs; this never feeds back into clamp enforcement or the
    /// `haa_satisfied` return value.
    pub fn set_sync_trusted_clamp_active(&self, active: bool) {
        self.sync_trusted_clamp_active
            .store(active, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether the sync-time trusted-only clamp was in force as of the last
    /// governor tick (#931). Diagnostics-only.
    pub(crate) fn sync_trusted_clamp_active(&self) -> bool {
        self.sync_trusted_clamp_active
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Mirror of the node's consensus mode (`ConsensusMode = Genesis` ⇒
    /// `true`), set once at startup from `node/mod.rs` (#933). This is the
    /// `consensusMode` dimension of the Haskell `outboundConnectionsState`
    /// case split in [`Self::haa_satisfied`]; it is never flipped at
    /// runtime (cardano-node's consensus mode is a boot-time constant too).
    pub fn set_genesis_mode(&self, genesis: bool) {
        self.genesis_mode
            .store(genesis, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether the node runs in Ouroboros Genesis consensus mode (#933).
    fn genesis_mode(&self) -> bool {
        self.genesis_mode.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Rate-limit gate for the `haa_satisfied` failure diagnostics: at most
    /// one per 30 s (the predicate runs on several hot paths per governor
    /// tick).
    fn haa_warn_permitted(&self) -> bool {
        use std::sync::atomic::Ordering;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let last = self.haa_warn_last_secs.load(Ordering::Relaxed);
        if now.saturating_sub(last) < 30 {
            return false;
        }
        self.haa_warn_last_secs
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    /// Get connected peer addresses.
    #[cfg(test)]
    pub fn connected_peer_addrs(&self) -> Vec<SocketAddr> {
        self.conn_states.keys().copied().collect()
    }

    /// Get the effective diffusion mode for a specific peer.
    ///
    /// If the peer belongs to a local root group with an explicit diffusion mode,
    /// that override is used. Otherwise, falls back to the node-level config.
    pub fn effective_diffusion_mode(&self, addr: &SocketAddr) -> DiffusionMode {
        for group in &self.local_root_groups {
            if group.addrs.contains(addr) {
                if let Some(mode) = group.diffusion_mode {
                    return mode;
                }
            }
        }
        self.config.diffusion_mode
    }

    /// As if we had dialled every known peer, and each had accepted.
    #[cfg(test)]
    pub fn reach_all_known_peers(&mut self) {
        let known: Vec<SocketAddr> = self.inner.known_peers().map(|(addr, _)| *addr).collect();
        for addr in known {
            self.inner.peer_reached(&addr);
        }
    }

    /// Whether this is a local root that the operator has marked `behindFirewall`: it is
    /// never dialled, only used over its own connection.
    /// While it does not connect it collects failures; a local root is never forgotten.
    pub fn is_behind_firewall(&self, addr: &SocketAddr) -> bool {
        self.local_root_groups
            .iter()
            .any(|g| g.behind_firewall && g.addrs.contains(addr))
    }

    /// The `PeerAdvertise` flag of a peer, by its origin.
    ///
    /// As in cardano-node (ouroboros-network 2.1.1.0), a local root has the
    /// flag that its group has now, also after a reload (`Governor/Monitor.hs`
    /// L365-377), and a peer learned from another one is advertised
    /// (`Governor/KnownPeers.hs` L337). We learn of none yet. A public root has
    /// the flag of its entry (`Governor/RootPeers.hs` L171-179).
    /// Bootstrap peers (cardano-diffusion 1.4.1.0 `ExtraRootPeers.hs` L188) and
    /// big ledger peers (`Governor/BigLedgerPeers.hs` L188) are not. The other
    /// ledger peers have no flag (`Governor/RootPeers.hs` L176-185), which
    /// counts as no.
    ///
    /// We advertise less than cardano-node:
    /// - A public root that two entries name only if both advertise it.
    /// - A local root that is not advertised hides its whole IP address: which
    ///   node is behind another port of it we cannot tell. Only a local root
    ///   that is advertised at exactly this address is excepted. The IP address
    ///   stays hidden when the root leaves the topology, or its name moves.
    /// - While the address of such a root is not known, because its name has
    ///   not resolved yet, any peer could be it. Only advertised local roots
    ///   are shared then.
    pub fn is_advertisable(&self, addr: &SocketAddr) -> bool {
        let mut roots = self
            .local_root_flags
            .iter()
            .filter(|r| r.addrs.contains(addr))
            .peekable();
        if roots.peek().is_some() {
            return roots.all(|r| r.advertise);
        }
        let mut hidden = self.local_root_flags.iter().filter(|r| !r.advertise);
        if hidden.clone().any(|r| r.addrs.is_empty()) {
            return false;
        }
        let ip = addr.ip().to_canonical();
        let is_here = |a: &SocketAddr| a.ip().to_canonical() == ip;
        !hidden.any(|r| r.addrs.iter().any(is_here))
            && !self.formerly_hidden.iter().any(is_here)
            && !self.big_ledger_peers.contains(addr)
            && !self.bootstrap_peer_addrs.contains(addr)
            && (self.advertised_public_roots.contains(addr)
                || self
                    .inner
                    .get_peer(addr)
                    .is_some_and(|p| p.source == PeerSource::PeerSharing))
    }

    /// The answer to a peer that asks for `amount` addresses at `now`.
    ///
    /// They are the known peers that are advertised, that we have reached, and
    /// that did not fail since (`getPeerSharingResponsePeers`,
    /// ouroboros-network 2.1.1.0 `State/KnownPeers.hs` L580-593). A peer that
    /// dialled us counts as reached once our governor has taken its connection or
    /// has adopted it ([`Self::adopt_inbound_peers`], `Governor/KnownPeers.hs`
    /// L133-141): nodes dial from the port they listen on.
    ///
    /// The order is random and stays for `PEER_SHARE_STICKY_SECS`: who asks
    /// again gets the same peers, not the rest of the list
    /// (`computePeerSharingPeers`, `PeerSharing.hs` L203-237).
    pub fn peers_to_share(&self, amount: u8, now: std::time::Instant) -> Vec<SocketAddr> {
        use std::hash::BuildHasher as _;
        let (secret, since) = &self.share_order;
        let period = now.duration_since(*since).as_secs() / PEER_SHARE_STICKY_SECS;
        let mut peers: Vec<SocketAddr> = self
            .inner
            .known_peers()
            .filter(|(addr, peer)| {
                peer.reached
                    && peer.failure_count == 0
                    && !is_non_public_ip(addr.ip())
                    && self.is_advertisable(addr)
            })
            .map(|(addr, _)| *addr)
            .collect();
        peers.sort_by_cached_key(|addr| secret.hash_one((period, addr)));
        peers.truncate(amount.min(PEER_SHARE_MAX_PEERS).into());
        peers
    }

    /// Summary statistics.
    pub fn stats(&self) -> PeerManagerStats {
        PeerManagerStats {
            cold: self.cold_peer_count(),
            warm: self.warm_peer_count(),
            hot: self.hot_peer_count(),
            outbound: self.outbound_peer_count(),
            inbound: self.inbound_peer_count(),
            duplex: self.duplex_peer_count(),
            big_ledger: self.active_big_ledger_peer_count(),
        }
    }
}

/// Summary statistics from the node peer manager.
#[derive(Debug, Clone, Default)]
pub struct PeerManagerStats {
    pub cold: usize,
    pub warm: usize,
    pub hot: usize,
    pub outbound: usize,
    pub inbound: usize,
    pub duplex: usize,
    pub big_ledger: usize,
}

impl std::fmt::Display for PeerManagerStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cold={} warm={} hot={} out={} in={} duplex={} blp={}",
            self.cold,
            self.warm,
            self.hot,
            self.outbound,
            self.inbound,
            self.duplex,
            self.big_ledger,
        )
    }
}

// ─── #931 — HAA failure-diagnostic severity ──────────────────────────────────

/// Severity for [`NodePeerManager::haa_satisfied`]'s clause (a)/(b) failure
/// diagnostics.
///
/// WARN is reserved for the one state where the failure is actionable: the
/// sync-time trusted-only clamp is in force, so an untrusted established
/// outbound peer should not (or should no longer) be there — the #920
/// per-tick governor sweep demotes it on the next tick. In every other
/// state an unsatisfied HAA is normal operation: Haskell's
/// `outboundConnectionsState` maps `(Unrestricted, DontUseBootstrapPeers,
/// PraosMode)` to `UntrustedState` unconditionally, and cardano-node is
/// silent about it (issue #931) — dugite must not WARN there either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HaaDiagnosticLevel {
    /// Sync-time trusted-only clamp active — operator-relevant WARN.
    Warn,
    /// No clamp in force (e.g. Praos mode, or Genesis mode at CaughtUp) —
    /// normal state, debug-level visibility only.
    Debug,
}

/// Pure severity decision for the HAA failure diagnostics — factored out of
/// [`NodePeerManager::haa_satisfied`] so tests can pin the mapping (#931).
fn haa_diagnostic_level(sync_trusted_clamp_active: bool) -> HaaDiagnosticLevel {
    if sync_trusted_clamp_active {
        HaaDiagnosticLevel::Warn
    } else {
        HaaDiagnosticLevel::Debug
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    // ─── #908 — failure accounting on unexpected connection death ──────────

    /// A dead-connection reap must apply real backoff. Pre-#908 that path
    /// called only `peer_disconnected()`, so `next_connect_after` stayed unset
    /// and the governor's `eligible_cold` re-offered the peer on the very next
    /// tick — the observed 2-6 s reconnect loop.
    #[test]
    fn peer_failed_arms_the_reconnect_backoff() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let addr: SocketAddr = "203.0.113.9:3001".parse().unwrap();
        pm.inner.add_peer(addr, PeerSource::Ledger);
        pm.peer_connected(&addr, ConnectionDirection::Outbound);

        // The pre-#908 reap path: no backoff, immediately re-offered.
        pm.peer_disconnected(&addr);
        assert!(
            pm.inner.peers_eligible_to_connect().contains(&addr),
            "precondition: a bare disconnect leaves the peer instantly eligible"
        );

        pm.peer_failed(&addr);
        assert_eq!(pm.inner.get_peer(&addr).unwrap().failure_count, 1);
        assert!(
            !pm.inner.peers_eligible_to_connect().contains(&addr),
            "a recorded failure must hold the peer out for its backoff window"
        );
    }

    // ─── #920 — trusted-only clamp demotion must NOT charge backoff ───────

    /// The clamp-reactivation demotion sweep is a planned policy teardown,
    /// not a connection failure — the peer must be immediately re-eligible
    /// the moment the clamp lifts. Reconciling through `peer_disconnected`
    /// (as the sweep and the governor's `DemoteToCold` handler both do) must
    /// leave `next_connect_after` unset and `failure_count` untouched, unlike
    /// `peer_failed` (mirrors `peer_failed_arms_the_reconnect_backoff` above,
    /// asserting the opposite outcome).
    #[test]
    fn trusted_clamp_demotion_does_not_arm_backoff() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let addr: SocketAddr = "203.0.113.14:3001".parse().unwrap();
        pm.inner.add_peer(addr, PeerSource::Ledger);
        pm.peer_connected(&addr, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&addr);

        pm.peer_disconnected(&addr);

        assert_eq!(
            pm.inner.get_peer(&addr).unwrap().failure_count,
            0,
            "a clamp-driven demotion must not increment the failure count"
        );
        assert!(
            pm.inner
                .get_peer(&addr)
                .unwrap()
                .next_connect_after
                .is_none(),
            "a clamp-driven demotion must not arm the reconnect backoff"
        );
        assert!(
            pm.inner.peers_eligible_to_connect().contains(&addr),
            "the peer must be immediately re-eligible once the clamp lifts"
        );
    }

    #[test]
    fn the_delay_after_a_lost_connection_does_not_grow() {
        let addr: SocketAddr = "203.0.113.11:3001".parse().unwrap();
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        pm.inner.add_peer(addr, PeerSource::Topology);
        let delay = |pm: &NodePeerManager| {
            let at = pm.inner.get_peer(&addr).unwrap().next_connect_after;
            at.unwrap()
                .saturating_duration_since(std::time::Instant::now())
                .as_secs_f64()
        };
        for n in 1..=8 {
            pm.last_failure_at.clear();
            pm.inner.promote_to_warm(&addr);
            pm.established_peer_failed(&addr, std::time::Duration::ZERO);
            let waits = delay(&pm);
            assert!((10.0..=14.0).contains(&waits), "failure {n}: {waits}");
            assert_eq!(pm.inner.get_peer(&addr).unwrap().failure_count, n);
        }
        // A dial that fails then has the delay of a ninth failure.
        pm.last_failure_at.clear();
        pm.peer_failed(&addr);
        assert!(delay(&pm) > 150.0, "{}", delay(&pm));
    }

    /// One teardown can be reported twice — by the protocol task AND by the
    /// dead-connection GC. Haskell backs off per connection *attempt*, so the
    /// second report must not double the exponent or the forget counter.
    #[test]
    fn peer_failed_collapses_duplicate_reports_for_one_teardown() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let addr: SocketAddr = "203.0.113.10:3001".parse().unwrap();
        pm.inner.add_peer(addr, PeerSource::Ledger);

        pm.peer_failed(&addr);
        pm.peer_failed(&addr);
        pm.peer_failed(&addr);
        assert_eq!(
            pm.inner.get_peer(&addr).unwrap().failure_count,
            1,
            "three reports of the same teardown are one failed attempt"
        );
        assert!(
            !pm.inner.peers_eligible_to_connect().contains(&addr),
            "the collapsed reports must still leave the backoff armed"
        );
    }

    /// The loss of one of two connections counts, but the peer keeps its state and
    /// its place in the table. It is forgotten when a failure leaves it without one.
    #[test]
    fn a_failure_of_one_of_two_connections_only_counts() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let addr: SocketAddr = "203.0.113.12:3001".parse().unwrap();
        pm.inner.add_peer(addr, PeerSource::Ledger);
        pm.inner.promote_to_warm(&addr);
        for n in 1..=MAX_COLD_PEER_FAILURES + 1 {
            assert!(pm.count_failure(&addr));
            assert!(!pm.count_failure(&addr), "the same teardown");
            let peer = pm.inner.get_peer(&addr).expect("not forgotten");
            assert_eq!(peer.failure_count, n);
            assert_eq!(peer.state, PeerState::Warm);
            pm.last_failure_at.remove(&addr);
        }
        pm.peer_failed(&addr);
        assert!(pm.inner.get_peer(&addr).is_none(), "forgotten");
    }

    /// The forget policy (`MAX_COLD_PEER_FAILURES`) must count attempts, not
    /// reports — otherwise the doubled accounting from the GC + protocol-task
    /// pair would evict non-root peers after ~3 real failures instead of 5.
    #[test]
    fn duplicate_failure_reports_do_not_accelerate_the_forget_policy() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let addr: SocketAddr = "203.0.113.11:3001".parse().unwrap();
        pm.inner.add_peer(addr, PeerSource::Ledger);

        // Two reports per teardown, three teardowns.
        for _ in 0..3 {
            pm.peer_failed(&addr);
            pm.peer_failed(&addr);
            // Age past the collapse window so the next pair is a new attempt.
            pm.last_failure_at.remove(&addr);
        }
        assert_eq!(pm.inner.get_peer(&addr).unwrap().failure_count, 3);
        assert!(
            pm.inner.get_peer(&addr).is_some(),
            "a Ledger peer must survive 3 attempts (forget threshold is 5)"
        );
    }

    // ─── #909 — fetchynessBytes accounting ────────────────────────────────

    /// BlockFetch deliveries must land in the rolling window that ranks
    /// hot-demotion candidates during bulk sync.
    #[test]
    fn fetched_bytes_are_recorded_per_peer() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let busy: SocketAddr = "203.0.113.12:3001".parse().unwrap();
        let idle: SocketAddr = "203.0.113.13:3001".parse().unwrap();
        pm.inner.add_peer(busy, PeerSource::Ledger);
        pm.inner.add_peer(idle, PeerSource::Ledger);

        pm.record_peer_fetched_bytes(&busy, 2_048_000);
        pm.record_peer_fetched_bytes(&busy, 1_024_000);

        assert_eq!(pm.peer_fetchyness_bytes(&busy), 3_072_000);
        assert_eq!(pm.peer_fetchyness_bytes(&idle), 0);
        assert_eq!(
            pm.peer_fetchyness_bytes(&"203.0.113.99:3001".parse().unwrap()),
            0,
            "an unknown peer contributes nothing"
        );
    }

    /// #871: re-adding a named local-root group (periodic DNS re-resolution)
    /// must UPSERT it in place — refreshing its addresses — not push a
    /// duplicate. A blank-named group always appends (legacy behaviour).
    #[test]
    fn add_local_root_group_upserts_by_name() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let a1: SocketAddr = "203.0.113.1:3001".parse().unwrap();
        let a2: SocketAddr = "203.0.113.2:3001".parse().unwrap();

        pm.add_local_root_group(LocalRootGroupInfo {
            name: "local-root-0".into(),
            addrs: vec![a1],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall: false,
            trustable: false,
        });
        assert_eq!(pm.local_root_groups().len(), 1);

        // Re-resolution returns a rotated address for the SAME group name.
        pm.add_local_root_group(LocalRootGroupInfo {
            name: "local-root-0".into(),
            addrs: vec![a2],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall: false,
            trustable: false,
        });
        assert_eq!(
            pm.local_root_groups().len(),
            1,
            "same-named group must be replaced, not duplicated"
        );
        assert_eq!(
            pm.local_root_groups()[0].addrs,
            vec![a2],
            "group addresses must be refreshed to the newly-resolved set"
        );

        // A distinct name is a distinct group.
        pm.add_local_root_group(LocalRootGroupInfo {
            name: "local-root-1".into(),
            addrs: vec![a1],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall: false,
            trustable: false,
        });
        assert_eq!(pm.local_root_groups().len(), 2);
    }

    /// A peer manager whose topology configures bootstrap peers (one access
    /// point), with the default relay settings otherwise (peer sharing on), so
    /// its association mode is `Unrestricted` and the bootstrap branch of the
    /// case split governs.
    fn pm_using_bootstrap_peers() -> NodePeerManager {
        NodePeerManager::new(PeerManagerConfig {
            use_bootstrap_peers: UseBootstrapPeers::UseBootstrapPeers { access_points: 1 },
            ..PeerManagerConfig::default()
        })
    }

    #[test]
    fn test_haa_local_roots_alone_do_not_satisfy_without_bootstrap() {
        // #933: with NO bootstrap peers configured and peer sharing on (the
        // default relay config, so `Unrestricted`), the case split lands in
        // the `DontUseBootstrapPeers` branches — Praos is UntrustedState
        // unconditionally, so a hot trustable local root alone does not
        // satisfy the HAA. Haskell `outboundConnectionsState`:
        // `(Unrestricted, DontUseBootstrapPeers, PraosMode) -> UntrustedState`.
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        assert_eq!(pm.association_mode(), AssociationMode::Unrestricted);
        let root: SocketAddr = "127.0.0.1:3002".parse().unwrap();
        pm.add_local_root_group(LocalRootGroupInfo {
            name: "relays".into(),
            addrs: vec![root],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall: false,
            trustable: true,
        });
        pm.peer_connected(&root, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&root);
        assert!(
            !pm.haa_satisfied(5),
            "Praos + DontUseBootstrapPeers is UntrustedState regardless of \
             hot trusted local roots"
        );
    }

    #[test]
    fn test_haa_bootstrap_branch_requires_active_bootstrap_peer_specifically() {
        // Haskell `(Unrestricted, UseBootstrapPeers{}, _)` requires
        // `not (Set.null viewActiveBootstrapPeers)` — an ACTIVE (hot)
        // BOOTSTRAP peer specifically. A hot trustable local root keeps the
        // closure clause happy but does NOT meet the active requirement.
        let mut pm = pm_using_bootstrap_peers();
        let boot: SocketAddr = "3.74.40.92:3001".parse().unwrap();
        pm.add_bootstrap_peer(boot);
        let root: SocketAddr = "127.0.0.1:3002".parse().unwrap();
        pm.add_local_root_group(LocalRootGroupInfo {
            name: "relays".into(),
            addrs: vec![root],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall: false,
            trustable: true,
        });
        // Warm local root only → not satisfied (needs an ACTIVE peer).
        pm.peer_connected(&root, ConnectionDirection::Outbound);
        assert!(!pm.haa_satisfied(5));
        // Hot LOCAL ROOT alone → still not satisfied: Haskell demands the
        // active peer be a BOOTSTRAP peer (`viewActiveBootstrapPeers`).
        pm.inner.promote_to_hot(&root);
        assert!(
            !pm.haa_satisfied(5),
            "hot local root must not satisfy the active-bootstrap requirement"
        );
        // Hot BOOTSTRAP peer → satisfied (closure holds: both are trusted).
        pm.peer_connected(&boot, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&boot);
        assert!(pm.haa_satisfied(5));
    }

    #[test]
    fn test_haa_ignores_inbound_peers() {
        // An INBOUND connection (a downstream node connecting to us) must not
        // affect the HAA — Haskell's outboundConnectionsState assesses only
        // outbound peers. Otherwise a relay's inbound downstream flaps the HAA.
        // (Bootstrap-configured branch: the only branch with an established-
        // peer closure the inbound peer could otherwise violate.)
        let mut pm = pm_using_bootstrap_peers();
        let boot: SocketAddr = "3.74.40.92:3001".parse().unwrap();
        let downstream: SocketAddr = "127.0.0.1:3003".parse().unwrap();
        pm.add_bootstrap_peer(boot);
        pm.peer_connected(&boot, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&boot);
        // A non-trusted INBOUND peer is established but must be ignored.
        pm.peer_connected(&downstream, ConnectionDirection::Inbound);
        pm.inner.promote_to_hot(&downstream);
        assert!(
            pm.haa_satisfied(5),
            "inbound downstream must not break the HAA"
        );
    }

    #[test]
    fn test_haa_not_satisfied_with_untrusted_hot_peer() {
        // A hot peer that is NOT a local root (e.g. a public/ledger peer)
        // does not satisfy the HAA in any no-bootstrap branch.
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let root: SocketAddr = "127.0.0.1:3002".parse().unwrap();
        let public: SocketAddr = "8.8.8.8:3001".parse().unwrap();
        pm.add_local_root_group(LocalRootGroupInfo {
            name: "relays".into(),
            addrs: vec![root],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall: false,
            trustable: true,
        });
        pm.peer_connected(&public, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&public);
        // OUTBOUND established set includes a non-local-root hot peer → not all
        // trusted, and the hot peer is not a local root → not satisfied.
        assert!(!pm.haa_satisfied(5));
        // No local roots at all → never satisfied via that path.
        let mut pm2 = NodePeerManager::new(PeerManagerConfig::default());
        pm2.peer_connected(&public, ConnectionDirection::Outbound);
        pm2.inner.promote_to_hot(&public);
        assert!(!pm2.haa_satisfied(5));
    }

    /// A peer that dialled us, and that our governor promoted over that connection, is an
    /// established peer for the HAA and the clamp while it is connected, a local root or
    /// not, also when it is warm again or loses a second connection. Until it is promoted
    /// it is not one, and after it was given up neither.
    #[test]
    fn a_peer_promoted_over_its_own_connection_counts_as_outbound() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let root = add_hot_local_root(&mut pm, "127.0.0.1:3002", true);
        pm.peer_disconnected(&root);
        let follower: SocketAddr = "8.8.4.4:3001".parse().unwrap();
        for addr in [root, follower] {
            pm.peer_connected(&addr, ConnectionDirection::Inbound);
        }
        assert!(pm.view_established_peers().is_empty(), "not promoted yet");
        assert_eq!((pm.outbound_peer_count(), pm.inbound_peer_count()), (0, 2));
        assert_eq!((pm.warm_peer_count(), pm.hot_peer_count()), (0, 0));
        assert_eq!(pm.connected_peer_count(), 2);

        for addr in [root, follower] {
            pm.connection_acquired(&addr);
            pm.inner.promote_to_hot(&addr);
            pm.mark_inbound_active(&addr);
        }
        assert_eq!(pm.view_established_peers().len(), 2);
        assert_eq!((pm.outbound_peer_count(), pm.inbound_peer_count()), (2, 2));
        assert_eq!(pm.untrusted_established_outbound(), [follower]);

        pm.outbound_released(&follower);
        assert!(pm.untrusted_established_outbound().is_empty());
        assert_eq!(pm.inner.get_peer(&follower).unwrap().state, PeerState::Cold);
        assert_eq!((pm.outbound_peer_count(), pm.inbound_peer_count()), (1, 2));

        pm.inner.demote_to_warm(&root);
        pm.connections_changed(&root, true, true);
        pm.connections_changed(&root, false, true);
        assert_eq!(pm.view_established_peers(), vec![root], "still established");

        pm.peer_disconnected(&root);
        pm.peer_connected(&root, ConnectionDirection::Inbound);
        assert!(pm.view_established_peers().is_empty(), "a new connection");
    }

    // ─── #920 — untrusted_established_outbound() enumeration helper ───────

    /// The helper must return an established (warm or hot) OUTBOUND public
    /// peer that is not in the trusted set.
    #[test]
    fn untrusted_established_outbound_returns_outbound_public_peer() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let public: SocketAddr = "8.8.8.8:3001".parse().unwrap();
        pm.peer_connected(&public, ConnectionDirection::Outbound);
        assert_eq!(pm.untrusted_established_outbound(), vec![public]);

        pm.inner.promote_to_hot(&public);
        assert_eq!(
            pm.untrusted_established_outbound(),
            vec![public],
            "a hot untrusted outbound peer must also be enumerated"
        );
    }

    /// Inbound peers are never part of the HAA's outbound assessment, and
    /// trusted peers (bootstrap ∪ local roots) are by definition not a
    /// violation — both must be excluded from the enumeration.
    #[test]
    fn untrusted_established_outbound_excludes_inbound_and_trusted() {
        let mut pm = pm_using_bootstrap_peers();

        let boot: SocketAddr = "3.74.40.92:3001".parse().unwrap();
        pm.add_bootstrap_peer(boot);
        pm.peer_connected(&boot, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&boot);

        let downstream: SocketAddr = "8.8.4.4:3001".parse().unwrap();
        pm.peer_connected(&downstream, ConnectionDirection::Inbound);

        assert!(
            pm.untrusted_established_outbound().is_empty(),
            "trusted outbound peer and untrusted INBOUND peer must both be excluded"
        );
    }

    /// The trusted set is bootstrap peers ∪ TRUSTABLE local roots (Haskell
    /// `trustableLocalRootSet`; the governor's sensitive state keeps
    /// `clampToTrustable localRootPeers`). A local root without `trustable`
    /// is outside it, and the clamp sweep enumerates it like any untrusted
    /// peer — as it does an established big-ledger peer.
    #[test]
    fn trusted_set_holds_only_trustable_local_roots() {
        let mut pm = pm_using_bootstrap_peers();
        let boot: SocketAddr = "3.74.40.92:3001".parse().unwrap();
        pm.add_bootstrap_peer(boot);
        let trustable = add_hot_local_root(&mut pm, "127.0.0.1:3002", true);
        let plain = add_hot_local_root(&mut pm, "127.0.0.1:3003", false);
        let trusted = pm.trusted_peer_addrs();
        assert!(trusted.contains(&boot));
        assert!(trusted.contains(&trustable));
        assert!(!trusted.contains(&plain));
        add_hot_blps(&mut pm, 0..1);
        let blp: SocketAddr = "203.0.113.10:3001".parse().unwrap();
        let mut swept = pm.untrusted_established_outbound();
        swept.sort();
        let mut expected = vec![plain, blp];
        expected.sort();
        assert_eq!(swept, expected);
    }

    /// Haskell `requiresBootstrapPeers` (Bootstrap.hs L44-46), every case:
    /// only a node with bootstrap peers configured (any list, the empty one
    /// included: `isBootstrapPeersEnabled` matches the constructor) whose
    /// ledger is TooOld is in the sensitive state. Local roots play no part.
    #[test]
    fn requires_bootstrap_peers_truth_table() {
        let dont = UseBootstrapPeers::DontUseBootstrapPeers;
        let empty = UseBootstrapPeers::UseBootstrapPeers { access_points: 0 };
        let some = UseBootstrapPeers::UseBootstrapPeers { access_points: 3 };
        assert!(!requires_bootstrap_peers(dont, true));
        assert!(!requires_bootstrap_peers(dont, false));
        assert!(requires_bootstrap_peers(empty, true));
        assert!(!requires_bootstrap_peers(empty, false));
        assert!(requires_bootstrap_peers(some, true));
        assert!(!requires_bootstrap_peers(some, false));
    }

    /// Property: for peers that are not big-ledger peers, `haa_satisfied`
    /// clause (b) fails if and only if the enumeration helper is non-empty.
    /// The governor's self-healing demotion sweep (#920) uses the helper as
    /// its candidate set; clause (b) is the same set without the big-ledger
    /// peers (Haskell `viewEstablishedPeers` excludes them).
    #[test]
    fn untrusted_established_outbound_matches_haa_clause_b() {
        let mut pm = pm_using_bootstrap_peers();
        let boot: SocketAddr = "3.74.40.92:3001".parse().unwrap();
        pm.add_bootstrap_peer(boot);
        pm.peer_connected(&boot, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&boot);

        // Before: clause (a)+(b) both satisfied, helper empty.
        assert!(pm.untrusted_established_outbound().is_empty());
        assert!(pm.haa_satisfied(5));

        // After establishing an untrusted outbound peer: helper non-empty,
        // and haa_satisfied's clause (b) must now fail (overall false).
        let public: SocketAddr = "8.8.8.8:3001".parse().unwrap();
        pm.peer_connected(&public, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&public);
        assert!(!pm.untrusted_established_outbound().is_empty());
        assert!(!pm.haa_satisfied(5));
    }

    #[test]
    fn test_haa_satisfied_via_bootstrap_peers() {
        // From-genesis genesis-mode path (Haskell UseBootstrapPeers →
        // TrustedStateWithExternalPeers): HAA holds when there is ≥1 hot
        // bootstrap peer AND every established outbound peer is trusted, with
        // ZERO big-ledger peers and NO local roots. This is exactly what a
        // from-genesis node needs to leave PreSyncing; without the bootstrap
        // term in the trusted set it stalls forever (the genesis bulk-sync bug).
        let mut pm = pm_using_bootstrap_peers();
        let boot: SocketAddr = "3.74.40.92:3001".parse().unwrap();
        pm.add_bootstrap_peer(boot);
        // Warm only → not satisfied (Haskell needs an ACTIVE/hot peer).
        pm.peer_connected(&boot, ConnectionDirection::Outbound);
        assert!(!pm.haa_satisfied(5));
        // Hot outbound bootstrap peer → satisfied (no BLPs, no local roots).
        pm.inner.promote_to_hot(&boot);
        assert!(
            pm.haa_satisfied(5),
            "a hot bootstrap peer satisfies the UseBootstrapPeers HAA path"
        );
        // Condition 2 (established ⊆ trusted): an untrusted outbound hot peer
        // must break the HAA, mirroring Haskell outboundConnectionsState.
        let public: SocketAddr = "8.8.8.8:3001".parse().unwrap();
        pm.peer_connected(&public, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&public);
        assert!(
            !pm.haa_satisfied(5),
            "an established untrusted outbound peer must break the HAA"
        );
    }

    // ─── #931 — HAA failure diagnostics gated on the sync-time clamp ──────

    /// Captures `(level, message)` for every tracing event this module emits
    /// while `f` runs. Same lightweight local-subscriber pattern as
    /// `logging.rs::test_reload_filter_swaps_live` — nextest's
    /// process-per-test isolation means no global subscriber interferes.
    fn capture_networking_events(f: impl FnOnce()) -> Vec<(tracing::Level, String)> {
        use std::sync::{Arc, Mutex};
        use tracing::Subscriber;
        use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
        use tracing_subscriber::registry::Registry;

        struct MsgVisitor(Option<String>);
        impl tracing::field::Visit for MsgVisitor {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = Some(format!("{value:?}"));
                }
            }
        }

        struct CaptureLayer(Arc<Mutex<Vec<(tracing::Level, String)>>>);
        impl<S: Subscriber> Layer<S> for CaptureLayer {
            fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
                if event.metadata().target() == "dugite_node::node::networking" {
                    let mut v = MsgVisitor(None);
                    event.record(&mut v);
                    self.0
                        .lock()
                        .unwrap()
                        .push((*event.metadata().level(), v.0.unwrap_or_default()));
                }
            }
        }

        let captured = Arc::new(Mutex::new(Vec::new()));
        let subscriber = Registry::default().with(CaptureLayer(Arc::clone(&captured)));
        crate::test_log::keep_callsites_live();
        tracing::subscriber::with_default(subscriber, f);
        let events = captured.lock().unwrap().clone();
        events
    }

    /// A peer manager whose clause (b) fails: one hot trusted bootstrap peer
    /// (clause (a) satisfied) plus one established untrusted public peer.
    fn pm_with_clause_b_failure() -> NodePeerManager {
        let mut pm = pm_using_bootstrap_peers();
        let boot: SocketAddr = "3.74.40.92:3001".parse().unwrap();
        pm.add_bootstrap_peer(boot);
        pm.peer_connected(&boot, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&boot);
        let public: SocketAddr = "8.8.8.8:3001".parse().unwrap();
        pm.peer_connected(&public, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&public);
        pm
    }

    /// Pure decision table (#931): WARN only while the sync-time trusted-only
    /// clamp is in force; debug otherwise (Haskell's `(Unrestricted,
    /// DontUseBootstrapPeers, PraosMode) → UntrustedState` is normal+silent).
    #[test]
    fn haa_diagnostic_level_decision_table() {
        assert_eq!(haa_diagnostic_level(true), HaaDiagnosticLevel::Warn);
        assert_eq!(haa_diagnostic_level(false), HaaDiagnosticLevel::Debug);
    }

    /// #931 regression: with NO sync-time clamp active (Praos mode / Genesis
    /// CaughtUp — the preprod incident state), a clause (b) failure must NOT
    /// emit a WARN. It stays visible at debug level, without any "bypassed"
    /// claim.
    #[test]
    fn haa_clause_b_is_debug_not_warn_when_clamp_inactive() {
        let pm = pm_with_clause_b_failure();
        // Default clamp state is inactive — exactly the Praos-mode reality.
        let events = capture_networking_events(|| {
            assert!(!pm.haa_satisfied(5));
        });
        let haa_events: Vec<_> = events
            .iter()
            .filter(|(_, msg)| msg.contains("HAA clause"))
            .collect();
        assert!(
            !haa_events
                .iter()
                .any(|(lvl, _)| *lvl == tracing::Level::WARN),
            "no WARN may fire when the sync-time clamp is not active — got {haa_events:?}"
        );
        assert!(
            haa_events
                .iter()
                .any(|(lvl, msg)| *lvl == tracing::Level::DEBUG && msg.contains("clause (b)")),
            "the clause (b) diagnostic must still be visible at debug level — got {events:?}"
        );
        assert!(
            !haa_events.iter().any(|(_, msg)| msg.contains("bypass")),
            "no diagnostic may claim a clamp bypass — got {haa_events:?}"
        );
    }

    /// #931: while the sync-time clamp IS active, the clause (b) diagnostic
    /// keeps WARN severity — but states what is known (untrusted peers
    /// established while the clamp is active; the #920 per-tick sweep demotes
    /// them next tick) instead of asserting a bypass.
    #[test]
    fn haa_clause_b_warns_without_bypass_claim_when_clamp_active() {
        let pm = pm_with_clause_b_failure();
        pm.set_sync_trusted_clamp_active(true);
        let events = capture_networking_events(|| {
            assert!(!pm.haa_satisfied(5));
        });
        let warn: Vec<_> = events
            .iter()
            .filter(|(lvl, msg)| *lvl == tracing::Level::WARN && msg.contains("clause (b)"))
            .collect();
        assert_eq!(
            warn.len(),
            1,
            "exactly one clause (b) WARN while the clamp is active — got {events:?}"
        );
        assert!(
            !warn[0].1.contains("bypass"),
            "the WARN must not claim a bypass — got {:?}",
            warn[0].1
        );
        assert!(
            warn[0].1.contains("clamp is active"),
            "the WARN must state the clamp is active — got {:?}",
            warn[0].1
        );
    }

    /// #931: clause (a) gets the same gating — debug when no clamp is
    /// active, WARN when it is.
    #[test]
    fn haa_clause_a_diagnostic_severity_follows_clamp() {
        // Clause (a) failure: a bootstrap peer is configured (so the
        // UseBootstrapPeers branch — the only branch with clause
        // diagnostics — governs) but not hot; the only hot outbound peer
        // is untrusted.
        let make_pm = || {
            let mut pm = pm_using_bootstrap_peers();
            pm.add_bootstrap_peer("3.74.40.92:3001".parse().unwrap());
            pm.add_local_root_group(LocalRootGroupInfo {
                name: "relays".into(),
                addrs: vec!["127.0.0.1:3002".parse().unwrap()],
                hot_valency: 1,
                warm_valency: 1,
                diffusion_mode: None,
                behind_firewall: false,
                trustable: true,
            });
            let public: SocketAddr = "8.8.8.8:3001".parse().unwrap();
            pm.peer_connected(&public, ConnectionDirection::Outbound);
            pm.inner.promote_to_hot(&public);
            pm
        };

        let pm = make_pm();
        let events = capture_networking_events(|| {
            assert!(!pm.haa_satisfied(5));
        });
        assert!(
            !events
                .iter()
                .any(|(lvl, msg)| *lvl == tracing::Level::WARN && msg.contains("HAA clause")),
            "clause (a) must not WARN without an active clamp — got {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|(lvl, msg)| *lvl == tracing::Level::DEBUG && msg.contains("clause (a)")),
            "clause (a) must stay visible at debug level — got {events:?}"
        );

        let pm = make_pm();
        pm.set_sync_trusted_clamp_active(true);
        let events = capture_networking_events(|| {
            assert!(!pm.haa_satisfied(5));
        });
        assert!(
            events
                .iter()
                .any(|(lvl, msg)| *lvl == tracing::Level::WARN && msg.contains("clause (a)")),
            "clause (a) must WARN while the clamp is active — got {events:?}"
        );
    }

    /// #931 behavior guard: the clamp-active flag is diagnostics-only —
    /// `haa_satisfied`'s RETURN VALUE must be identical in both clamp states,
    /// for both a failing and a satisfied peer set.
    #[test]
    fn haa_satisfied_return_value_independent_of_clamp_flag() {
        // Failing set (clause (b) violated): false regardless of the flag.
        let pm = pm_with_clause_b_failure();
        assert!(!pm.haa_satisfied(5), "clamp inactive: unsatisfied");
        pm.set_sync_trusted_clamp_active(true);
        assert!(!pm.haa_satisfied(5), "clamp active: still unsatisfied");

        // Satisfied set (hot trusted bootstrap only): true regardless.
        let mut pm = pm_using_bootstrap_peers();
        let boot: SocketAddr = "3.74.40.92:3001".parse().unwrap();
        pm.add_bootstrap_peer(boot);
        pm.peer_connected(&boot, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&boot);
        assert!(pm.haa_satisfied(5), "clamp inactive: satisfied");
        pm.set_sync_trusted_clamp_active(true);
        assert!(pm.haa_satisfied(5), "clamp active: still satisfied");
    }

    // ─── #933 — Haskell (associationMode, bootstrapPeersFlag, consensusMode)
    //     case split ──────────────────────────────────────────────────────────

    /// Establish hot outbound big-ledger peers at indices `range`.
    fn add_hot_blps(pm: &mut NodePeerManager, range: std::ops::Range<usize>) {
        for i in range {
            let addr: SocketAddr = format!("203.0.113.{}:3001", 10 + i).parse().unwrap();
            pm.add_big_ledger_peer(addr);
            pm.peer_connected(&addr, ConnectionDirection::Outbound);
            pm.inner.promote_to_hot(&addr);
        }
    }

    /// Haskell `(Unrestricted, DontUseBootstrapPeers, PraosMode) ->
    /// UntrustedState` — unconditional. Even a full hot-BLP quorum must not
    /// satisfy the HAA in Praos mode (pre-#933 the layered BLP clause
    /// returned true here), and the failure must be SILENT (no WARN):
    /// cardano-node treats Praos UntrustedState as normal operation.
    #[test]
    fn haa_praos_no_bootstrap_false_and_silent_even_with_blp_quorum() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        add_hot_blps(&mut pm, 0..5);
        let events = capture_networking_events(|| {
            assert!(
                !pm.haa_satisfied(5),
                "Praos + DontUseBootstrapPeers is UntrustedState even with \
                 a hot-BLP quorum"
            );
        });
        assert!(
            !events.iter().any(|(lvl, _)| *lvl == tracing::Level::WARN),
            "Praos UntrustedState is normal and must be silent — got {events:?}"
        );
    }

    /// Haskell `(Unrestricted, DontUseBootstrapPeers, GenesisMode)` —
    /// satisfied iff `activeNumBigLedgerPeers >= minNumberOfBigLedgerPeers`
    /// (hot only), nothing else.
    #[test]
    fn haa_genesis_no_bootstrap_blp_quorum() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        pm.set_genesis_mode(true);
        add_hot_blps(&mut pm, 0..4);
        assert!(!pm.haa_satisfied(5), "4 hot BLPs < min 5 → unsatisfied");
        add_hot_blps(&mut pm, 4..5);
        assert!(pm.haa_satisfied(5), "5 hot BLPs >= min 5 → satisfied");
    }

    /// The Genesis `DontUseBootstrapPeers` branch ignores
    /// `viewEstablishedPeers` and local-root trust COMPLETELY (Haskell branch
    /// 4 reads only `activeNumBigLedgerPeers`) — established untrusted
    /// outbound peers must NOT fail it. This is the behavior change vs the
    /// old layering, whose clause (b) ("every established outbound peer is
    /// trusted") could fail a Genesis node that was HAA-assessable via BLPs.
    #[test]
    fn haa_genesis_no_bootstrap_untrusted_established_irrelevant() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        pm.set_genesis_mode(true);
        add_hot_blps(&mut pm, 0..5);
        // Establish untrusted public outbound peers (one hot, one warm).
        let hot_public: SocketAddr = "8.8.8.8:3001".parse().unwrap();
        pm.peer_connected(&hot_public, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&hot_public);
        let warm_public: SocketAddr = "8.8.4.4:3001".parse().unwrap();
        pm.peer_connected(&warm_public, ConnectionDirection::Outbound);
        assert!(!pm.untrusted_established_outbound().is_empty());
        assert!(
            pm.haa_satisfied(5),
            "established untrusted outbound peers are IRRELEVANT in the \
             Genesis DontUseBootstrapPeers branch"
        );
    }

    /// In the Genesis `(Unrestricted, DontUseBootstrapPeers, GenesisMode)`
    /// branch, hot trustable local roots contribute NOTHING (that branch reads
    /// only `activeNumBigLedgerPeers`). The node must be `Unrestricted` for
    /// this: here peer sharing is on (the relay default). With ledger peers,
    /// peer sharing AND bootstrap peers all off the node is `LocalRootsOnly`
    /// instead, and the same hot trustable root DOES satisfy the HAA — see
    /// `haa_local_roots_only_trustable_root_satisfies_both_modes`.
    #[test]
    fn haa_genesis_unrestricted_local_roots_cannot_satisfy() {
        let mut pm = NodePeerManager::new(PeerManagerConfig {
            peer_sharing_enabled: true,
            use_ledger_peers: UseLedgerPeers::Dont,
            use_bootstrap_peers: UseBootstrapPeers::DontUseBootstrapPeers,
            ..PeerManagerConfig::default()
        });
        assert_eq!(pm.association_mode(), AssociationMode::Unrestricted);
        pm.set_genesis_mode(true);
        let root: SocketAddr = "127.0.0.1:3002".parse().unwrap();
        pm.add_local_root_group(LocalRootGroupInfo {
            name: "relays".into(),
            addrs: vec![root],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall: false,
            trustable: true,
        });
        pm.peer_connected(&root, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&root);
        assert!(
            !pm.haa_satisfied(5),
            "Genesis + DontUseBootstrapPeers is BLP-quorum-only; hot local \
             roots do not satisfy it"
        );
    }

    /// With bootstrap peers configured the `UseBootstrapPeers` branch governs
    /// in BOTH consensus modes — a hot-BLP quorum must NOT short-circuit past
    /// it (the pre-#933 layering did exactly that: the BLP clause ran first).
    /// Haskell `(Unrestricted, UseBootstrapPeers{}, _)` requires
    /// `viewEstablishedPeers ⊆ bootstrap ∪ trustable-local` AND an active
    /// bootstrap peer, regardless of `activeNumBigLedgerPeers`.
    ///
    /// `viewEstablishedPeers` leaves the established big-ledger peers out
    /// (ouroboros-network 2.1.1.0 `Governor/Types.hs` L1315), so hot BLPs do
    /// not break the closure: with a hot bootstrap peer the branch holds; a
    /// hot NON-BLP untrusted peer still breaks it; without a hot bootstrap
    /// peer five hot BLPs do not satisfy it.
    #[test]
    fn haa_bootstrap_branch_governs_even_with_blp_quorum() {
        for genesis in [false, true] {
            // No active bootstrap peer: a BLP quorum does not help.
            let mut pm = pm_using_bootstrap_peers();
            pm.set_genesis_mode(genesis);
            let boot: SocketAddr = "3.74.40.92:3001".parse().unwrap();
            pm.add_bootstrap_peer(boot);
            add_hot_blps(&mut pm, 0..5);
            assert!(
                !pm.haa_satisfied(5),
                "genesis={genesis}: bootstrap branch governs: no active \
                 bootstrap peer, BLP quorum notwithstanding"
            );

            // Hot bootstrap peer: the hot BLPs are outside
            // `viewEstablishedPeers`, so the closure holds.
            pm.peer_connected(&boot, ConnectionDirection::Outbound);
            pm.inner.promote_to_hot(&boot);
            assert!(
                pm.haa_satisfied(5),
                "genesis={genesis}: established big-ledger peers are not in \
                 Haskell's viewEstablishedPeers"
            );

            // A hot untrusted peer that is NOT a big-ledger peer breaks it.
            let public: SocketAddr = "8.8.8.8:3001".parse().unwrap();
            pm.peer_connected(&public, ConnectionDirection::Outbound);
            pm.inner.promote_to_hot(&public);
            assert!(
                !pm.haa_satisfied(5),
                "genesis={genesis}: an untrusted non-BLP established peer \
                 violates the closure"
            );
        }
    }

    /// `UseBootstrapPeers` with an EMPTY list, when ledger peers or peer
    /// sharing make the node `Unrestricted`, lands in the bootstrap branch,
    /// which has no bootstrap peer to make active: UntrustedState, even with
    /// a hot trustable local root and a BLP quorum (Haskell matches
    /// `UseBootstrapPeers {}` whatever the list holds).
    #[test]
    fn haa_unrestricted_empty_bootstrap_list_is_untrusted() {
        for genesis in [false, true] {
            let mut pm = NodePeerManager::new(PeerManagerConfig {
                peer_sharing_enabled: false,
                use_ledger_peers: UseLedgerPeers::Always,
                use_bootstrap_peers: UseBootstrapPeers::UseBootstrapPeers { access_points: 0 },
                ..PeerManagerConfig::default()
            });
            assert_eq!(pm.association_mode(), AssociationMode::Unrestricted);
            pm.set_genesis_mode(genesis);
            add_hot_local_root(&mut pm, "127.0.0.1:3002", true);
            add_hot_blps(&mut pm, 0..5);
            assert!(!pm.haa_satisfied(5), "genesis={genesis}");
        }
    }

    // ─── LocalRootsOnly (Haskell `readAssociationMode` +
    //     `outboundConnectionsState` `(LocalRootsOnly, _, _)`) ─────────────

    /// A peer manager configured as Haskell `readAssociationMode` classifies
    /// `LocalRootsOnly`: no ledger peers, peer sharing off, no bootstrap peers
    /// (a block producer's default config, e.g. the local-devnet producer).
    fn pm_local_roots_only() -> NodePeerManager {
        let pm = NodePeerManager::new(PeerManagerConfig {
            peer_sharing_enabled: false,
            use_ledger_peers: UseLedgerPeers::Dont,
            use_bootstrap_peers: UseBootstrapPeers::DontUseBootstrapPeers,
            ..PeerManagerConfig::default()
        });
        assert_eq!(pm.association_mode(), AssociationMode::LocalRootsOnly);
        pm
    }

    /// Register a one-address local-root group and make it a hot OUTBOUND
    /// peer.
    fn add_hot_local_root(pm: &mut NodePeerManager, addr: &str, trustable: bool) -> SocketAddr {
        let root: SocketAddr = addr.parse().unwrap();
        pm.add_local_root_group(LocalRootGroupInfo {
            name: format!("root-{addr}"),
            addrs: vec![root],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall: false,
            trustable,
        });
        pm.peer_connected(&root, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&root);
        root
    }

    /// `readAssociationMode`, every input combination: `LocalRootsOnly` iff
    /// no ledger peers AND peer sharing off AND (no bootstrap peers OR an
    /// empty bootstrap list).
    #[test]
    fn read_association_mode_truth_table() {
        use AssociationMode::{LocalRootsOnly, Unrestricted};
        // `After slot` uses ledger peers even before the slot, as `Always` does.
        let ledger = [
            UseLedgerPeers::Dont,
            UseLedgerPeers::Always,
            UseLedgerPeers::After(200_620_811),
        ];
        let bootstrap = [
            UseBootstrapPeers::DontUseBootstrapPeers,
            UseBootstrapPeers::UseBootstrapPeers { access_points: 0 },
            UseBootstrapPeers::UseBootstrapPeers { access_points: 2 },
        ];
        let mut local_roots_only = 0;
        for l in ledger {
            for ps in [false, true] {
                for b in bootstrap {
                    let expected = match (l, ps, b) {
                        (
                            UseLedgerPeers::Dont,
                            false,
                            UseBootstrapPeers::DontUseBootstrapPeers
                            | UseBootstrapPeers::UseBootstrapPeers { access_points: 0 },
                        ) => LocalRootsOnly,
                        _ => Unrestricted,
                    };
                    let got = read_association_mode(l, ps, b);
                    assert_eq!(got, expected, "({l:?}, peer_sharing={ps}, {b:?})");
                    if got == LocalRootsOnly {
                        local_roots_only += 1;
                    }
                }
            }
        }
        assert_eq!(local_roots_only, 2, "exactly two of the eighteen cases");
    }

    /// The devnet-producer case: LocalRootsOnly with one hot outbound
    /// TRUSTABLE local root satisfies the HAA, in both consensus modes
    /// (Haskell `(LocalRootsOnly, _, _)` matches any mode), with zero
    /// big-ledger peers. A WARM trustable root alone satisfies it too: the
    /// branch has no active-peer clause.
    #[test]
    fn haa_local_roots_only_trustable_root_satisfies_both_modes() {
        for genesis in [false, true] {
            let mut pm = pm_local_roots_only();
            pm.set_genesis_mode(genesis);
            let root: SocketAddr = "127.0.0.1:3002".parse().unwrap();
            pm.add_local_root_group(LocalRootGroupInfo {
                name: "relay".into(),
                addrs: vec![root],
                hot_valency: 1,
                warm_valency: 1,
                diffusion_mode: None,
                behind_firewall: false,
                trustable: true,
            });
            pm.peer_connected(&root, ConnectionDirection::Outbound);
            assert!(
                pm.haa_satisfied(5),
                "genesis={genesis}: warm trustable root"
            );
            pm.inner.promote_to_hot(&root);
            assert!(pm.haa_satisfied(5), "genesis={genesis}: hot trustable root");
            assert_eq!(pm.active_big_ledger_peer_count(), 0);
            assert_eq!(pm.gsm_active_blp_signal(5), 5);
        }
    }

    /// `viewEstablishedPeers ⊆ trustableLocalRootSet` holds vacuously with
    /// no established peer at all (Haskell `Set.isSubsetOf` on the empty
    /// set), the case of a producer that has lost its relay.
    #[test]
    fn haa_local_roots_only_no_established_peer_is_vacuously_trusted() {
        let mut pm = pm_local_roots_only();
        pm.set_genesis_mode(true);
        pm.add_local_root_group(LocalRootGroupInfo {
            name: "relay".into(),
            addrs: vec!["127.0.0.1:3002".parse().unwrap()],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall: false,
            trustable: true,
        });
        assert!(pm.haa_satisfied(5));
    }

    /// A local root whose group is NOT `trustable` is not in
    /// `trustableLocalRootSet`: established, it makes LocalRootsOnly
    /// UntrustedState (unchanged from before: no branch accepted it).
    #[test]
    fn haa_local_roots_only_non_trustable_root_is_untrusted() {
        for genesis in [false, true] {
            let mut pm = pm_local_roots_only();
            pm.set_genesis_mode(genesis);
            add_hot_local_root(&mut pm, "127.0.0.1:3002", false);
            assert!(!pm.haa_satisfied(5), "genesis={genesis}");
            // Next to a trustable root it still breaks the subset check.
            add_hot_local_root(&mut pm, "127.0.0.1:3003", true);
            assert!(!pm.haa_satisfied(5), "genesis={genesis}");
        }
    }

    /// An OUTBOUND connection to a peer that is not a local root breaks
    /// LocalRootsOnly (unchanged: it was untrusted before too).
    #[test]
    fn haa_local_roots_only_outbound_non_local_root_is_untrusted() {
        for genesis in [false, true] {
            let mut pm = pm_local_roots_only();
            pm.set_genesis_mode(genesis);
            add_hot_local_root(&mut pm, "127.0.0.1:3002", true);
            assert!(pm.haa_satisfied(5));
            let other: SocketAddr = "203.0.113.7:3001".parse().unwrap();
            pm.peer_connected(&other, ConnectionDirection::Outbound);
            assert!(
                !pm.haa_satisfied(5),
                "genesis={genesis}: a warm outbound non-local-root peer"
            );
            pm.inner.promote_to_hot(&other);
            assert!(
                !pm.haa_satisfied(5),
                "genesis={genesis}: a hot outbound non-local-root peer"
            );
        }
    }

    /// INBOUND peers are not in Haskell's outbound `establishedPeers`, so a
    /// downstream peer connecting to a LocalRootsOnly node does not break it
    /// (as `test_haa_ignores_inbound_peers` pins for the bootstrap branch).
    #[test]
    fn haa_local_roots_only_ignores_inbound_peers() {
        let mut pm = pm_local_roots_only();
        pm.set_genesis_mode(true);
        add_hot_local_root(&mut pm, "127.0.0.1:3002", true);
        let downstream: SocketAddr = "127.0.0.1:3010".parse().unwrap();
        pm.peer_connected(&downstream, ConnectionDirection::Inbound);
        pm.inner.promote_to_hot(&downstream);
        assert!(pm.haa_satisfied(5), "inbound downstream must be ignored");
    }

    /// `UseBootstrapPeers []` with no ledger peers and peer sharing off is
    /// `LocalRootsOnly` too (`readAssociationMode`'s `null config` case).
    #[test]
    fn haa_empty_bootstrap_list_without_ledger_or_sharing_is_local_roots_only() {
        let mut pm = NodePeerManager::new(PeerManagerConfig {
            peer_sharing_enabled: false,
            use_ledger_peers: UseLedgerPeers::Dont,
            use_bootstrap_peers: UseBootstrapPeers::UseBootstrapPeers { access_points: 0 },
            ..PeerManagerConfig::default()
        });
        assert_eq!(pm.association_mode(), AssociationMode::LocalRootsOnly);
        pm.set_genesis_mode(true);
        add_hot_local_root(&mut pm, "127.0.0.1:3002", true);
        assert!(pm.haa_satisfied(5));
    }

    /// Unchanged: each input that makes the node `Unrestricted` takes the
    /// devnet-producer peer set (one hot trustable local root, no BLPs) out
    /// of the LocalRootsOnly branch, so it is NOT satisfied in Genesis mode
    /// (BLP quorum branch, or bootstrap branch with no hot bootstrap peer)
    /// — and a five-BLP quorum then satisfies the ledger-peer relay.
    #[test]
    fn haa_unrestricted_inputs_keep_the_old_branches() {
        let cases = [
            (
                "relay with ledger peers",
                UseLedgerPeers::Always,
                false,
                UseBootstrapPeers::DontUseBootstrapPeers,
            ),
            (
                "peer sharing on",
                UseLedgerPeers::Dont,
                true,
                UseBootstrapPeers::DontUseBootstrapPeers,
            ),
            (
                "non-empty bootstrapPeers",
                UseLedgerPeers::Dont,
                false,
                UseBootstrapPeers::UseBootstrapPeers { access_points: 1 },
            ),
        ];
        for (name, l, ps, b) in cases {
            let mut pm = NodePeerManager::new(PeerManagerConfig {
                peer_sharing_enabled: ps,
                use_ledger_peers: l,
                use_bootstrap_peers: b,
                ..PeerManagerConfig::default()
            });
            assert_eq!(
                pm.association_mode(),
                AssociationMode::Unrestricted,
                "{name}"
            );
            pm.set_genesis_mode(true);
            add_hot_local_root(&mut pm, "127.0.0.1:3002", true);
            assert!(!pm.haa_satisfied(5), "{name}: hot trustable root alone");
            if b == UseBootstrapPeers::DontUseBootstrapPeers {
                add_hot_blps(&mut pm, 0..5);
                assert!(pm.haa_satisfied(5), "{name}: BLP quorum");
            } else {
                let boot: SocketAddr = "3.74.40.92:3001".parse().unwrap();
                pm.add_bootstrap_peer(boot);
                pm.peer_connected(&boot, ConnectionDirection::Outbound);
                pm.inner.promote_to_hot(&boot);
                assert!(pm.haa_satisfied(5), "{name}: hot bootstrap peer");
            }
        }
    }

    /// The documented from-genesis property: a node with bootstrap relays
    /// configured satisfies the HAA via them — with ZERO big-ledger peers —
    /// in both consensus modes (Haskell `(Unrestricted, UseBootstrapPeers{},
    /// _)` matches `_` for the mode).
    #[test]
    fn haa_bootstrap_branch_satisfied_with_zero_blps_both_modes() {
        for genesis in [false, true] {
            let mut pm = pm_using_bootstrap_peers();
            pm.set_genesis_mode(genesis);
            let boot: SocketAddr = "3.74.40.92:3001".parse().unwrap();
            pm.add_bootstrap_peer(boot);
            pm.peer_connected(&boot, ConnectionDirection::Outbound);
            pm.inner.promote_to_hot(&boot);
            assert!(
                pm.haa_satisfied(5),
                "genesis={genesis}: a hot bootstrap relay satisfies the HAA \
                 with zero BLPs"
            );
        }
    }

    #[test]
    fn test_effective_diffusion_mode_per_group() {
        let mut pm = NodePeerManager::new(PeerManagerConfig {
            diffusion_mode: DiffusionMode::InitiatorAndResponder,
            ..PeerManagerConfig::default()
        });

        let relay: SocketAddr = "1.2.3.4:3001".parse().unwrap();
        let bp_relay: SocketAddr = "10.0.0.1:3001".parse().unwrap();
        let unknown: SocketAddr = "8.8.8.8:3001".parse().unwrap();

        pm.add_local_root_group(LocalRootGroupInfo {
            name: "relays".into(),
            addrs: vec![relay],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall: false,
            trustable: false,
        });
        pm.add_local_root_group(LocalRootGroupInfo {
            name: "bp-relays".into(),
            addrs: vec![bp_relay],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: Some(DiffusionMode::InitiatorOnly),
            behind_firewall: false,
            trustable: false,
        });

        // Relay inherits node-level default.
        assert_eq!(
            pm.effective_diffusion_mode(&relay),
            DiffusionMode::InitiatorAndResponder
        );
        // BP relay uses per-group override.
        assert_eq!(
            pm.effective_diffusion_mode(&bp_relay),
            DiffusionMode::InitiatorOnly
        );
        // Unknown peer falls back to node-level.
        assert_eq!(
            pm.effective_diffusion_mode(&unknown),
            DiffusionMode::InitiatorAndResponder
        );
    }

    /// The ten peers that are shared are others after 823 s, and the same ones
    /// until then.
    #[test]
    fn the_peers_we_share_change_after_823_seconds() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let start = pm.share_order.1;
        for n in 1..=100 {
            let peer = SocketAddr::from(([1, 1, 1, n], 3001));
            pm.add_shared_peer(peer);
            pm.inner.get_peer_mut(&peer).unwrap().reached = true;
        }
        let at = |secs| pm.peers_to_share(255, start + std::time::Duration::from_secs(secs));
        assert_eq!(at(0).len(), 10);
        assert_eq!(at(0), at(822));
        assert_ne!(at(0), at(823));
    }

    #[test]
    fn test_behind_firewall() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let fw_addr: SocketAddr = "10.0.0.1:3001".parse().unwrap();
        let normal_addr: SocketAddr = "1.2.3.4:3001".parse().unwrap();
        let unknown_addr: SocketAddr = "8.8.8.8:3001".parse().unwrap();

        pm.add_local_root_group(LocalRootGroupInfo {
            name: "firewall-group".into(),
            addrs: vec![fw_addr],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall: true,
            trustable: false,
        });
        pm.add_local_root_group(LocalRootGroupInfo {
            name: "normal-group".into(),
            addrs: vec![normal_addr],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall: false,
            trustable: false,
        });

        assert!(pm.is_behind_firewall(&fw_addr));
        assert!(!pm.is_behind_firewall(&normal_addr));
        assert!(!pm.is_behind_firewall(&unknown_addr));
    }

    #[test]
    fn test_is_self_addr_exact_match() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let addr: SocketAddr = "1.2.3.4:3001".parse().unwrap();
        pm.set_local_addr(addr);
        assert!(pm.is_self_addr(addr));
        assert!(!pm.is_self_addr("5.6.7.8:3001".parse().unwrap()));
    }

    #[test]
    fn test_is_self_addr_wildcard_loopback() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        // Bind on 0.0.0.0:3001 — loopback on same port is self.
        pm.set_local_addr("0.0.0.0:3001".parse().unwrap());
        assert!(pm.is_self_addr("127.0.0.1:3001".parse().unwrap()));
        assert!(pm.is_self_addr("0.0.0.0:3001".parse().unwrap()));
        // Different port is not self.
        assert!(!pm.is_self_addr("127.0.0.1:3002".parse().unwrap()));
        // Non-loopback on same port is not self (could be a real peer).
        assert!(!pm.is_self_addr("1.2.3.4:3001".parse().unwrap()));
    }

    #[test]
    fn test_is_self_addr_no_local_addr() {
        let pm = NodePeerManager::new(PeerManagerConfig::default());
        assert!(!pm.is_self_addr("127.0.0.1:3001".parse().unwrap()));
    }

    #[test]
    fn test_add_ledger_peer_rejects_self_loopback() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        pm.set_local_addr("0.0.0.0:3001".parse().unwrap());
        pm.add_ledger_peer("127.0.0.1:3001".parse().unwrap());
        // Should not be added — it's us.
        assert_eq!(pm.inner.count_by_state(PeerState::Cold), 0);
    }

    #[test]
    fn test_is_non_public_ip_v4_classes() {
        // Non-public — must reject from peer-sharing / ledger sources.
        assert!(is_non_public_ip("127.0.0.1".parse().unwrap()));
        assert!(is_non_public_ip("0.0.0.0".parse().unwrap()));
        assert!(is_non_public_ip("10.0.0.1".parse().unwrap()));
        assert!(is_non_public_ip("172.16.5.5".parse().unwrap()));
        assert!(is_non_public_ip("192.168.1.1".parse().unwrap()));
        assert!(is_non_public_ip("169.254.1.1".parse().unwrap())); // link-local
        assert!(is_non_public_ip("224.0.0.1".parse().unwrap())); // multicast
        assert!(is_non_public_ip("255.255.255.255".parse().unwrap())); // broadcast
        assert!(is_non_public_ip("100.64.0.1".parse().unwrap())); // CGNAT
        assert!(is_non_public_ip("192.0.2.1".parse().unwrap())); // doc TEST-NET-1

        // Public — must accept.
        assert!(!is_non_public_ip("8.8.8.8".parse().unwrap()));
        assert!(!is_non_public_ip("1.1.1.1".parse().unwrap()));
        assert!(!is_non_public_ip("220.240.140.41".parse().unwrap()));
    }

    #[test]
    fn test_is_non_public_ip_v6_classes() {
        assert!(is_non_public_ip("::1".parse().unwrap()));
        assert!(is_non_public_ip("::".parse().unwrap()));
        assert!(is_non_public_ip("fe80::1".parse().unwrap())); // link-local
        assert!(is_non_public_ip("fc00::1".parse().unwrap())); // unique-local
        assert!(is_non_public_ip("ff02::1".parse().unwrap())); // multicast
        assert!(is_non_public_ip("2001:db8::1".parse().unwrap())); // documentation

        assert!(!is_non_public_ip("2606:4700:4700::1111".parse().unwrap())); // public
    }

    /// Peer sharing gives no private IPv4 host in the form of an IPv6 address either.
    #[test]
    fn a_shared_peer_with_a_private_ipv4_address_inside_is_refused() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        for ip in [
            "::ffff:10.0.0.1",
            "::ffff:0:10.0.0.1",
            "::10.0.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b:1::1",
            "2002:a00:1::1",
        ] {
            pm.add_shared_peer(format!("[{ip}]:3001").parse().unwrap());
            assert_eq!(pm.inner.count_by_state(PeerState::Cold), 0, "{ip}");
        }
        pm.add_shared_peer("[64:ff9b::8.8.8.8]:3001".parse().unwrap());
        assert_eq!(pm.inner.count_by_state(PeerState::Cold), 1);
    }

    /// `::ffff:1.1.1.1` and `1.1.1.1` are one peer, whichever comes first and from
    /// wherever. A NAT64 address stays a peer of its own.
    #[test]
    fn an_ipv4_mapped_address_is_the_ipv4_peer() {
        let v4: SocketAddr = "1.1.1.1:3001".parse().unwrap();
        let mapped: SocketAddr = "[::ffff:1.1.1.1]:3001".parse().unwrap();
        let big = |pm: &mut NodePeerManager, addr| {
            pm.complete_big_ledger_peer_request(std::time::Instant::now(), answer(&[addr]));
        };
        let ways: [fn(&mut NodePeerManager, SocketAddr); 3] = [
            NodePeerManager::add_config_peer,
            |pm, addr| {
                pm.add_ledger_peer(addr);
            },
            NodePeerManager::add_shared_peer,
        ];
        for add in ways {
            let mut pm = NodePeerManager::new(PeerManagerConfig::default());
            add(&mut pm, mapped);
            assert!(pm.inner.get_peer(&v4).is_some());
            add(&mut pm, v4);
            assert_eq!(pm.inner.count_by_state(PeerState::Cold), 1);
        }
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        pm.add_config_peer(v4);
        big(&mut pm, mapped);
        assert!(pm.big_ledger_peers().is_empty(), "it is a configured peer");
        pm.add_shared_peer("[64:ff9b::1.1.1.1]:3001".parse().unwrap());
        assert_eq!(pm.inner.count_by_state(PeerState::Cold), 2);
    }

    #[test]
    fn our_own_address_is_known_in_its_other_forms() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let is_self = |pm: &NodePeerManager, addr: &str| pm.is_self_addr(addr.parse().unwrap());
        pm.set_local_addr("8.8.8.8:3001".parse().unwrap());
        assert!(is_self(&pm, "[::ffff:8.8.8.8]:3001"));
        assert!(is_self(&pm, "[64:ff9b::8.8.8.8]:3001"));
        assert!(!is_self(&pm, "[64:ff9b::8.8.8.8]:3002"));
        assert!(!is_self(&pm, "[64:ff9b::8.8.4.4]:3001"));
        assert!(!is_self(&pm, "[2002:808:808::1]:3001"), "a host behind it");

        pm.set_local_addr("[::]:3001".parse().unwrap());
        assert!(is_self(&pm, "127.0.0.1:3001"));
        assert!(is_self(&pm, "[::1]:3001"));
        assert!(!is_self(&pm, "127.0.0.1:3002"));
        assert!(!is_self(&pm, "8.8.8.8:3001"));
    }

    #[test]
    fn test_add_shared_peer_rejects_non_public() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        // None of these should be admitted as peer-sharing candidates.
        pm.add_shared_peer("127.0.0.1:3001".parse().unwrap());
        pm.add_shared_peer("10.0.0.1:3001".parse().unwrap());
        pm.add_shared_peer("192.168.1.1:3001".parse().unwrap());
        pm.add_shared_peer("169.254.1.1:3001".parse().unwrap());
        pm.add_shared_peer("[fe80::1]:3001".parse().unwrap());
        assert_eq!(pm.inner.count_by_state(PeerState::Cold), 0);

        // A public IP IS admitted.
        pm.add_shared_peer("8.8.8.8:3001".parse().unwrap());
        assert_eq!(pm.inner.count_by_state(PeerState::Cold), 1);
    }

    #[test]
    fn test_add_ledger_peer_rejects_non_public() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        pm.set_local_addr("0.0.0.0:3001".parse().unwrap());
        pm.add_ledger_peer("10.0.0.1:3001".parse().unwrap());
        pm.add_ledger_peer("192.168.1.1:3001".parse().unwrap());
        assert_eq!(pm.inner.count_by_state(PeerState::Cold), 0);

        pm.add_ledger_peer("8.8.8.8:3001".parse().unwrap());
        assert_eq!(pm.inner.count_by_state(PeerState::Cold), 1);
    }

    #[test]
    fn the_ips_of_every_local_root_group_are_exempt_from_the_rate_limit() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        pm.add_local_root_group(LocalRootGroupInfo {
            name: "co-located-relay".into(),
            addrs: vec!["127.0.0.1:3002".parse().unwrap()],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall: false,
            trustable: false,
        });
        pm.add_local_root_group(LocalRootGroupInfo {
            name: "external".into(),
            addrs: vec!["8.8.8.8:3001".parse().unwrap()],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall: false,
            trustable: false,
        });

        assert!(pm.is_static_topology_ip("127.0.0.1".parse().unwrap()));
        assert!(pm.is_static_topology_ip("8.8.8.8".parse().unwrap()));
        assert!(!pm.is_static_topology_ip("8.8.4.4".parse().unwrap()));
    }

    /// #703 fix B — inbound connection marks the peer as fresh-inbound and
    /// `fresh_inbound_set` reports it during the maturation window.
    #[test]
    fn inbound_peer_marked_fresh_within_window() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let addr: SocketAddr = "203.0.113.5:3001".parse().unwrap();
        pm.peer_connected(&addr, ConnectionDirection::Inbound);
        assert_eq!(pm.fresh_inbound_count(), 1);

        // 14:59 — still fresh.
        let now = std::time::Instant::now();
        let fresh = pm.fresh_inbound_set(now + std::time::Duration::from_secs(14 * 60 + 59));
        assert!(fresh.contains(&addr));
    }

    /// After the maturation window passes, the peer is no longer reported
    /// as fresh (filtered out at query time).
    #[test]
    fn inbound_peer_matures_after_15_minutes() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let addr: SocketAddr = "203.0.113.5:3001".parse().unwrap();
        pm.peer_connected(&addr, ConnectionDirection::Inbound);

        // 15:01 — matured.
        let now = std::time::Instant::now();
        let fresh = pm.fresh_inbound_set(now + std::time::Duration::from_secs(15 * 60 + 1));
        assert!(!fresh.contains(&addr));
    }

    /// #1003 — `gc_fresh_inbound` must actually SHRINK the underlying map
    /// once entries mature, not merely agree that they're no longer
    /// "fresh" when asked. `fresh_inbound_set`'s read-time filter already
    /// makes maturity observable without any GC call (this same window is
    /// exercised above by `inbound_peer_matures_after_15_minutes`) — the
    /// only thing `gc_fresh_inbound` adds is bounding the map's SIZE for a
    /// peer that never disconnects, so the assertion here is specifically
    /// about `fresh_inbound_count()` (backed by `self.fresh_inbound.len()`)
    /// dropping, which nothing else in the API can produce for a
    /// still-connected peer.
    #[test]
    fn gc_fresh_inbound_shrinks_map_after_maturation() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let addr: SocketAddr = "203.0.113.5:3001".parse().unwrap();
        pm.peer_connected(&addr, ConnectionDirection::Inbound);
        assert_eq!(pm.fresh_inbound_count(), 1);

        let now = std::time::Instant::now();

        // Still within the maturation window: GC removes nothing, the
        // entry is both "fresh" AND present in the map.
        let removed_early = pm.gc_fresh_inbound(now + std::time::Duration::from_secs(60));
        assert_eq!(removed_early, 0, "must not evict an immature entry");
        assert_eq!(pm.fresh_inbound_count(), 1);

        // Past the maturation window, peer still connected (no
        // peer_disconnected call — that path is covered separately by
        // `disconnect_clears_fresh_inbound`). Before GC, the entry is
        // provably still IN the map even though it no longer reads as
        // fresh, which is exactly the standing-cost `gc_fresh_inbound`'s
        // doc comment describes.
        let after_maturity = now + std::time::Duration::from_secs(15 * 60 + 1);
        assert!(
            !pm.fresh_inbound_set(after_maturity).contains(&addr),
            "matured peer must already read as non-fresh before any GC"
        );
        assert_eq!(
            pm.fresh_inbound_count(),
            1,
            "matured entry is filtered at read time, not yet removed from the map"
        );

        // GC must now observably shrink the map: both its return value AND
        // fresh_inbound_count() must reflect the removal.
        let removed = pm.gc_fresh_inbound(after_maturity);
        assert_eq!(
            removed, 1,
            "gc_fresh_inbound must report the one matured entry it evicted"
        );
        assert_eq!(
            pm.fresh_inbound_count(),
            0,
            "gc_fresh_inbound must actually remove the matured entry from the map"
        );

        // A second GC pass on an already-clean map removes nothing further.
        assert_eq!(pm.gc_fresh_inbound(after_maturity), 0);
    }

    /// Governor-initiated disconnect goes Hot/Warm → Cooling → Cold:
    /// `mark_terminating` enters Cooling, `peer_disconnected` completes
    /// the Cooling → Cold transition. Re-promotion is blocked while in
    /// Cooling (mirrors Haskell `updateUnlessCoolingOrCold`).
    #[test]
    fn governor_disconnect_goes_through_cooling() {
        use dugite_network::peer::manager::PeerState;
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let addr: SocketAddr = "203.0.113.5:3001".parse().unwrap();
        pm.peer_connected(&addr, ConnectionDirection::Outbound);
        // Warm → Hot to set up the canonical demotion path.
        pm.inner.promote_to_hot(&addr);
        assert_eq!(pm.hot_peer_count(), 1);

        // Governor decides to disconnect → mark_terminating fires.
        pm.mark_terminating(&addr);
        assert_eq!(
            pm.inner.count_by_state(PeerState::Cooling),
            1,
            "mark_terminating must demote Hot → Cooling"
        );
        assert_eq!(
            pm.hot_peer_count(),
            0,
            "Hot count drops immediately on mark_terminating"
        );
        assert!(
            pm.inner.get_peer(&addr).unwrap().state.is_cooling_or_cold(),
            "Cooling must satisfy is_cooling_or_cold for governor checks"
        );

        // Connection torn down → peer_disconnected completes Cooling → Cold.
        pm.peer_disconnected(&addr);
        assert_eq!(
            pm.inner.count_by_state(PeerState::Cold),
            1,
            "peer_disconnected must complete the Cooling → Cold transition"
        );
        assert_eq!(pm.inner.count_by_state(PeerState::Cooling), 0);
    }

    /// Remote-initiated disconnect (TCP RST detected by cleanup_dead_connections)
    /// bypasses `mark_terminating` and lands directly in `peer_disconnected`.
    /// `peer_disconnected` must still handle Warm/Hot → Cold via the
    /// `demote_to_cold` fallback in that case (no prior Cooling state).
    #[test]
    fn remote_initiated_disconnect_skips_cooling_gracefully() {
        use dugite_network::peer::manager::PeerState;
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let addr: SocketAddr = "203.0.113.5:3001".parse().unwrap();
        pm.peer_connected(&addr, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&addr);

        // No mark_terminating — connection died unexpectedly, detected at
        // cleanup_dead_connections time.
        pm.peer_disconnected(&addr);
        assert_eq!(
            pm.inner.count_by_state(PeerState::Cold),
            1,
            "Remote-initiated close must still land Cold"
        );
    }

    /// Outbound peers MUST NOT enter the maturation window — they come from
    /// known topology / ledger / DNS sources and have already been vetted.
    #[test]
    fn outbound_peer_not_marked_fresh() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let addr: SocketAddr = "203.0.113.5:3001".parse().unwrap();
        pm.peer_connected(&addr, ConnectionDirection::Outbound);
        assert_eq!(pm.fresh_inbound_count(), 0);
    }

    /// Local root inbound peers are exempt — the topology file is the
    /// operator's trusted whitelist and hot_valency must be honoured
    /// immediately.
    #[test]
    fn inbound_local_root_peer_exempt_from_maturation() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let addr: SocketAddr = "10.0.0.1:3001".parse().unwrap();
        pm.add_local_root_group(LocalRootGroupInfo {
            name: "bp".into(),
            addrs: vec![addr],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall: false,
            trustable: false,
        });
        pm.peer_connected(&addr, ConnectionDirection::Inbound);
        assert_eq!(
            pm.fresh_inbound_count(),
            0,
            "local-root inbound must skip maturation gate"
        );
    }

    /// Strangers come and go, from one address and from many. The table holds them only
    /// while they are connected, so the peers we know keep their places.
    #[test]
    fn inbound_connections_leave_nothing_in_the_table() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let known: Vec<SocketAddr> = (0..150)
            .map(|i| format!("8.8.4.{i}:3001").parse().unwrap())
            .collect();
        for addr in &known {
            assert!(pm.add_ledger_peer(*addr));
        }
        let one = |i: u32| SocketAddr::new("203.0.113.5".parse().unwrap(), 10_000 + i as u16);
        let many = |i: u32| SocketAddr::new(IpAddr::V4((0xCB00_0000 + i).into()), 3001);
        for stranger in [&one as &dyn Fn(u32) -> SocketAddr, &many] {
            for round in 0..10 {
                let connected: Vec<_> = (0..300).map(|i| stranger(round * 300 + i)).collect();
                for addr in &connected {
                    pm.peer_connected(addr, ConnectionDirection::Inbound);
                }
                assert_eq!(pm.connected_peer_count(), 300);
                assert_eq!(pm.inner.total_peers(), 150);
                for (i, addr) in connected.iter().enumerate() {
                    pm.peer_disconnected(addr);
                    if i % 2 == 0 {
                        // It died: the failure of a peer that is not known.
                        pm.established_peer_failed(addr, std::time::Duration::ZERO);
                    }
                }
                assert_eq!(pm.inner.total_peers(), 150);
            }
        }
        assert!(known.iter().all(|a| pm.inner.get_peer(a).is_some()));
        assert_eq!(pm.connected_peer_count(), 0);
    }

    /// A peer that something else names stays known without its connection.
    #[test]
    fn an_inbound_peer_that_is_named_stays_known() {
        let addr: SocketAddr = "8.8.8.8:3001".parse().unwrap();
        type Name = fn(&mut NodePeerManager, SocketAddr);
        let names: [(Name, PeerSource); 3] = [
            (|pm, a| pm.add_config_peer(a), PeerSource::Topology),
            (|pm, a| assert!(pm.add_ledger_peer(a)), PeerSource::Ledger),
            (|pm, a| pm.add_shared_peer(a), PeerSource::PeerSharing),
        ];
        for (name, source) in names {
            let mut pm = NodePeerManager::new(PeerManagerConfig::default());
            pm.peer_connected(&addr, ConnectionDirection::Inbound);
            name(&mut pm, addr);
            pm.peer_disconnected(&addr);
            assert_eq!(pm.inner.get_peer(&addr).map(|p| p.source), Some(source));
        }
    }

    /// Those that stay connected for 15 minutes are kept, 10 a minute and only up to the
    /// target.
    #[test]
    fn mature_inbound_peers_are_kept_up_to_the_target() {
        let start = std::time::Instant::now();
        let after = |secs| start + std::time::Duration::from_secs(secs);
        let peers = |sharing: bool, duplex: bool| {
            let mut pm = NodePeerManager::new(PeerManagerConfig {
                peer_sharing_enabled: sharing,
                ..Default::default()
            });
            assert!(pm.add_ledger_peer("8.8.4.4:3001".parse().unwrap()));
            for i in 0..30 {
                let addr = format!("203.0.113.{i}:3001").parse().unwrap();
                pm.peer_connected(&addr, ConnectionDirection::Inbound);
                pm.connections_changed(&addr, false, true);
                if !duplex {
                    pm.inbound_is_unidirectional(&addr);
                }
            }
            pm
        };
        for (sharing, duplex) in [(false, true), (true, false)] {
            assert_eq!(
                peers(sharing, duplex).adopt_inbound_peers(after(1000), 100),
                0
            );
        }

        let mut pm = peers(true, true);
        assert_eq!(pm.adopt_inbound_peers(after(890), 16), 0, "fresh");
        assert_eq!(pm.adopt_inbound_peers(after(1000), 1), 0, "at the target");
        assert_eq!(pm.adopt_inbound_peers(after(1000), 16), 10);
        assert_eq!((pm.cold_peer_count(), pm.warm_peer_count()), (11, 0));
        assert_eq!(pm.adopt_inbound_peers(after(1059), 16), 0, "too soon");
        assert_eq!(
            pm.adopt_inbound_peers(after(1060), 16),
            5,
            "up to the target"
        );
        assert_eq!(pm.adopt_inbound_peers(after(1120), 16), 0);
        for i in 0..30 {
            pm.peer_disconnected(&format!("203.0.113.{i}:3001").parse().unwrap());
        }
        assert_eq!(pm.inner.total_peers(), 16);
    }

    /// `peer_disconnected` cleans up the fresh-inbound entry so a reconnect
    /// restarts the maturation window from zero.
    #[test]
    fn disconnect_clears_fresh_inbound() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let addr: SocketAddr = "203.0.113.5:3001".parse().unwrap();
        pm.peer_connected(&addr, ConnectionDirection::Inbound);
        assert_eq!(pm.fresh_inbound_count(), 1);
        pm.peer_disconnected(&addr);
        assert_eq!(pm.fresh_inbound_count(), 0);
    }

    /// Haskell parity: maturation delay is exactly 15 min.
    #[test]
    fn inbound_mature_peer_delay_pinned() {
        assert_eq!(
            INBOUND_MATURE_PEER_DELAY,
            std::time::Duration::from_secs(15 * 60),
            "Haskell InboundGovernor.inboundMaturePeerDelay"
        );
    }

    // ─── Big-ledger-peer requests (BigLedgerPeers.hs) ──────────────────────

    fn blp(i: u8) -> SocketAddr {
        format!("198.18.4.{i}:3001").parse().unwrap()
    }

    fn secs(s: u64) -> std::time::Duration {
        std::time::Duration::from_secs(s)
    }

    fn answer(addrs: &[SocketAddr]) -> LedgerPeerAnswer {
        LedgerPeerAnswer::BigLedgerPeers(addrs.iter().copied().collect(), secs(5))
    }

    /// No source yet, and no public root answered.
    fn no_source() -> LedgerPeerAnswer {
        LedgerPeerAnswer::PublicRoots(Default::default(), secs(60))
    }

    /// `belowTarget`: enabled, below target, none in progress, retry time
    /// reached (initially `Time 0`: at once). The size is `target - known`.
    #[test]
    fn a_big_ledger_peer_request_is_due_below_target_only() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let t0 = std::time::Instant::now();
        assert_eq!(
            pm.big_ledger_peer_request_due(t0, 15, true),
            Some(15),
            "the first at once"
        );
        assert_eq!(
            pm.big_ledger_peer_request_due(t0, 15, false),
            None,
            "not enabled"
        );
        assert_eq!(
            pm.big_ledger_peer_request_due(t0, 0, true),
            None,
            "target 0"
        );
        pm.begin_ledger_peer_request(LedgerPeersKind::Big);
        assert_eq!(
            pm.big_ledger_peer_request_due(t0, 15, true),
            None,
            "one in progress"
        );
        let added = pm.complete_big_ledger_peer_request(t0, answer(&[blp(1), blp(2)]));
        assert_eq!(added, vec![blp(1), blp(2)]);
        // New peers: the next request waits the answer's TTL (5 s).
        let just_before = t0 + secs(5) - std::time::Duration::from_millis(1);
        assert_eq!(pm.big_ledger_peer_request_due(just_before, 15, true), None);
        assert_eq!(
            pm.big_ledger_peer_request_due(t0 + secs(5), 15, true),
            Some(13)
        );
        assert_eq!(
            pm.big_ledger_peer_request_due(t0 + secs(5), 2, true),
            None,
            "at target"
        );
    }

    /// No new peer: the backoff grows and the next request waits
    /// `2^min(backoffs, 8)` s; new peers reset it to the TTL.
    #[test]
    fn an_answer_without_new_peers_backs_off_exponentially_up_to_256_s() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let mut now = std::time::Instant::now();
        let mut waits = Vec::new();
        for _ in 0..10 {
            pm.begin_ledger_peer_request(LedgerPeersKind::Big);
            pm.complete_big_ledger_peer_request(now, no_source());
            let wait = (1..=300u64)
                .find(|s| {
                    pm.big_ledger_peer_request_due(now + secs(*s), 15, true)
                        .is_some()
                })
                .unwrap();
            let just_before = now + secs(wait) - std::time::Duration::from_millis(1);
            assert_eq!(pm.big_ledger_peer_request_due(just_before, 15, true), None);
            waits.push(wait);
            now += secs(wait);
        }
        assert_eq!(waits, vec![2, 4, 8, 16, 32, 64, 128, 256, 256, 256]);
        pm.begin_ledger_peer_request(LedgerPeersKind::Big);
        pm.complete_big_ledger_peer_request(now, answer(&[blp(1)]));
        assert_eq!(
            pm.big_ledger_peer_request_due(now + secs(4), 15, true),
            None
        );
        assert_eq!(
            pm.big_ledger_peer_request_due(now + secs(5), 15, true),
            Some(14),
            "the TTL"
        );
        // An answer of known peers only: no new peer, backoff from 0 again.
        pm.begin_ledger_peer_request(LedgerPeersKind::Big);
        pm.complete_big_ledger_peer_request(now, answer(&[blp(1)]));
        assert_eq!(
            pm.big_ledger_peer_request_due(now + secs(1), 15, true),
            None
        );
        assert!(pm
            .big_ledger_peer_request_due(now + secs(2), 15, true)
            .is_some());
    }

    /// Peers already known as roots keep their class (ordinary ledger peers,
    /// configured peers); peers known only through peer sharing become big
    /// ledger peers.
    #[test]
    fn known_root_peers_keep_their_class() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        pm.add_ledger_peer(blp(1));
        pm.add_config_peer(blp(2));
        pm.add_shared_peer(blp(3));
        pm.begin_ledger_peer_request(LedgerPeersKind::Big);
        let added = pm.complete_big_ledger_peer_request(
            std::time::Instant::now(),
            answer(&[blp(1), blp(2), blp(3), blp(4)]),
        );
        assert_eq!(added, vec![blp(3), blp(4)]);
        assert!(!pm.big_ledger_peers().contains(&blp(1)));
        assert!(!pm.big_ledger_peers().contains(&blp(2)));
    }

    /// `aboveTarget`: above the known target (and above the established
    /// count), cold big ledger peers are forgotten down to the target; never
    /// a warm or hot one, never one being promoted.
    #[test]
    fn above_target_only_cold_big_ledger_peers_are_forgotten() {
        use rand::SeedableRng;
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        pm.begin_ledger_peer_request(LedgerPeersKind::Big);
        let all: Vec<SocketAddr> = (1..=10).map(blp).collect();
        pm.complete_big_ledger_peer_request(std::time::Instant::now(), answer(&all));
        pm.peer_connected(&blp(1), ConnectionDirection::Outbound);
        pm.peer_connected(&blp(2), ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&blp(2));
        let promoting: std::collections::HashSet<SocketAddr> = [blp(3)].into();
        let mut rng = rand::rngs::StdRng::seed_from_u64(1);
        assert!(pm
            .forget_big_ledger_peers_above_target(10, &promoting, &mut rng)
            .is_empty());
        let forgotten = pm.forget_big_ledger_peers_above_target(4, &promoting, &mut rng);
        assert_eq!(forgotten.len(), 6);
        for kept in [blp(1), blp(2), blp(3)] {
            assert!(!forgotten.contains(&kept));
            assert!(pm.big_ledger_peers().contains(&kept));
        }
        for f in &forgotten {
            assert!(pm.inner.get_peer(f).is_none());
            assert!(!pm.big_ledger_peers().contains(f));
        }
        assert_eq!(pm.big_ledger_peers().len(), 4);
        // Target 0: only the one cold peer that is not being promoted goes.
        let forgotten = pm.forget_big_ledger_peers_above_target(0, &promoting, &mut rng);
        assert_eq!(forgotten.len(), 1);
        assert_eq!(pm.big_ledger_peers().len(), 3);
        // Known no more than established + promoting: nothing to forget.
        assert!(pm
            .forget_big_ledger_peers_above_target(0, &promoting, &mut rng)
            .is_empty());
    }

    /// `coldForgetPolicy`: the forgotten are the lowest of `r / (failures+1)`,
    /// so a peer that keeps failing goes first far more often.
    #[test]
    fn peers_with_failures_are_forgotten_first() {
        use rand::SeedableRng;
        let mut rng = rand::rngs::StdRng::seed_from_u64(2);
        let mut failing_first = 0;
        for _ in 0..400 {
            let mut pm = NodePeerManager::new(PeerManagerConfig::default());
            pm.begin_ledger_peer_request(LedgerPeersKind::Big);
            pm.complete_big_ledger_peer_request(
                std::time::Instant::now(),
                answer(&[blp(1), blp(2)]),
            );
            for _ in 0..3 {
                pm.inner.get_peer_mut(&blp(1)).unwrap().record_failure();
            }
            let f = pm.forget_big_ledger_peers_above_target(1, &Default::default(), &mut rng);
            if f == vec![blp(1)] {
                failing_first += 1;
            }
        }
        // P(r1 / 4 < r2) = 7/8 of 400 = 350.
        assert!((325..=375).contains(&failing_first), "{failing_first}");
    }

    /// The first wait after `now` at which a request is due again.
    fn wait_until_due(pm: &NodePeerManager, now: std::time::Instant) -> u64 {
        let wait = (1..=300u64)
            .find(|s| {
                pm.big_ledger_peer_request_due(now + secs(*s), 15, true)
                    .is_some()
            })
            .expect("due within 300 s");
        let just_before = now + secs(wait) - std::time::Duration::from_millis(1);
        assert_eq!(pm.big_ledger_peer_request_due(just_before, 15, true), None);
        wait
    }

    /// The job's exception handler (`BigLedgerPeers.hs` L136-162): the
    /// backoff steps the failure way from `min backoffs 0`, so a failure
    /// after two answers without new peers waits 2 s, not 8 s; repeated
    /// failures wait 2, 4, ... 256 s; and an answer without new peers after
    /// failures restarts from 1 (2 s).
    #[test]
    fn a_failed_big_ledger_peer_request_backs_off_the_failure_way() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let mut now = std::time::Instant::now();
        for expected in [2, 4] {
            pm.begin_ledger_peer_request(LedgerPeersKind::Big);
            pm.complete_big_ledger_peer_request(now, no_source());
            let w = wait_until_due(&pm, now);
            assert_eq!(w, expected);
            now += secs(w);
        }
        let mut waits = Vec::new();
        for _ in 0..10 {
            pm.begin_ledger_peer_request(LedgerPeersKind::Big);
            assert_eq!(pm.big_ledger_peer_request_due(now, 15, true), None);
            pm.fail_ledger_peer_request(LedgerPeersKind::Big, now);
            let w = wait_until_due(&pm, now);
            waits.push(w);
            now += secs(w);
        }
        assert_eq!(waits, vec![2, 4, 8, 16, 32, 64, 128, 256, 256, 256]);
        pm.begin_ledger_peer_request(LedgerPeersKind::Big);
        pm.complete_big_ledger_peer_request(now, no_source());
        assert_eq!(wait_until_due(&pm, now), 2);
    }

    /// No source yet: the public roots answered become public roots (never
    /// big ledger peers), the ones already known keep their class, and the
    /// next request waits their TTL; with none new, the backoff.
    #[test]
    fn public_roots_answered_without_a_source_are_public_roots() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let now = std::time::Instant::now();
        pm.add_ledger_peer(blp(1));
        pm.add_shared_peer(blp(2));
        pm.begin_ledger_peer_request(LedgerPeersKind::Big);
        let added = pm.complete_big_ledger_peer_request(
            now,
            LedgerPeerAnswer::PublicRoots([blp(1), blp(2), blp(3)].into(), secs(60)),
        );
        assert_eq!(added, vec![blp(2), blp(3)]);
        assert!(pm.big_ledger_peers().is_empty());
        assert_eq!(
            pm.inner.get_peer(&blp(1)).unwrap().source,
            PeerSource::Ledger
        );
        for a in [blp(2), blp(3)] {
            assert_eq!(pm.inner.get_peer(&a).unwrap().source, PeerSource::Topology);
        }
        assert_eq!(wait_until_due(&pm, now), 60, "the public roots' TTL");
        pm.begin_ledger_peer_request(LedgerPeersKind::Big);
        let later = now + secs(60);
        pm.complete_big_ledger_peer_request(
            later,
            LedgerPeerAnswer::PublicRoots([blp(3)].into(), secs(60)),
        );
        assert_eq!(wait_until_due(&pm, later), 2, "none new: the backoff");
    }

    /// `policyClearFailCountDelay`: a peer's failure count is cleared 120 s
    /// after it was made hot (`ActivePeers.hs` L575-577), at the first
    /// governor step from then on (`KnownPeers.setCurrentTime`).
    #[test]
    fn the_failure_count_is_cleared_120_s_after_a_hot_promotion() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let a = blp(1);
        pm.add_ledger_peer(a);
        for _ in 0..3 {
            pm.peer_failed(&a);
            pm.last_failure_at.remove(&a);
        }
        assert_eq!(pm.inner.get_peer(&a).unwrap().failure_count, 3);
        let t0 = std::time::Instant::now();
        pm.inner.promote_to_warm(&a);
        pm.peer_activated(&a, t0);
        assert_eq!(pm.inner.get_peer(&a).unwrap().state, PeerState::Hot);
        pm.clear_due_fail_counts(t0 + secs(119));
        assert_eq!(pm.inner.get_peer(&a).unwrap().failure_count, 3);
        pm.clear_due_fail_counts(t0 + secs(120));
        assert_eq!(pm.inner.get_peer(&a).unwrap().failure_count, 0);
    }

    /// A failure before the clear is due drops it (`incrementFailCount`
    /// deletes the peer's `clearFailCountTimes` entry).
    #[test]
    fn a_failure_before_the_clear_drops_it() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let a = blp(1);
        pm.add_ledger_peer(a);
        pm.peer_failed(&a);
        pm.last_failure_at.remove(&a);
        let t0 = std::time::Instant::now();
        pm.peer_activated(&a, t0);
        pm.peer_failed(&a);
        pm.clear_due_fail_counts(t0 + secs(600));
        assert_eq!(pm.inner.get_peer(&a).unwrap().failure_count, 2);
    }

    /// `reportFailures` forgets a peer when its count BEFORE the failure has
    /// reached `policyMaxConnectionRetries` (5): it survives five failures
    /// in a row and is forgotten on the sixth. Roots are never forgotten.
    #[test]
    fn a_ledger_peer_is_forgotten_on_its_sixth_failure_in_a_row() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let ledger = blp(1);
        let root = blp(2);
        pm.add_ledger_peer(ledger);
        pm.add_config_peer(root);
        for i in 1..=5u32 {
            for a in [ledger, root] {
                pm.peer_failed(&a);
                pm.last_failure_at.remove(&a);
            }
            assert_eq!(
                pm.inner.get_peer(&ledger).map(|p| p.failure_count),
                Some(i),
                "after failure {i}"
            );
        }
        pm.peer_failed(&ledger);
        pm.peer_failed(&root);
        assert!(pm.inner.get_peer(&ledger).is_none(), "the sixth forgets it");
        assert_eq!(pm.inner.get_peer(&root).unwrap().failure_count, 6);
    }

    fn local_root_group(addrs: &[SocketAddr]) -> LocalRootGroupInfo {
        LocalRootGroupInfo {
            name: "local-root-0".into(),
            addrs: addrs.to_vec(),
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall: false,
            trustable: false,
        }
    }

    /// Roots and big ledger peers are disjoint (`fromDisjointSets`,
    /// `Governor/Monitor.hs` L382-389): big ledger peers that later become a
    /// local root, a public root or a bootstrap peer are big ledger peers no
    /// more, and as roots they are never forgotten, by the above-target rule
    /// or for failures.
    #[test]
    fn a_big_ledger_peer_that_becomes_a_root_is_one_no_more() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let t0 = std::time::Instant::now();
        pm.complete_big_ledger_peer_request(t0, answer(&[blp(1), blp(2), blp(3), blp(4)]));
        assert_eq!(pm.big_ledger_peers().len(), 4);
        pm.add_local_root_group(local_root_group(&[blp(1)]));
        pm.add_config_peer(blp(2));
        pm.add_bootstrap_peer(blp(3));
        assert_eq!(
            pm.big_ledger_peers().iter().copied().collect::<Vec<_>>(),
            vec![blp(4)]
        );
        for a in [blp(1), blp(2)] {
            assert_eq!(pm.inner.get_peer(&a).unwrap().source, PeerSource::Topology);
        }
        use rand::SeedableRng;
        let mut rng = rand::rngs::StdRng::seed_from_u64(1);
        let forgotten = pm.forget_big_ledger_peers_above_target(0, &Default::default(), &mut rng);
        assert_eq!(forgotten, vec![blp(4)]);
        for _ in 0..10 {
            pm.peer_failed(&blp(1));
            pm.last_failure_at.remove(&blp(1));
        }
        assert!(
            pm.inner.get_peer(&blp(1)).is_some(),
            "a root is never forgotten"
        );
    }

    /// The other order: an answer naming local roots, public roots or
    /// bootstrap peers adds none of them as big ledger peers
    /// (`BigLedgerPeers.hs` L172-175).
    #[test]
    fn an_answer_naming_roots_adds_none_of_them() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        pm.add_local_root_group(local_root_group(&[blp(1)]));
        pm.add_config_peer(blp(2));
        pm.add_bootstrap_peer(blp(3));
        let t0 = std::time::Instant::now();
        let added =
            pm.complete_big_ledger_peer_request(t0, answer(&[blp(1), blp(2), blp(3), blp(4)]));
        assert_eq!(added, vec![blp(4)]);
        assert_eq!(
            pm.big_ledger_peers().iter().copied().collect::<Vec<_>>(),
            vec![blp(4)]
        );
    }

    /// Big ledger peer answers go through the ledger-peer address checks: a
    /// pool's private, loopback or port-0 relay is not added.
    #[test]
    fn big_ledger_peers_are_address_checked() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let odd: Vec<SocketAddr> = ["10.0.0.7:3001", "127.0.0.1:3001", "198.18.4.9:0"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        let good: SocketAddr = "198.18.4.9:3001".parse().unwrap();
        let mut all = odd.clone();
        all.push(good);
        let added = pm.complete_big_ledger_peer_request(std::time::Instant::now(), answer(&all));
        assert_eq!(added, vec![good]);
        assert!(odd
            .iter()
            .all(|a| !pm.big_ledger_peers().contains(a) && pm.inner.get_peer(a).is_none()));
        assert!(!pm.allows_non_public_ledger_peers(), "off by default");
    }

    /// `AllowNonPublicLedgerPeers` (devnets) accepts ledger and big ledger
    /// peers at private and loopback IPs. The node's own address and port 0
    /// stay refused: cardano-node fails those dials anyway (`SelfConn`, a
    /// port-0 connect).
    #[test]
    fn allow_non_public_ledger_peers_accepts_private_relays_only() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let own: SocketAddr = "10.0.0.9:3001".parse().unwrap();
        pm.set_local_addr(own);
        pm.set_allow_non_public_ledger_peers(true);
        let private: Vec<SocketAddr> = ["10.0.0.7:3001", "127.0.0.2:3002", "192.168.1.5:3001"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        let refused: Vec<SocketAddr> = [own, "10.0.0.8:0".parse().unwrap()].to_vec();
        let mut all = private.clone();
        all.extend(&refused);
        let added = pm.complete_big_ledger_peer_request(std::time::Instant::now(), answer(&all));
        let added: std::collections::HashSet<SocketAddr> = added.into_iter().collect();
        assert_eq!(
            added,
            private
                .iter()
                .copied()
                .collect::<std::collections::HashSet<_>>()
        );
        assert!(refused.iter().all(|a| pm.inner.get_peer(a).is_none()));
        // The ordinary ledger peers too.
        let ordinary: SocketAddr = "172.16.0.4:3001".parse().unwrap();
        pm.add_ledger_peer(ordinary);
        assert!(pm.inner.get_peer(&ordinary).is_some());
        pm.add_ledger_peer("172.16.0.5:0".parse().unwrap());
        assert!(pm
            .inner
            .get_peer(&"172.16.0.5:0".parse().unwrap())
            .is_none());
        // Peer sharing keeps its filter: the flag is for ledger peers only.
        let shared: SocketAddr = "172.16.0.6:3001".parse().unwrap();
        pm.add_shared_peer(shared);
        assert!(pm.inner.get_peer(&shared).is_none());
    }

    /// A relay address that the ledger-peer checks refuse stays refused when the peer
    /// is known already, as one that connected to this node is.
    #[test]
    fn a_refused_relay_address_of_a_known_peer_does_not_become_a_ledger_peer() {
        let own: SocketAddr = "1.0.0.9:3001".parse().unwrap();
        let private: SocketAddr = "10.0.0.7:3001".parse().unwrap();
        let public: SocketAddr = "1.0.0.7:3001".parse().unwrap();
        for kind in [LedgerPeersKind::All, LedgerPeersKind::Big] {
            let mut pm = NodePeerManager::new(PeerManagerConfig::default());
            pm.set_local_addr(own);
            for addr in [own, private, public] {
                pm.inner.add_peer(addr, PeerSource::PeerSharing);
            }
            let (addrs, ttl) = (
                std::collections::BTreeSet::from([own, private, public]),
                std::time::Duration::from_secs(60),
            );
            let answer = match kind {
                LedgerPeersKind::All => LedgerPeerAnswer::LedgerPeers(addrs, ttl),
                LedgerPeersKind::Big => LedgerPeerAnswer::BigLedgerPeers(addrs, ttl),
            };
            let added = pm.complete_ledger_peer_request(kind, std::time::Instant::now(), answer);
            assert_eq!(added, vec![public], "{kind:?}");
            for addr in [own, private] {
                let p = pm.inner.get_peer(&addr).expect("still known");
                assert_eq!(p.source, PeerSource::PeerSharing, "{kind:?} {addr}");
                assert!(!pm.big_ledger_peers().contains(&addr), "{kind:?} {addr}");
            }
        }
    }

    /// Every address class through both production entry points for ledger
    /// relays, `add_ledger_peer` (ordinary ledger peers) and
    /// `complete_big_ledger_peer_request` (big ledger peers; the test-only
    /// `add_big_ledger_peer` inserts with no checks), with
    /// `AllowNonPublicLedgerPeers` off (the default) and on. Off: every
    /// non-public class, the node's own address and port 0 are refused. On:
    /// the non-public classes are accepted, and the own address and port 0
    /// are still refused. The public controls are accepted in both modes.
    /// Checked on the peer set, not the predicate.
    #[test]
    fn every_address_class_through_both_ledger_paths_in_both_modes() {
        // (class, address, accepted when off, accepted when on)
        let own: SocketAddr = "1.0.0.9:3001".parse().unwrap();
        let table: &[(&str, &str, bool, bool)] = &[
            ("self", "1.0.0.9:3001", false, false),
            ("self, v4-mapped", "[::ffff:1.0.0.9]:3001", false, false),
            (
                "own ip v4-mapped, other port (control)",
                "[::ffff:1.0.0.9]:3002",
                true,
                true,
            ),
            (
                "nat64 local-use 64:ff9b:1::/48",
                "[64:ff9b:1::a01:203]:3001",
                false,
                true,
            ),
            (
                "nat64 local-use 64:ff9b:1::/48 high",
                "[64:ff9b:1:ffff::1]:3001",
                false,
                true,
            ),
            ("rfc1918 10/8", "10.1.2.3:3001", false, true),
            ("rfc1918 172.16/12 low", "172.16.0.1:3001", false, true),
            ("rfc1918 172.16/12 high", "172.31.255.254:3001", false, true),
            ("rfc1918 192.168/16", "192.168.1.1:3001", false, true),
            ("loopback 127/8", "127.0.0.2:3001", false, true),
            ("loopback ::1", "[::1]:3001", false, true),
            ("link-local 169.254/16", "169.254.10.20:3001", false, true),
            ("link-local fe80::/10", "[fe80::1]:3001", false, true),
            ("link-local fe80::/10 high", "[febf::1]:3001", false, true),
            ("unspecified 0.0.0.0", "0.0.0.0:3001", false, true),
            ("unspecified ::", "[::]:3001", false, true),
            ("this network 0/8", "0.1.2.3:3001", false, true),
            ("cgnat 100.64/10 low", "100.64.0.1:3001", false, true),
            ("cgnat 100.64/10 high", "100.127.255.254:3001", false, true),
            ("multicast 224/4", "224.0.0.251:3001", false, true),
            ("multicast ff00::/8", "[ff02::fb]:3001", false, true),
            ("broadcast", "255.255.255.255:3001", false, true),
            ("unique-local fc00::/7 fc", "[fc00::1]:3001", false, true),
            (
                "unique-local fc00::/7 fd",
                "[fd12:3456::1]:3001",
                false,
                true,
            ),
            (
                "documentation 2001:db8::/32",
                "[2001:db8::1]:3001",
                false,
                true,
            ),
            ("documentation 192.0.2/24", "192.0.2.1:3001", false, true),
            ("v4-mapped loopback", "[::ffff:127.0.0.1]:3001", false, true),
            ("v4-mapped 10/8", "[::ffff:10.1.2.3]:3001", false, true),
            (
                "v4-mapped link-local metadata",
                "[::ffff:169.254.169.254]:3001",
                false,
                true,
            ),
            ("v4-mapped cgnat", "[::ffff:100.64.0.1]:3001", false, true),
            (
                "v4-mapped public control",
                "[::ffff:1.1.1.1]:3001",
                true,
                true,
            ),
            (
                "v4-translated (siit) loopback",
                "[::ffff:0:127.0.0.1]:3001",
                false,
                true,
            ),
            (
                "v4-translated (siit) 10/8",
                "[::ffff:0:10.1.2.3]:3001",
                false,
                true,
            ),
            (
                "v4-translated (siit) link-local metadata",
                "[::ffff:0:169.254.169.254]:3001",
                false,
                true,
            ),
            (
                "v4-translated (siit) cgnat",
                "[::ffff:0:100.64.0.1]:3001",
                false,
                true,
            ),
            (
                "v4-translated (siit) public control",
                "[::ffff:0:1.1.1.1]:3001",
                true,
                true,
            ),
            ("v4-compatible loopback", "[::127.0.0.1]:3001", false, true),
            ("v4-compatible 10/8", "[::10.1.2.3]:3001", false, true),
            (
                "v4-compatible link-local metadata",
                "[::169.254.169.254]:3001",
                false,
                true,
            ),
            ("v4-compatible cgnat", "[::100.64.0.1]:3001", false, true),
            (
                "v4-compatible public control",
                "[::1.1.1.1]:3001",
                true,
                true,
            ),
            (
                "nat64 64:ff9b::/96 loopback",
                "[64:ff9b::127.0.0.1]:3001",
                false,
                true,
            ),
            (
                "nat64 64:ff9b::/96 10/8",
                "[64:ff9b::10.1.2.3]:3001",
                false,
                true,
            ),
            (
                "nat64 64:ff9b::/96 link-local metadata",
                "[64:ff9b::169.254.169.254]:3001",
                false,
                true,
            ),
            (
                "nat64 64:ff9b::/96 cgnat",
                "[64:ff9b::100.64.0.1]:3001",
                false,
                true,
            ),
            (
                "nat64 64:ff9b::/96 public control",
                "[64:ff9b::1.1.1.1]:3001",
                true,
                true,
            ),
            (
                "6to4 2002::/16 loopback",
                "[2002:7f00:0001::1]:3001",
                false,
                true,
            ),
            (
                "6to4 2002::/16 10/8",
                "[2002:0a01:0203::1]:3001",
                false,
                true,
            ),
            (
                "6to4 2002::/16 link-local metadata",
                "[2002:a9fe:a9fe::1]:3001",
                false,
                true,
            ),
            (
                "6to4 2002::/16 cgnat",
                "[2002:6440:0001::1]:3001",
                false,
                true,
            ),
            (
                "6to4 2002::/16 public control",
                "[2002:0101:0101::1]:3001",
                true,
                true,
            ),
            ("port 0, public v4", "1.1.1.1:0", false, false),
            ("port 0, public v6", "[2606:4700::1111]:0", false, false),
            ("public v4 control", "1.1.1.1:3001", true, true),
            (
                "public v4 control below cgnat",
                "100.63.255.254:3001",
                true,
                true,
            ),
            (
                "public v4 control above cgnat",
                "100.128.0.1:3001",
                true,
                true,
            ),
            ("public v6 control", "[2606:4700::1111]:3001", true, true),
        ];
        for allow in [false, true] {
            for &(class, addr, off, on) in table {
                let addr: SocketAddr = addr.parse().unwrap();
                let want = if allow { on } else { off };
                // An IPv4-mapped address is kept as the IPv4 one.
                let known_as = canonical(addr);
                let fresh = || {
                    let mut pm = NodePeerManager::new(PeerManagerConfig::default());
                    pm.set_local_addr(own);
                    if allow {
                        pm.set_allow_non_public_ledger_peers(true);
                    }
                    pm
                };

                let mut pm = fresh();
                pm.add_ledger_peer(addr);
                let known = pm.inner.get_peer(&known_as);
                assert_eq!(
                    known.is_some(),
                    want,
                    "add_ledger_peer, {class} {addr}, allow={allow}"
                );
                if let Some(p) = known {
                    assert_eq!(p.source, PeerSource::Ledger, "{class} {addr}");
                }
                assert!(pm.big_ledger_peers().is_empty(), "{class} {addr}");

                let mut pm = fresh();
                let added =
                    pm.complete_big_ledger_peer_request(std::time::Instant::now(), answer(&[addr]));
                assert_eq!(
                    added == vec![known_as],
                    want,
                    "big ledger peer answer, {class} {addr}, allow={allow}: {added:?}"
                );
                assert_eq!(
                    pm.big_ledger_peers().contains(&known_as),
                    want,
                    "big ledger peer set, {class} {addr}, allow={allow}"
                );
                assert_eq!(
                    pm.inner.get_peer(&known_as).is_some(),
                    want,
                    "known peers after the answer, {class} {addr}, allow={allow}"
                );
                assert!(added.is_empty() || added == vec![known_as], "{added:?}");
            }
        }
    }

    /// The own-address check compares canonical addresses: a v4-mapped
    /// spelling of the node's own address, of loopback under a wildcard
    /// bind, or a v4-mapped bind itself, is still the node. It stays on with
    /// `AllowNonPublicLedgerPeers`. A different port is another peer.
    #[test]
    fn the_self_check_sees_ipv4_mapped_forms_in_both_modes() {
        // (bind, candidate, accepted when off, accepted when on)
        let table: &[(&str, &str, bool, bool)] = &[
            ("1.0.0.9:3001", "[::ffff:1.0.0.9]:3001", false, false),
            (
                "203.0.113.5:3001",
                "[::ffff:203.0.113.5]:3001",
                false,
                false,
            ),
            ("0.0.0.0:3001", "[::ffff:127.0.0.1]:3001", false, false),
            ("0.0.0.0:3001", "[::ffff:0.0.0.0]:3001", false, false),
            ("[::ffff:1.0.0.9]:3001", "1.0.0.9:3001", false, false),
            ("[::ffff:0.0.0.0]:3001", "127.0.0.1:3001", false, false),
            ("1.0.0.9:3001", "[::ffff:1.0.0.9]:3002", true, true),
            ("0.0.0.0:3001", "[::ffff:127.0.0.1]:3002", false, true),
            ("[::ffff:1.0.0.9]:3001", "1.0.0.9:3002", true, true),
        ];
        for allow in [false, true] {
            for &(bind, addr, off, on) in table {
                let bind: SocketAddr = bind.parse().unwrap();
                let addr: SocketAddr = addr.parse().unwrap();
                let want = if allow { on } else { off };
                // An IPv4-mapped address is kept as the IPv4 one.
                let known_as = canonical(addr);
                let fresh = || {
                    let mut pm = NodePeerManager::new(PeerManagerConfig::default());
                    pm.set_local_addr(bind);
                    pm.set_allow_non_public_ledger_peers(allow);
                    pm
                };
                let mut pm = fresh();
                pm.add_ledger_peer(addr);
                assert_eq!(
                    pm.inner.get_peer(&known_as).is_some(),
                    want,
                    "add_ledger_peer, bind {bind}, {addr}, allow={allow}"
                );
                let mut pm = fresh();
                let added =
                    pm.complete_big_ledger_peer_request(std::time::Instant::now(), answer(&[addr]));
                assert_eq!(
                    pm.big_ledger_peers().contains(&known_as),
                    want,
                    "big ledger peer, bind {bind}, {addr}, allow={allow}: {added:?}"
                );
                assert_eq!(
                    pm.inner.get_peer(&known_as).is_some(),
                    want,
                    "bind {bind}, {addr}"
                );
            }
        }
    }

    /// The disjointness check sees every kind of root: a big ledger peer
    /// forced in (the test-only `add_big_ledger_peer` bypasses the insertion
    /// rules) beside a local root, a configured peer and a bootstrap peer is
    /// reported for each, and an ordinary big ledger peer is not.
    #[test]
    fn the_disjointness_check_sees_every_root() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        pm.add_local_root_group(local_root_group(&[blp(1)]));
        pm.add_config_peer(blp(2));
        pm.add_bootstrap_peer(blp(3));
        let t0 = std::time::Instant::now();
        pm.complete_big_ledger_peer_request(t0, answer(&[blp(4)]));
        assert!(pm.big_ledger_root_overlap().is_empty());
        for a in [blp(1), blp(2), blp(3)] {
            pm.add_big_ledger_peer(a);
        }
        assert_eq!(pm.big_ledger_root_overlap(), vec![blp(1), blp(2), blp(3)]);
    }

    /// In a debug build a mutation that breaks the invariant panics at once:
    /// a big ledger peer that a later root insertion does not take out.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "big ledger peers that are also roots")]
    fn a_broken_invariant_panics_in_debug_builds() {
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        pm.add_big_ledger_peer(blp(1));
        pm.add_local_root_group(local_root_group(&[blp(9)]));
        // A local root group naming a big ledger peer, recorded without
        // going through `add_config_peer`.
        pm.local_root_groups.push(local_root_group(&[blp(1)]));
        pm.add_bootstrap_peer(blp(8));
    }
}
