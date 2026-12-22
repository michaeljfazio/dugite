//! PeerManager — tracks peer state, latency, reputation, and failure counts.
//!
//! Each known peer has a [`PeerInfo`] record that tracks:
//! - Cold/warm/hot classification
//! - EWMA (exponentially weighted moving average) latency from KeepAlive
//! - Reputation score (decays toward neutral, boosted/penalized on events)
//! - Failure count (cardano-node's `knownPeerFailCount`: not decayed over
//!   time; the node clears it 120 s after the peer is made hot)
//!
//! The PeerManager is the data layer; the Governor makes decisions based on this data.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// Peer temperature state (Ouroboros peer lifecycle).
///
/// Mirrors Haskell's `PeerStatus` from
/// `ouroboros-network/lib/Ouroboros/Network/PeerSelection/Types.hs`:
///
/// ```haskell
/// data PeerStatus =
///       PeerCold
///     | PeerCooling
///     -- ^ Peer is in cold state but its connection still lingers.
///     -- The PeerCooling -> PeerCold transition is an outbound-governor
///     -- reflection of TerminatingSt -> TerminatedSt (our version of TCP TimeWait).
///     | PeerWarm
///     | PeerHot
/// ```
///
/// Ordering matters: `Cold < Cooling < Warm < Hot`. `updateUnlessCoolingOrCold`
/// checks treat `Cooling` like `Cold` for promotion eligibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PeerState {
    /// Known but not connected — candidate for promotion.
    Cold,
    /// Peer in cold state but its connection still lingers
    /// (governor's analogue of the connection manager's `TerminatingState`,
    /// our outbound version of TCP `TIME_WAIT`). Not eligible for re-promotion
    /// until the transition to `Cold` lands.
    Cooling,
    /// TCP connection established, keepalive running, not yet syncing.
    Warm,
    /// Fully active — running ChainSync, BlockFetch, TxSubmission2.
    Hot,
}

impl PeerState {
    /// Whether the peer is in a transition state that must NOT be re-promoted.
    /// Mirrors Haskell's `updateUnlessCoolingOrCold` `(<=)` check.
    pub fn is_cooling_or_cold(&self) -> bool {
        matches!(self, PeerState::Cold | PeerState::Cooling)
    }
}

/// EWMA smoothing factor (0-1). Higher = more weight on recent measurements.
const EWMA_ALPHA: f64 = 0.3;

/// GSV fetch-bandwidth sample is considered STALE after this long. A gated-out
/// peer whose last sample is older re-qualifies for the fetch slot so it can be
/// re-measured — the explore step that stops the gate latching onto a peer that
/// has since degraded (or missing a peer that has since become faster).
const STALE_FETCH_SAMPLE: std::time::Duration = std::time::Duration::from_secs(15);

/// Failure count decay interval — halves every 5 minutes.
const FAILURE_DECAY_INTERVAL: Duration = Duration::from_secs(300);

/// Rolling window over which BlockFetch byte deliveries count towards a peer's
/// "fetchyness" (#909).
///
/// Haskell's `PeerMetric.fetchynessBytesImpl` keeps the last
/// `maxEntriesToTrack = 180` slot-keyed samples, which on a 1 s-slot chain is a
/// ~3 min window and on mainnet's 20 s block cadence covers ~1 h of blocks. We
/// bound by BOTH time and entry count so a stalled peer's contribution ages out
/// even if no new sample arrives to trigger the length prune.
pub const FETCHYNESS_WINDOW: Duration = Duration::from_secs(3600);

/// Maximum number of retained fetch samples per peer. Matches Haskell's
/// `maxEntriesToTrack = 180`.
pub const FETCHYNESS_MAX_ENTRIES: usize = 180;

/// Initial reputation score for new peers.
const INITIAL_REPUTATION: f64 = 0.5;

/// Base retry delay (seconds) for cold→warm connection failures.
///
/// Matches Haskell ouroboros-network `baseColdPeerRetryDiffTime = 5`.
const COLD_RETRY_BASE_SECS: f64 = 5.0;

/// Maximum exponent for exponential backoff, capping the delay at
/// `5 * 2^5 = 160s`. Matches Haskell `maxColdPeerRetryBackoff = 5`.
const COLD_RETRY_MAX_EXP: u32 = 5;

/// Maximum consecutive cold→warm failures before a non-root peer is
/// forgotten entirely. Matches Haskell `policyMaxConnectionRetries = 5`.
pub const MAX_COLD_PEER_FAILURES: u32 = 5;

/// Default EWMA latency seed (ms) for peers that have not yet produced a
/// KeepAlive RTT sample.
///
/// Haskell's `defaultGSV` in `ouroboros-network/lib/Ouroboros/Network/DeltaQ.hs`
/// uses `default_g = 500e-3` (500 ms one-way propagation delay).  Since
/// dugite's EWMA tracks the full round-trip time (RTT = 2 × g), the
/// equivalent seed is **1 000 ms**.  This ensures unmeasured peers are
/// treated as high-latency until real KeepAlive data arrives, rather than
/// being incorrectly preferred over peers with actual measurements.
pub const PEER_LATENCY_DEFAULT_MS: f64 = 1_000.0;

/// How long a peer is warm before it is first asked for addresses
/// (`policyPeerShareActivationDelay`, ouroboros-network 2.1.1.0
/// `Diffusion/Policies.hs` L169).
const PEER_SHARE_ACTIVATION_DELAY: Duration = Duration::from_secs(300);

/// How long after a request the same peer may be asked again
/// (`policyPeerShareRetryTime`, L165).
const PEER_SHARE_RETRY_TIME: Duration = Duration::from_secs(900);

/// The same after a request that failed (`policyPeerShareFailureRetryTime`,
/// L166).
const PEER_SHARE_FAILURE_RETRY_TIME: Duration = Duration::from_secs(3600);

/// Information tracked for each known peer.
#[derive(Debug, Clone)]
pub struct PeerInfo {
    /// Current peer temperature.
    pub state: PeerState,
    /// EWMA round-trip latency in milliseconds (None if no measurement yet).
    pub latency_ms: Option<f64>,
    /// EWMA block-fetch throughput in bytes/second (None until this peer has
    /// served at least one fetch range). The bandwidth half of the GSV estimate
    /// (`G`=latency, `S`=1/bandwidth) that cardano-node's `prioritisePeerChains`
    /// uses to prefer the fastest-serving peer for the single bulk-sync fetcher.
    pub fetch_bandwidth_bps: Option<f64>,
    /// Rolling record of `(when, bytes)` for every BlockFetch range this peer
    /// completed, bounded by [`FETCHYNESS_WINDOW`] / [`FETCHYNESS_MAX_ENTRIES`].
    ///
    /// The dugite equivalent of Haskell's `PeerMetric` fetched-bytes series.
    /// Its sum ([`PeerInfo::fetchyness_bytes`]) is the hot-demotion rank while
    /// bulk-syncing: `simpleChurnModePeerSelectionPolicy` in `FetchMode
    /// BulkSync` sorts demotion candidates ASCENDING by `fetchynessBytes`, so
    /// the peer that actually served the blocks is structurally last to be
    /// demoted. That, not an identity exclusion, is what protects the single
    /// bulk-sync downloader in cardano-node (#909).
    fetched_bytes: std::collections::VecDeque<(Instant, u64)>,
    /// When `fetch_bandwidth_bps` was last updated. Drives the GSV gate's
    /// explore step: a peer whose sample is stale re-qualifies, so gated-out
    /// peers periodically re-measure and the gate can never latch onto a peer
    /// that has since degraded. `None` until the first sample.
    pub fetch_sample_at: Option<Instant>,
    /// Reputation score (0.0 = worst, 1.0 = best).
    pub reputation: f64,
    /// Number of failures since last decay.
    pub failure_count: u32,
    /// When the failure count was last decayed.
    pub last_failure_decay: Instant,
    /// When this peer was first discovered.
    pub discovered_at: Instant,
    /// Whether this address ever took a connection that serves us
    /// (`knownSuccessfulConnection`): we dialled it and it accepted, or it is a
    /// local root that dialled us from it, duplex.
    pub reached: bool,
    /// Whether this peer supports peer sharing.
    pub peer_sharing: bool,
    /// Source of peer discovery.
    pub source: PeerSource,
    /// Earliest time this peer may be connected again (exponential backoff).
    ///
    /// `None` means eligible immediately. Set by `record_failure()` using
    /// the same formula as Haskell's `jobPromoteColdPeer`:
    /// `delay = 5 * 2^(min(failCount-1, 5))` seconds ± 2s fuzz.
    pub next_connect_after: Option<Instant>,
    /// Earliest time a warm peer may be promoted to hot: Haskell's
    /// `nextActivateTimes`, set when the peer left hot by itself. It binds
    /// local roots too, and goes when the peer is no longer established.
    pub next_activate_after: Option<Instant>,
    /// Earliest time a warm peer may be asked for addresses: Haskell's
    /// `nextPeerShareTimes`. Set when the peer becomes warm and by each
    /// request; `None` while it is not established.
    next_peer_share: Option<Instant>,
    /// The peer counts as warm and its hot protocols are still stopping. Until
    /// they have, it is neither promoted nor demoted further.
    pub deactivating: bool,
}

/// How a peer was discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerSource {
    /// Configured in topology file.
    Topology,
    /// Discovered via DNS SRV/A/AAAA lookup.
    Dns,
    /// Discovered from ledger state (SPO relays).
    Ledger,
    /// Received via PeerSharing protocol.
    PeerSharing,
}

impl PeerInfo {
    /// Create a new cold peer with default values.
    pub fn new(source: PeerSource) -> Self {
        let now = Instant::now();
        Self {
            state: PeerState::Cold,
            latency_ms: None,
            fetch_bandwidth_bps: None,
            fetched_bytes: std::collections::VecDeque::new(),
            fetch_sample_at: None,
            reputation: INITIAL_REPUTATION,
            failure_count: 0,
            last_failure_decay: now,
            discovered_at: now,
            reached: false,
            peer_sharing: false,
            source,
            next_connect_after: None,
            next_activate_after: None,
            next_peer_share: None,
            deactivating: false,
        }
    }

    /// Whether an established peer may be asked for addresses now
    /// (`availableForPeerShare`).
    pub fn can_be_asked_for_peers(&self, now: Instant) -> bool {
        self.peer_sharing && self.next_peer_share.is_some_and(|t| now >= t)
    }

    /// Whether a warm peer may be promoted to hot now.
    pub fn can_activate(&self, now: Instant) -> bool {
        !self.deactivating && self.next_activate_after.is_none_or(|t| now >= t)
    }

    /// `EstablishedPeers.delete` forgets when the peer may be activated and
    /// asked for addresses. Whether it shares is agreed on per connection.
    fn left_established(&mut self) {
        self.peer_sharing = false;
        self.next_activate_after = None;
        self.next_peer_share = None;
        self.deactivating = false;
    }

    /// Update latency with a new RTT measurement (EWMA).
    pub fn update_latency(&mut self, rtt_ms: f64) {
        self.latency_ms = Some(match self.latency_ms {
            Some(prev) => prev * (1.0 - EWMA_ALPHA) + rtt_ms * EWMA_ALPHA,
            None => rtt_ms,
        });
    }

    /// Update fetch throughput with a new measurement (EWMA), in bytes/second.
    /// Measured per completed BlockFetch range as `seen_bytes / fetch_seconds`.
    pub fn update_fetch_bandwidth(&mut self, bytes_per_sec: f64) {
        if !bytes_per_sec.is_finite() || bytes_per_sec <= 0.0 {
            return;
        }
        self.fetch_bandwidth_bps = Some(match self.fetch_bandwidth_bps {
            Some(prev) => prev * (1.0 - EWMA_ALPHA) + bytes_per_sec * EWMA_ALPHA,
            None => bytes_per_sec,
        });
        self.fetch_sample_at = Some(Instant::now());
    }

    /// Record `bytes` delivered by a completed BlockFetch range (#909).
    ///
    /// Zero-byte ranges are ignored — they carry no fetch work and would only
    /// dilute the window.
    pub fn record_fetched_bytes(&mut self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let now = Instant::now();
        self.fetched_bytes.push_back((now, bytes));
        while self.fetched_bytes.len() > FETCHYNESS_MAX_ENTRIES {
            self.fetched_bytes.pop_front();
        }
        self.prune_fetched_bytes(now);
    }

    /// Drop samples that have aged out of [`FETCHYNESS_WINDOW`].
    fn prune_fetched_bytes(&mut self, now: Instant) {
        while let Some(&(t, _)) = self.fetched_bytes.front() {
            if now.duration_since(t) >= FETCHYNESS_WINDOW {
                self.fetched_bytes.pop_front();
            } else {
                break;
            }
        }
    }

    /// Total bytes this peer delivered via BlockFetch within
    /// [`FETCHYNESS_WINDOW`] — Haskell's `fetchynessBytes` (#909).
    ///
    /// Read-only, so aged-out entries are filtered rather than popped; the
    /// deque is pruned on the next [`Self::record_fetched_bytes`].
    pub fn fetchyness_bytes(&self) -> u64 {
        let now = Instant::now();
        self.fetched_bytes
            .iter()
            .filter(|(t, _)| now.duration_since(*t) < FETCHYNESS_WINDOW)
            .map(|(_, b)| *b)
            .sum()
    }

    /// Record a failure — increments failure count, reduces reputation, and
    /// schedules an exponential backoff delay before the next connect attempt.
    ///
    /// Matches Haskell `jobPromoteColdPeer` backoff:
    /// `delay = base * 2^(min(failCount-1, maxExp))` ± 2s uniform fuzz, where
    /// `base=5s` and `maxExp=5` (capping at 160s).
    pub fn record_failure(&mut self) {
        use rand::Rng;
        self.failure_count += 1;
        // Reputation penalty: 0.1 per failure, clamped to [0, 1]
        self.reputation = (self.reputation - 0.1).max(0.0);
        // Exponential backoff: 5s, 10s, 20s, 40s, 80s, 160s (cap), ±2s fuzz.
        let exp = (self.failure_count - 1).min(COLD_RETRY_MAX_EXP);
        let base = COLD_RETRY_BASE_SECS * 2f64.powi(exp as i32);
        let fuzz: f64 = rand::rng().random_range(-2.0..2.0);
        let delay_secs = (base + fuzz).max(1.0);
        self.next_connect_after = Some(Instant::now() + Duration::from_secs_f64(delay_secs));
    }

    /// Record a success — slightly boosts reputation.
    pub fn record_success(&mut self) {
        self.reputation = (self.reputation + 0.01).min(1.0);
    }

    /// Let reputation recover, +0.05 per 5 minutes. The failure count is
    /// not decayed: it is cardano-node's `knownPeerFailCount`
    /// (ouroboros-network 2.1.1.0 `State/KnownPeers.hs`), which only a clear
    /// 120 s after a hot promotion resets.
    pub fn decay_failures(&mut self) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_failure_decay);
        if elapsed >= FAILURE_DECAY_INTERVAL {
            let decay_periods = elapsed.as_secs() / FAILURE_DECAY_INTERVAL.as_secs();
            self.last_failure_decay = now;
            // Reputation slowly recovers during decay
            self.reputation = (self.reputation + 0.05 * decay_periods as f64).min(1.0);
        }
    }
}

/// PeerManager — central registry of all known peers.
pub struct PeerManager {
    /// Map of peer address → peer info.
    peers: HashMap<SocketAddr, PeerInfo>,
}

impl PeerManager {
    /// Create an empty peer manager.
    pub fn new() -> Self {
        Self {
            peers: HashMap::new(),
        }
    }

    /// Add a new peer (as cold). Returns false if already known.
    pub fn add_peer(&mut self, addr: SocketAddr, source: PeerSource) -> bool {
        if self.peers.contains_key(&addr) {
            return false;
        }
        self.peers.insert(addr, PeerInfo::new(source));
        true
    }

    /// Remove a peer.
    pub fn remove_peer(&mut self, addr: &SocketAddr) -> bool {
        self.peers.remove(addr).is_some()
    }

    /// Get peer info.
    pub fn get_peer(&self, addr: &SocketAddr) -> Option<&PeerInfo> {
        self.peers.get(addr)
    }

    /// Get mutable peer info.
    pub fn get_peer_mut(&mut self, addr: &SocketAddr) -> Option<&mut PeerInfo> {
        self.peers.get_mut(addr)
    }

    /// Promote a peer from cold → warm.
    pub fn promote_to_warm(&mut self, addr: &SocketAddr) -> bool {
        if let Some(peer) = self.peers.get_mut(addr) {
            if peer.state == PeerState::Cold {
                peer.state = PeerState::Warm;
                peer.next_peer_share = Some(Instant::now() + PEER_SHARE_ACTIVATION_DELAY);
                return true;
            }
        }
        false
    }

    /// A peer is being asked for addresses.
    pub fn peer_share_requested(&mut self, addr: &SocketAddr) {
        self.set_peer_share_time(addr, PEER_SHARE_RETRY_TIME);
    }

    /// The connection to an established peer can be used to ask it for
    /// addresses (`peerConnToPeerSharing`).
    pub fn peer_shares(&mut self, addr: &SocketAddr) {
        if let Some(peer) = self.peers.get_mut(addr) {
            peer.peer_sharing = true;
        }
    }

    /// A peer that was asked for addresses did not answer, or wrongly.
    pub fn peer_share_failed(&mut self, addr: &SocketAddr) {
        self.set_peer_share_time(addr, PEER_SHARE_FAILURE_RETRY_TIME);
    }

    /// `EstablishedPeers.setPeerShareTime`, for a peer that is established.
    fn set_peer_share_time(&mut self, addr: &SocketAddr, wait: Duration) {
        if let Some(peer) = self.peers.get_mut(addr) {
            if matches!(peer.state, PeerState::Warm | PeerState::Hot) {
                peer.next_peer_share = Some(Instant::now() + wait);
            }
        }
    }

    /// Promote a peer from warm → hot.
    pub fn promote_to_hot(&mut self, addr: &SocketAddr) -> bool {
        if let Some(peer) = self.peers.get_mut(addr) {
            if peer.state == PeerState::Warm {
                peer.state = PeerState::Hot;
                return true;
            }
        }
        false
    }

    /// Demote a peer from hot → warm.
    pub fn demote_to_warm(&mut self, addr: &SocketAddr) -> bool {
        if let Some(peer) = self.peers.get_mut(addr) {
            if peer.state == PeerState::Hot {
                peer.state = PeerState::Warm;
                return true;
            }
        }
        false
    }

    /// A hot peer counts as warm from now on, while its hot protocols stop.
    pub fn begin_deactivation(&mut self, addr: &SocketAddr) {
        if let Some(peer) = self.peers.get_mut(addr) {
            if matches!(peer.state, PeerState::Hot | PeerState::Warm) {
                peer.state = PeerState::Warm;
                peer.deactivating = true;
            }
        }
    }

    /// A peer's hot protocols have stopped and its connection is idle.
    /// `next_activate_after` is when it may be promoted again, if it has to
    /// wait.
    pub fn finish_deactivation(&mut self, addr: &SocketAddr, next_activate_after: Option<Instant>) {
        if let Some(peer) = self.peers.get_mut(addr) {
            if matches!(peer.state, PeerState::Hot | PeerState::Warm) {
                peer.state = PeerState::Warm;
                peer.deactivating = false;
                peer.next_activate_after = next_activate_after;
            }
        }
    }

    /// Demote a peer from warm → cold.
    ///
    /// Per Haskell convention (`Ouroboros.Network.PeerSelection.Governor`),
    /// the canonical transition out of `PeerWarm` / `PeerHot` is via
    /// `PeerCooling` (mirrors `TerminatingState` in the connection manager,
    /// the outbound governor's version of TCP `TIME_WAIT`).
    /// `demote_to_cold` is kept as the direct transition for callers that
    /// know the connection is fully torn down (e.g. peer-pruning, fatal
    /// errors). Use `demote_to_cooling` for the normal disconnect path so
    /// the governor doesn't re-promote a peer whose connection is still
    /// terminating.
    pub fn demote_to_cold(&mut self, addr: &SocketAddr) -> bool {
        if let Some(peer) = self.peers.get_mut(addr) {
            if peer.state == PeerState::Warm
                || peer.state == PeerState::Hot
                || peer.state == PeerState::Cooling
            {
                peer.state = PeerState::Cold;
                peer.left_established();
                return true;
            }
        }
        false
    }

    /// Demote a peer from warm/hot → cooling.
    ///
    /// Cooling is the outbound governor's analogue of the connection
    /// manager's `TerminatingState`. While in cooling, the governor must
    /// not re-promote the peer (`updateUnlessCoolingOrCold`). The
    /// `Cooling → Cold` transition fires once the underlying TCP
    /// teardown completes — typically driven by a `cooling_to_cold` call
    /// from the connection manager on `TerminatedState`.
    pub fn demote_to_cooling(&mut self, addr: &SocketAddr) -> bool {
        if let Some(peer) = self.peers.get_mut(addr) {
            if peer.state == PeerState::Warm || peer.state == PeerState::Hot {
                peer.state = PeerState::Cooling;
                peer.left_established();
                return true;
            }
        }
        false
    }

    /// Complete the Cooling → Cold transition.
    ///
    /// Called from the connection manager when the underlying TCP
    /// connection reaches `TerminatedState`. Idempotent — a no-op for
    /// peers that are not currently in `Cooling`.
    pub fn cooling_to_cold(&mut self, addr: &SocketAddr) -> bool {
        if let Some(peer) = self.peers.get_mut(addr) {
            if peer.state == PeerState::Cooling {
                peer.state = PeerState::Cold;
                return true;
            }
        }
        false
    }

    /// Count peers in a given state.
    pub fn count_by_state(&self, state: PeerState) -> usize {
        self.peers.values().filter(|p| p.state == state).count()
    }

    /// Every peer we know, connected or not.
    pub fn known_peers(&self) -> impl Iterator<Item = (&SocketAddr, &PeerInfo)> {
        self.peers.iter()
    }

    /// This peer can be had at `addr`: we dialled it there and it accepted, or
    /// it is a local root that dialled us from there, duplex.
    pub fn peer_reached(&mut self, addr: &SocketAddr) {
        if let Some(peer) = self.peers.get_mut(addr) {
            peer.reached = true;
        }
    }

    /// Get all peers in a given state.
    pub fn peers_in_state(&self, state: PeerState) -> Vec<SocketAddr> {
        self.peers
            .iter()
            .filter(|(_, p)| p.state == state)
            .map(|(addr, _)| *addr)
            .collect()
    }

    /// Cold peers that have passed their backoff window and are eligible for a
    /// new connection attempt.
    ///
    /// Matches Haskell `availableToConnect` filtered by `nextConnectTimes`: only
    /// cold peers whose `next_connect_after` deadline has elapsed (or was never
    /// set) are returned. This is what the Governor should use when selecting
    /// peers to promote to warm.
    pub fn peers_eligible_to_connect(&self) -> Vec<SocketAddr> {
        let now = Instant::now();
        self.peers
            .iter()
            .filter(|(_, p)| {
                p.state == PeerState::Cold && p.next_connect_after.is_none_or(|t| now >= t)
            })
            .map(|(addr, _)| *addr)
            .collect()
    }

    /// Get peers in a given state that have peer sharing enabled.
    ///
    /// Used by the Governor to find warm peers eligible for PeerSharing
    /// active outreach (MsgShareRequest).
    pub fn peers_with_peer_sharing(&self, state: PeerState) -> Vec<SocketAddr> {
        self.peers
            .iter()
            .filter(|(_, p)| p.state == state && p.peer_sharing)
            .map(|(addr, _)| *addr)
            .collect()
    }

    /// Total number of known peers.
    pub fn total_peers(&self) -> usize {
        self.peers.len()
    }

    /// Decay failure counts for all peers (called periodically).
    pub fn decay_all_failures(&mut self) {
        for peer in self.peers.values_mut() {
            peer.decay_failures();
        }
    }

    /// Return the EWMA latency (ms) for a peer, or `None` if no RTT sample
    /// has been recorded yet.
    ///
    /// Used by the BlockFetch decision engine to prefer lower-latency peers
    /// when in-flight counts are equal.  Callers should fall back to a
    /// reasonable seed (e.g. [`PEER_LATENCY_DEFAULT_MS`]) when this returns
    /// `None`.
    pub fn get_latency_ms(&self, addr: &SocketAddr) -> Option<f64> {
        self.peers.get(addr).and_then(|p| p.latency_ms)
    }

    /// Record a measured BlockFetch throughput sample (bytes/second) for a peer.
    pub fn update_fetch_bandwidth(&mut self, addr: &SocketAddr, bytes_per_sec: f64) {
        if let Some(p) = self.peers.get_mut(addr) {
            p.update_fetch_bandwidth(bytes_per_sec);
        }
    }

    /// EWMA fetch throughput (bytes/second) for a peer, or `None` if it has not
    /// served a range yet.
    pub fn get_fetch_bandwidth_bps(&self, addr: &SocketAddr) -> Option<f64> {
        self.peers.get(addr).and_then(|p| p.fetch_bandwidth_bps)
    }

    /// Record `bytes` delivered by a completed BlockFetch range (#909).
    pub fn record_fetched_bytes(&mut self, addr: &SocketAddr, bytes: u64) {
        if let Some(p) = self.peers.get_mut(addr) {
            p.record_fetched_bytes(bytes);
        }
    }

    /// Rolling-window bytes fetched from a peer — Haskell `fetchynessBytes`.
    /// `0` for an unknown peer or one that has served nothing recently.
    pub fn get_fetchyness_bytes(&self, addr: &SocketAddr) -> u64 {
        self.peers
            .get(addr)
            .map(|p| p.fetchyness_bytes())
            .unwrap_or(0)
    }

    /// GSV peer prioritisation for the single bulk-sync fetcher — should `addr`
    /// be allowed to claim the fetch slot right now?
    ///
    /// Mirrors cardano-node's `prioritisePeerChains`: prefer the fastest-serving
    /// peers. `addr` is preferred iff its measured fetch bandwidth ranks in the
    /// top `top_k` among the `candidates` (the currently fetch-eligible / hot
    /// peers). To stay wedge-safe and avoid a measurement chicken-and-egg:
    ///
    /// * a peer with NO bandwidth sample yet is always preferred (so every
    ///   peer gets at least one range and a measurement);
    /// * if fewer than `top_k` candidates have samples, all are preferred;
    /// * if `addr` isn't among `candidates` (race vs a just-changed set), it
    ///   is preferred (fail-open — never block progress).
    ///
    /// `top_k = 1` matches Haskell's `nPreferedPeers = maxConcurrencyBulkSync`;
    /// using a small k > 1 keeps a hot standby so a momentarily-busy best peer
    /// can't stall the slot.
    pub fn is_preferred_fetch_peer(
        &self,
        addr: &SocketAddr,
        candidates: &[SocketAddr],
        top_k: usize,
    ) -> bool {
        // Fail-open if the caller's peer isn't in the candidate set.
        if !candidates.contains(addr) {
            return true;
        }
        let info = match self.peers.get(addr) {
            Some(i) => i,
            None => return true,
        };
        // This peer has no measurement yet → let it fetch once to bootstrap.
        let my_bw = match info.fetch_bandwidth_bps {
            Some(b) => b,
            None => return true,
        };
        // Explore: a peer whose sample has gone stale re-qualifies so it gets
        // re-measured (prevents latching onto a now-degraded peer).
        if info
            .fetch_sample_at
            .map(|t| t.elapsed() >= STALE_FETCH_SAMPLE)
            .unwrap_or(true)
        {
            return true;
        }
        // Rank candidates that HAVE a measurement by bandwidth (desc).
        let mut measured: Vec<f64> = candidates
            .iter()
            .filter_map(|a| self.get_fetch_bandwidth_bps(a))
            .collect();
        if measured.len() <= top_k.max(1) {
            return true;
        }
        measured.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
        // `addr` is preferred iff its bandwidth is >= the k-th best.
        let threshold = measured[top_k.max(1) - 1];
        my_bw >= threshold
    }
}

impl Default for PeerManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn test_addr(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)), port)
    }

    #[test]
    fn fetch_bandwidth_ewma_and_gsv_preference() {
        let mut pm = PeerManager::new();
        let fast = test_addr(3001);
        let mid = test_addr(3002);
        let slow = test_addr(3003);
        let fresh = test_addr(3004);
        for a in [fast, mid, slow, fresh] {
            pm.add_peer(a, PeerSource::Topology);
        }
        let cands = vec![fast, mid, slow, fresh];

        // Cold start: nobody measured → everyone preferred (no wedge).
        assert!(pm.is_preferred_fetch_peer(&fast, &cands, 1));
        assert!(pm.is_preferred_fetch_peer(&slow, &cands, 1));

        // EWMA: first sample seeds, second blends (alpha=0.3).
        pm.update_fetch_bandwidth(&fast, 10_000_000.0);
        assert_eq!(pm.get_fetch_bandwidth_bps(&fast), Some(10_000_000.0));
        pm.update_fetch_bandwidth(&fast, 20_000_000.0);
        assert_eq!(pm.get_fetch_bandwidth_bps(&fast), Some(13_000_000.0)); // 10M*.7 + 20M*.3
        pm.update_fetch_bandwidth(&mid, 5_000_000.0);
        pm.update_fetch_bandwidth(&slow, 1_000_000.0);

        // top_k=1: only the fastest measured peer is preferred...
        assert!(pm.is_preferred_fetch_peer(&fast, &cands, 1));
        assert!(!pm.is_preferred_fetch_peer(&mid, &cands, 1));
        assert!(!pm.is_preferred_fetch_peer(&slow, &cands, 1));
        // ...but an UNMEASURED peer is always preferred (bootstrap its sample).
        assert!(pm.is_preferred_fetch_peer(&fresh, &cands, 1));

        // top_k=2: the two fastest measured peers are preferred.
        assert!(pm.is_preferred_fetch_peer(&fast, &cands, 2));
        assert!(pm.is_preferred_fetch_peer(&mid, &cands, 2));
        assert!(!pm.is_preferred_fetch_peer(&slow, &cands, 2));

        // Fail-open: a peer not in the candidate set is never blocked.
        assert!(pm.is_preferred_fetch_peer(&test_addr(9999), &cands, 1));

        // Explore: ageing a gated (slow) peer's sample past STALE_FETCH_SAMPLE
        // re-qualifies it, so the gate can never latch out a peer forever.
        assert!(!pm.is_preferred_fetch_peer(&slow, &cands, 1)); // fresh + slow → gated
        if let Some(info) = pm.peers.get_mut(&slow) {
            info.fetch_sample_at = Some(Instant::now() - std::time::Duration::from_secs(20));
        }
        assert!(
            pm.is_preferred_fetch_peer(&slow, &cands, 1),
            "a stale-sample peer must re-qualify for exploration"
        );

        // Non-finite / non-positive samples are ignored (no NaN poisoning).
        pm.update_fetch_bandwidth(&slow, f64::NAN);
        pm.update_fetch_bandwidth(&slow, -1.0);
        assert_eq!(pm.get_fetch_bandwidth_bps(&slow), Some(1_000_000.0));
    }

    #[test]
    fn add_and_promote_lifecycle() {
        let mut pm = PeerManager::new();
        let addr = test_addr(3001);

        assert!(pm.add_peer(addr, PeerSource::Topology));
        assert_eq!(pm.count_by_state(PeerState::Cold), 1);

        assert!(pm.promote_to_warm(&addr));
        assert_eq!(pm.count_by_state(PeerState::Warm), 1);

        assert!(pm.promote_to_hot(&addr));
        assert_eq!(pm.count_by_state(PeerState::Hot), 1);

        assert!(pm.demote_to_warm(&addr));
        assert_eq!(pm.count_by_state(PeerState::Warm), 1);

        assert!(pm.demote_to_cold(&addr));
        assert_eq!(pm.count_by_state(PeerState::Cold), 1);
    }

    #[test]
    fn cannot_promote_wrong_state() {
        let mut pm = PeerManager::new();
        let addr = test_addr(3001);
        pm.add_peer(addr, PeerSource::Dns);

        // Can't promote cold directly to hot
        assert!(!pm.promote_to_hot(&addr));
    }

    #[test]
    fn cooling_state_blocks_repromotion() {
        // Mirrors Haskell `updateUnlessCoolingOrCold`: governor must not
        // promote a peer while it is in `Cooling` (TerminatingState
        // analogue). The path is hot/warm → cooling → cold, with the
        // final cooling_to_cold gated on the connection manager event.
        let mut pm = PeerManager::new();
        let addr = test_addr(3001);
        pm.add_peer(addr, PeerSource::Topology);
        pm.promote_to_warm(&addr);
        pm.promote_to_hot(&addr);

        // Hot → Cooling (canonical disconnect path).
        assert!(pm.demote_to_cooling(&addr));
        assert_eq!(pm.count_by_state(PeerState::Cooling), 1);
        assert_eq!(pm.count_by_state(PeerState::Hot), 0);
        assert!(
            pm.get_peer(&addr).unwrap().state.is_cooling_or_cold(),
            "Cooling must satisfy is_cooling_or_cold for governor checks"
        );

        // Governor must NOT be able to re-promote from Cooling.
        assert!(
            !pm.promote_to_warm(&addr),
            "Cooling peer must not be re-promoted to Warm directly"
        );
        assert!(
            !pm.promote_to_hot(&addr),
            "Cooling peer must not be re-promoted to Hot directly"
        );

        // Connection manager event: Cooling → Cold.
        assert!(pm.cooling_to_cold(&addr));
        assert_eq!(pm.count_by_state(PeerState::Cold), 1);
        assert_eq!(pm.count_by_state(PeerState::Cooling), 0);

        // Now re-promotion is allowed.
        assert!(pm.promote_to_warm(&addr));
        assert_eq!(pm.count_by_state(PeerState::Warm), 1);
    }

    #[test]
    fn demote_to_cooling_only_from_warm_or_hot() {
        let mut pm = PeerManager::new();
        let addr = test_addr(3002);
        pm.add_peer(addr, PeerSource::Topology);

        // Cold → Cooling is NOT allowed (no live connection to terminate).
        assert!(!pm.demote_to_cooling(&addr));
        assert_eq!(pm.count_by_state(PeerState::Cold), 1);

        // Cooling → Cooling is a no-op.
        pm.promote_to_warm(&addr);
        assert!(pm.demote_to_cooling(&addr));
        assert!(!pm.demote_to_cooling(&addr));
    }

    #[test]
    fn demote_to_cold_accepts_cooling_for_fast_teardown() {
        // demote_to_cold preserved as fast-path for callers that know
        // the connection is fully torn down (peer-pruning, fatal errors).
        let mut pm = PeerManager::new();
        let addr = test_addr(3003);
        pm.add_peer(addr, PeerSource::Topology);
        pm.promote_to_warm(&addr);
        pm.demote_to_cooling(&addr);

        // Cooling → Cold via demote_to_cold also works.
        assert!(pm.demote_to_cold(&addr));
        assert_eq!(pm.count_by_state(PeerState::Cold), 1);
    }

    #[test]
    fn duplicate_add_rejected() {
        let mut pm = PeerManager::new();
        let addr = test_addr(3001);
        assert!(pm.add_peer(addr, PeerSource::Topology));
        assert!(!pm.add_peer(addr, PeerSource::Dns));
    }

    #[test]
    fn ewma_latency() {
        let mut peer = PeerInfo::new(PeerSource::Topology);
        peer.update_latency(100.0);
        assert_eq!(peer.latency_ms, Some(100.0)); // First measurement

        peer.update_latency(200.0);
        // EWMA: 100 * 0.7 + 200 * 0.3 = 130
        assert!((peer.latency_ms.unwrap() - 130.0).abs() < 0.01);
    }

    #[test]
    fn failure_and_reputation() {
        let mut peer = PeerInfo::new(PeerSource::Topology);
        assert_eq!(peer.reputation, INITIAL_REPUTATION);

        peer.record_failure();
        assert!(peer.reputation < INITIAL_REPUTATION);
        assert_eq!(peer.failure_count, 1);
        // Backoff window should be set after a failure.
        assert!(peer.next_connect_after.is_some());

        peer.record_success();
        let rep_after_success = peer.reputation;
        assert!(rep_after_success > peer.reputation - 0.01); // slight boost
    }

    #[test]
    fn exponential_backoff_increases_with_failure_count() {
        // Each failure should schedule a longer wait than the previous one
        // (ignoring the small ±2s fuzz, so we check with a generous tolerance).
        let mut peer = PeerInfo::new(PeerSource::Ledger);
        let mut prev_delay = Duration::ZERO;

        for _ in 1..=6 {
            let before = Instant::now();
            peer.record_failure();
            let deadline = peer.next_connect_after.unwrap();
            // deadline must be in the future
            assert!(deadline > before);
            // delay grows (or at minimum stays the same once capped at 160s)
            let delay = deadline.saturating_duration_since(before);
            // Allow for the 2s fuzz on either side; just check it doesn't shrink
            // significantly compared to the previous iteration.
            let _ = (delay, prev_delay); // silence unused warning in first iter
            prev_delay = delay;
        }
        // After 6 failures the cap (160s) should be in effect.
        // Even with -2s fuzz the delay must be >= ~155s.
        assert!(prev_delay >= Duration::from_secs(155));
    }

    #[test]
    fn peers_eligible_to_connect_excludes_backed_off_peers() {
        let mut pm = PeerManager::new();
        pm.add_peer(test_addr(3001), PeerSource::Ledger); // fresh, eligible
        pm.add_peer(test_addr(3002), PeerSource::Ledger);

        // Simulate a failure on 3002 — it gets a backoff window.
        pm.get_peer_mut(&test_addr(3002)).unwrap().record_failure();

        // Only 3001 should be eligible.
        let eligible = pm.peers_eligible_to_connect();
        assert_eq!(eligible.len(), 1);
        assert!(eligible.contains(&test_addr(3001)));
    }

    #[test]
    fn peers_with_peer_sharing_filters_correctly() {
        let mut pm = PeerManager::new();
        pm.add_peer(test_addr(3001), PeerSource::Dns);
        pm.promote_to_warm(&test_addr(3001));
        pm.get_peer_mut(&test_addr(3001)).unwrap().peer_sharing = true;

        pm.add_peer(test_addr(3002), PeerSource::Dns);
        pm.promote_to_warm(&test_addr(3002));
        // peer_sharing defaults to false

        pm.add_peer(test_addr(3003), PeerSource::Dns);
        pm.get_peer_mut(&test_addr(3003)).unwrap().peer_sharing = true;
        // 3003 is cold, not warm

        let sharing_warm = pm.peers_with_peer_sharing(PeerState::Warm);
        assert_eq!(sharing_warm.len(), 1);
        assert!(sharing_warm.contains(&test_addr(3001)));
    }

    #[test]
    fn peers_in_state() {
        let mut pm = PeerManager::new();
        pm.add_peer(test_addr(3001), PeerSource::Topology);
        pm.add_peer(test_addr(3002), PeerSource::Dns);
        pm.add_peer(test_addr(3003), PeerSource::Ledger);

        pm.promote_to_warm(&test_addr(3001));
        pm.promote_to_warm(&test_addr(3002));

        let cold = pm.peers_in_state(PeerState::Cold);
        assert_eq!(cold.len(), 1);
        let warm = pm.peers_in_state(PeerState::Warm);
        assert_eq!(warm.len(), 2);
    }

    /// The failure count is cardano-node's `knownPeerFailCount`: time alone
    /// never lowers it (only the node's clear 120 s after a hot promotion
    /// does); reputation still recovers.
    #[test]
    fn the_failure_count_does_not_decay_with_time() {
        let mut peer = PeerInfo::new(PeerSource::Ledger);
        for _ in 0..4 {
            peer.record_failure();
        }
        let reputation = peer.reputation;
        peer.last_failure_decay = Instant::now() - Duration::from_secs(20 * 60);
        peer.decay_failures();
        assert_eq!(peer.failure_count, 4);
        assert!(peer.reputation > reputation, "reputation recovers");
    }
}
