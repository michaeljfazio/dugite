//! Big ledger peers through the node's real machinery: a node started by
//! `Node::run` (its startup snapshot checks, its peer manager), and the governor's
//! steps for root peers and big ledger peers against the
//! node's own ledger and LedgerSeq, with cardano-node 11.2.4's mainnet
//! `useLedgerAfterSlot` and peer-snapshot slot.
//!
//! cardano-node (ouroboros-network 2.1.1.0 `Governor/BigLedgerPeers.hs`,
//! `LedgerPeers.hs`; ouroboros-consensus `Node.hs` L615-616):
//!
//! - the governor asks the ledger-peers worker for `target - known` big
//!   ledger peers, and the worker answers from the peer snapshot while its
//!   slot is at or past the IMMUTABLE tip's (`lpGetLatestSlot =
//!   getImmTipSlot`), otherwise from the immutable ledger's big pools
//!   (`accBigPoolStakeMap`: every pool while the stake before it is at most
//!   90%);
//! - known big ledger peers are never cleared: they are forgotten one by one
//!   (cold, above target; or after repeated failures).
//!
//! So a hot big ledger peer stays one across every discovery round and every
//! source switch, and the Genesis HAA (five active big ledger peers) does
//! not drop because peers were rediscovered.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dugite_ledger::state::{LedgerState, PoolRegistration, StakeSnapshot};
use dugite_network::peer::governor::{
    Governor, GovernorAction, GovernorConfig, LocalRootGroupTarget, PeerTargets,
};
use dugite_primitives::block::{Point, Tip};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::Relay;
use dugite_primitives::value::Lovelace;

use super::empty_topology_tests::{counted_clock, only_sighup_test, with_hang_guard};
use super::era_tag_tests::Harness;
use super::networking::{ConnectionDirection, NodePeerManager};
use crate::config::DiffusionMode::{self, InitiatorAndResponder, InitiatorOnly};
use crate::genesis_peer_state::{FragAnchor, FragEntry, PeerStateRegistry};
use crate::gsm::{GenesisStateMachine, GenesisSyncState, GsmConfig};
use crate::topology::Topology;

const PV: u64 = 10;
/// cardano-node's `minActiveBigLedgerPeersForTrustedState`.
const MIN_BLP: usize = 5;
const RUN_SLOTS: u64 = 50;
const POLL: Duration = Duration::from_millis(5);
/// 11.2.4's mainnet `useLedgerAfterSlot` (`topology.json`).
const USE_LEDGER_AFTER: u64 = 200_620_811;
/// 11.2.4's mainnet peer snapshot slot (`peer-snapshot.json`).
const SNAPSHOT_SLOT: u64 = 200_803_835;
/// Snapshot pools, one relay each at 198.18.0.10 onwards (RFC 2544
/// benchmarking addresses, which the ledger-peer filter accepts).
const SNAPSHOT_POOLS: usize = 40;
/// Ledger pools, equal stake, one relay each at 198.18.1.10 onwards: 55 of
/// them are big (`takeWhilePrev (acc <= 0.9)`).
const LEDGER_POOLS: usize = 60;
const LEDGER_BIG_POOLS: usize = 55;
/// A tip age far past `maxCaughtUpAge` (20 min): the restart is too old to be
/// caught up.
const OLD_TIP_AGE_SECS: u64 = 200_000;
/// The governor's tick (`Node::run`).
const TICK: Duration = Duration::from_secs(2);
/// Ordinary ledger peers are asked for every 300 s here. (`Node::run` looks at each
/// tick.)
const PASS_TICKS: usize = 150;
/// 100 minutes of ticks: twenty passes, six bulk-sync hot churns (every
/// 900 s), ten warm churns (every 600 s), and every 300 s demotion cooldown
/// running out many times over.
const GOVERNOR_TICKS: usize = 3000;

fn snapshot_relays() -> Vec<SocketAddr> {
    (0..SNAPSHOT_POOLS)
        .map(|i| format!("198.18.0.{}:3001", 10 + i).parse().unwrap())
        .collect()
}

fn ledger_relays() -> Vec<SocketAddr> {
    (0..LEDGER_POOLS)
        .map(|i| format!("198.18.1.{}:3001", 10 + i).parse().unwrap())
        .collect()
}

fn closed_loopback_addr() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local addr");
    drop(listener);
    addr
}

/// A peer snapshot in cardano-node's format at [`SNAPSHOT_SLOT`].
fn peer_snapshot(magic: u64) -> String {
    peer_snapshot_at(magic, SNAPSHOT_SLOT, &snapshot_relays())
}

/// A peer snapshot at `slot` with one pool per relay.
fn peer_snapshot_at(magic: u64, slot: u64, relays: &[SocketAddr]) -> String {
    let pools: Vec<String> = relays
        .iter()
        .enumerate()
        .map(|(i, a)| {
            format!(
                r#"{{ "accumulatedStake": {}, "relativeStake": 0.0225, "relays": [ {{ "address": "{}", "port": {} }} ] }}"#,
                0.0225 * (i + 1) as f64,
                a.ip(),
                a.port()
            )
        })
        .collect();
    format!(
        r#"{{ "NetworkMagic": {magic}, "NodeToClientVersion": 23, "Point": {{ "blockPointHash": "7021b0be095d2f652a3cc45c655059bf1b9ef5d5e6717dbb168d1f42d7dd3f9b", "blockPointSlot": {slot} }}, "bigLedgerPools": [ {} ] }}"#,
        pools.join(", ")
    )
}

/// A Genesis relay's topology: `use_ledger_after` (11.2.4's mainnet
/// `useLedgerAfterSlot` in every test) and a peer snapshot; one public root,
/// unreachable, through which registration is observed. Without `trusted`,
/// no local roots and no bootstrap peers (no trusted-only clamp); with it,
/// that peer is a trustable local root and a bootstrap peer.
fn topology_with(
    public_root: SocketAddr,
    trusted: Option<SocketAddr>,
    use_ledger_after: i64,
) -> String {
    let (bootstrap, local) = match trusted {
        None => ("null".to_string(), String::new()),
        Some(t) => (
            format!(r#"[ {{ "address": "{}", "port": {} }} ]"#, t.ip(), t.port()),
            format!(
                r#"{{ "accessPoints": [ {{ "address": "{}", "port": {} }} ], "advertise": false, "trustable": true, "hotValency": 1, "warmValency": 1 }}"#,
                t.ip(),
                t.port()
            ),
        ),
    };
    format!(
        r#"{{
  "bootstrapPeers": {bootstrap},
  "localRoots": [ {local} ],
  "publicRoots": [ {{ "accessPoints": [ {{ "address": "{}", "port": {} }} ], "advertise": false }} ],
  "useLedgerAfterSlot": {use_ledger_after},
  "peerSnapshotFile": "peer-snapshot.json"
}}"#,
        public_root.ip(),
        public_root.port()
    )
}

// ── The machinery under test ─────────────────────────────────────────────────

/// The node's ledger-peer machinery: the ledger-peers worker `Node::run`
/// builds (from the snapshot its startup checks accepted), and the governor's
/// steps for root peers and big ledger peers.
struct Machinery {
    worker: Arc<tokio::sync::Mutex<crate::ledger_peers::LedgerPeersWorker>>,
}

impl Machinery {
    fn new(h: &Harness) -> Self {
        let snapshot = h
            .node
            .checked_peer_snapshot()
            .expect("the startup checks pass");
        assert!(snapshot.is_some(), "the snapshot is in use");
        Self::with_worker(
            crate::ledger_peers::UseLedgerPeers::from_topology(
                h.node.topology.use_ledger_after_slot,
            ),
            snapshot,
            Arc::new(dugite_network::peer::discovery::NoopDnsResolver),
        )
    }

    /// A worker from these parts, as `Node::run` builds it.
    fn with_worker(
        use_ledger_peers: crate::ledger_peers::UseLedgerPeers,
        snapshot: Option<crate::ledger_peers::PeerSnapshot>,
        resolver: Arc<dyn dugite_network::peer::discovery::DnsResolver>,
    ) -> Self {
        use rand::SeedableRng;
        Self {
            worker: Arc::new(tokio::sync::Mutex::new(
                crate::ledger_peers::LedgerPeersWorker::new(
                    use_ledger_peers,
                    snapshot,
                    resolver,
                    crate::ledger_peers::DnsLimits::default(),
                    rand::rngs::StdRng::seed_from_u64(1847),
                ),
            )),
        }
    }

    /// One round at `now`: the governor asks for big ledger peers first, then for
    /// root peers (ouroboros-network 2.1.1.0 `Governor.hs` L698-703).
    async fn discover(&self, h: &Harness, now: Instant, target_known: usize) {
        self.tick(h, now, target_known).await;
        self.pass(h, now).await;
    }

    /// The governor tick's root-peer step (its request awaited), with the deadline
    /// root-peer target.
    async fn pass(&self, h: &Harness, now: Instant) {
        self.pass_with(h, now, h.node.config.target_number_of_root_peers)
            .await;
    }

    /// The root-peer step with a root-peer target.
    async fn pass_with(&self, h: &Harness, now: Instant, root_target: usize) {
        if let Some(task) = super::public_root_peer_step(
            &h.node.linked_tasks,
            &h.node.peer_manager,
            &self.worker,
            &h.node.ledger_seq,
            now,
            root_target,
            false,
            super::public_root_access_points(&h.node.topology),
        )
        .await
        {
            task.await.expect("the request task");
        }
    }

    /// The governor tick's big-ledger-peer step (its request awaited), with
    /// the node's public roots.
    async fn tick(&self, h: &Harness, now: Instant, target_known: usize) {
        let roots = super::public_root_access_points(&h.node.topology);
        self.tick_with(h, now, target_known, true, roots).await;
    }

    /// The step with a request gate and public roots given.
    async fn tick_with(
        &self,
        h: &Harness,
        now: Instant,
        target_known: usize,
        enabled: bool,
        public_roots: Vec<(String, u16)>,
    ) {
        if let Some(task) = super::big_ledger_peer_step(
            &h.node.linked_tasks,
            &h.node.peer_manager,
            &self.worker,
            &h.node.ledger_seq,
            now,
            target_known,
            enabled,
            &HashSet::new(),
            &[],
            public_roots,
        )
        .await
        {
            task.await.expect("the request task");
        }
    }

    /// The root-peer step under the sync targets (root-peer target 0).
    async fn sync_pass(&self, h: &Harness, now: Instant) {
        self.pass_with(h, now, h.node.config.sync_target_number_of_root_peers)
            .await;
    }

    /// One governor tick at `now`, as `Node::run` computes it.
    fn governor_tick(
        &self,
        governor: &mut Governor,
        pm: &NodePeerManager,
        now: Instant,
    ) -> Vec<GovernorAction> {
        let local_root_targets: Vec<LocalRootGroupTarget> = pm
            .local_root_groups()
            .iter()
            .map(|g| LocalRootGroupTarget {
                members: g.addrs.iter().copied().collect(),
                warm_valency: g.warm_valency,
                hot_valency: g.hot_valency,
            })
            .collect();
        let big_ledger = pm.big_ledger_peers().clone();
        governor.compute_actions_with_blp_at(
            now,
            &pm.inner,
            &local_root_targets,
            &big_ledger,
            &HashSet::new(),
            None,
            &HashSet::new(),
        )
    }

    /// The tick's big-ledger-peer step, given the tick's governor actions
    /// (its request awaited), with the node's public roots.
    async fn step(
        &self,
        h: &Harness,
        now: Instant,
        target_known: usize,
        actions: &[GovernorAction],
    ) {
        if let Some(task) = super::big_ledger_peer_step(
            &h.node.linked_tasks,
            &h.node.peer_manager,
            &self.worker,
            &h.node.ledger_seq,
            now,
            target_known,
            true,
            &HashSet::new(),
            actions,
            super::public_root_access_points(&h.node.topology),
        )
        .await
        {
            task.await.expect("the request task");
        }
    }

    /// A SIGHUP's reload of the worker (`Node::run`'s SIGHUP handler).
    async fn sighup(&self, h: &Harness) {
        let topology = Topology::load(&h.node.topology_path).expect("a valid topology");
        super::reload_ledger_peers_on_sighup(
            &self.worker,
            &h.node.topology_path,
            &topology,
            u32::try_from(h.node.network_magic).unwrap(),
        )
        .await;
    }

    /// The worker's snapshot slot.
    async fn snapshot_slot(&self) -> Option<u64> {
        self.worker.lock().await.snapshot().and_then(|s| s.slot())
    }

    /// The big pools of the worker's current source.
    async fn source_big_pools(&self, _h: &Harness) -> usize {
        self.worker.lock().await.maps().big.len()
    }
}

/// `Node::run` has registered its peers.
fn registered(pm: &NodePeerManager, public_root: SocketAddr) -> bool {
    pm.inner.get_peer(&public_root).is_some()
}

// ── End of the machinery ─────────────────────────────────────────────────────

/// Start `Node::run` as a Genesis relay with [`topology`] and a peer
/// snapshot, stop it once it has registered its peers, then give it
/// [`LEDGER_POOLS`] registered pools, an immutable tip (the LedgerSeq
/// anchor) at `immutable_slot` and a volatile tip at `volatile_slot`.
async fn relay(immutable_slot: u64, volatile_slot: u64) -> (Harness, Machinery) {
    relay_with(immutable_slot, volatile_slot, None).await
}

/// [`relay`] with, if given, a trusted peer as a trustable local root and a
/// bootstrap peer.
async fn relay_with(
    immutable_slot: u64,
    volatile_slot: u64,
    trusted: Option<SocketAddr>,
) -> (Harness, Machinery) {
    relay_with_topology(immutable_slot, volatile_slot, |public_root| {
        topology_with(public_root, trusted, USE_LEDGER_AFTER as i64)
    })
    .await
}

/// [`relay`] with the topology `topology` builds around its public root.
async fn relay_with_topology(
    immutable_slot: u64,
    volatile_slot: u64,
    topology: impl FnOnce(SocketAddr) -> String,
) -> (Harness, Machinery) {
    let h = running_relay(immutable_slot, volatile_slot, topology).await;
    let m = Machinery::new(&h);
    (h, m)
}

/// [`relay_with_topology`] without the worker: a Genesis relay whose
/// `Node::run` has registered its peers, with the shipped-format snapshot
/// beside its topology and the ledger set.
async fn running_relay(
    immutable_slot: u64,
    volatile_slot: u64,
    topology: impl FnOnce(SocketAddr) -> String,
) -> Harness {
    let mut h = Harness::new(PV).await;
    let (tip, _) = h.bootstrap(Era::Conway, PV).await;
    h.node.consensus_mode = "genesis".into();
    let public_root = closed_loopback_addr();
    let path = h.dir.path().join("topology.json");
    std::fs::write(&path, topology(public_root)).unwrap();
    std::fs::write(
        h.dir.path().join("peer-snapshot.json"),
        peer_snapshot(h.node.network_magic),
    )
    .unwrap();
    h.node.topology = Topology::load(&path).expect("a valid topology");
    h.node.topology_path = path;
    let (clock, _) = counted_clock(&h, tip + 1, RUN_SLOTS).await;
    h.node.slot_clock_now_for_test = Some(clock);
    let pm = h.node.peer_manager.clone();
    let wait = async {
        loop {
            if registered(&*pm.read().await, public_root) {
                return;
            }
            tokio::time::sleep(POLL).await;
        }
    };
    tokio::select! {
        biased;
        r = h.node.run() => panic!("Node::run returned before registering its peers: {r:?}"),
        () = wait => {}
    }
    set_ledger(&h, immutable_slot, volatile_slot).await;
    h
}

/// Register [`LEDGER_POOLS`] equal-stake pools, each with one delegator: the start of the
/// node sums the stake of the pools up from the delegators'.
fn register_pools(ls: &mut LedgerState) {
    let mut set = StakeSnapshot::empty(ls.epoch);
    let (mut delegations, mut stake) = (HashMap::new(), HashMap::new());
    let params = Arc::make_mut(&mut ls.certs.pool_params);
    for (i, relay) in ledger_relays().into_iter().enumerate() {
        let id = Hash28::from_bytes([0x40 + i as u8; 28]);
        let SocketAddr::V4(v4) = relay else {
            unreachable!()
        };
        params.insert(
            id,
            PoolRegistration {
                pool_id: id,
                vrf_keyhash: Hash32::from_bytes([0x40 + i as u8; 32]),
                pledge: Lovelace(0),
                cost: Lovelace(340_000_000),
                margin_numerator: 0,
                margin_denominator: 1,
                reward_account: vec![0xe0; 29],
                owners: vec![],
                relays: vec![Relay::SingleHostAddr {
                    port: Some(v4.port()),
                    ipv4: Some(v4.ip().octets()),
                    ipv6: None,
                }],
                metadata_url: None,
                metadata_hash: None,
                bls_key: None,
            },
        );
        let (delegator, coin) = (Hash32::from_bytes([0x40 + i as u8; 32]), 1_000_000_000_000);
        delegations.insert(delegator, id);
        stake.insert(delegator, Lovelace(coin));
        set.pool_stake.insert(id, Lovelace(coin));
    }
    set.delegations = Arc::new(delegations);
    set.stake_distribution = Arc::new(stake);
    ls.epochs.snapshots.set = Some(set);
}

/// Register [`LEDGER_POOLS`] equal-stake pools, and put the immutable tip
/// (the LedgerSeq anchor) at `immutable_slot` and the volatile tip at
/// `volatile_slot`.
async fn set_ledger(h: &Harness, immutable_slot: u64, volatile_slot: u64) {
    let mut ls = h.node.ledger_state.write().await;
    register_pools(&mut ls);
    let tip = |slot: u64| Tip {
        point: Point::Specific(SlotNo(slot), Hash32::from_bytes([0x77; 32])),
        block_number: BlockNo(1),
    };
    let mut anchor: LedgerState = ls.clone();
    anchor.tip = tip(immutable_slot);
    ls.tip = tip(volatile_slot);
    drop(ls);
    h.node.ledger_seq.write().await.reset_anchor(anchor);
}

/// The known-big-ledger-peer target of a Genesis node too far behind to be
/// caught up (`SyncTargetNumberOfKnownBigLedgerPeers`).
fn sync_target_known(h: &Harness) -> usize {
    h.node.config.sync_target_number_of_known_big_ledger_peers
}

/// Make the first five known big ledger peers hot; the Genesis HAA holds.
async fn five_hot(h: &Harness) -> Vec<SocketAddr> {
    let mut pm = h.node.peer_manager.write().await;
    let mut blps: Vec<SocketAddr> = pm.big_ledger_peers().iter().copied().collect();
    blps.sort();
    assert!(
        blps.len() >= MIN_BLP,
        "known big ledger peers: {}",
        blps.len()
    );
    for a in &blps[..MIN_BLP] {
        pm.peer_connected(a, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(a);
    }
    assert!(
        pm.haa_satisfied(MIN_BLP),
        "control: five hot big ledger peers"
    );
    blps
}

/// The relay's immutable tip is past `useLedgerAfterSlot` and before the
/// snapshot's slot; its volatile tip is past the snapshot's slot. cardano-node
/// reads the IMMUTABLE tip, so every big ledger peer comes from the snapshot;
/// a second round keeps them all, and the five hot ones keep the HAA.
#[test]
fn big_ledger_peers_come_from_the_snapshot_until_the_immutable_tip_passes_it() {
    with_hang_guard("blp_snapshot_source", || async {
        let (h, m) = relay(USE_LEDGER_AFTER + 1000, SNAPSHOT_SLOT + 1000).await;
        let t0 = Instant::now();
        m.discover(&h, t0, sync_target_known(&h)).await;
        let before = five_hot(&h).await;
        let snapshot: HashSet<SocketAddr> = snapshot_relays().into_iter().collect();
        let not_snapshot: Vec<_> = before.iter().filter(|a| !snapshot.contains(a)).collect();
        assert!(
            not_snapshot.is_empty(),
            "big ledger peers not from the snapshot: {not_snapshot:?}"
        );
        assert_eq!(m.source_big_pools(&h).await, SNAPSHOT_POOLS);

        m.discover(&h, t0 + Duration::from_secs(10), sync_target_known(&h))
            .await;
        let pm = h.node.peer_manager.read().await;
        assert!(
            pm.haa_satisfied(MIN_BLP),
            "the five hot big ledger peers still count (active: {})",
            pm.active_big_ledger_peer_count()
        );
        let lost: Vec<_> = before
            .iter()
            .filter(|a| !pm.big_ledger_peers().contains(a))
            .collect();
        assert!(lost.is_empty(), "known big ledger peers lost: {lost:?}");
        assert!(pm.big_ledger_peers().iter().all(|a| snapshot.contains(a)));
    });
}

/// The immutable tip past the snapshot's slot: the big ledger peers come
/// from the ledger's big pools, all 55 of them (the source map), and the
/// governor holds no more than its known target, none of them a small pool.
/// A second round keeps them all, and the five hot ones keep the HAA.
#[test]
fn past_the_snapshot_the_big_ledger_peers_are_the_ledgers_big_pools() {
    with_hang_guard("blp_ledger_source", || async {
        let (h, m) = relay(SNAPSHOT_SLOT + 1000, SNAPSHOT_SLOT + 1000).await;
        let t0 = Instant::now();
        let target = sync_target_known(&h);
        m.discover(&h, t0, target).await;
        assert_eq!(
            m.source_big_pools(&h).await,
            LEDGER_BIG_POOLS,
            "every pool while the stake before it is at most 90%"
        );
        let before = five_hot(&h).await;
        let big: HashSet<SocketAddr> = ledger_relays()[..LEDGER_BIG_POOLS]
            .iter()
            .copied()
            .collect();
        let not_big: Vec<_> = before.iter().filter(|a| !big.contains(a)).collect();
        assert!(
            not_big.is_empty(),
            "big ledger peers not from a big pool: {not_big:?}"
        );
        assert!(before.len() <= target);

        m.discover(&h, t0 + Duration::from_secs(10), target).await;
        let pm = h.node.peer_manager.read().await;
        assert!(
            pm.haa_satisfied(MIN_BLP),
            "the five hot big ledger peers still count (active: {})",
            pm.active_big_ledger_peer_count()
        );
        let lost: Vec<_> = before
            .iter()
            .filter(|a| !pm.big_ledger_peers().contains(a))
            .collect();
        assert!(lost.is_empty(), "known big ledger peers lost: {lost:?}");
    });
}

/// The source switches from the snapshot to the ledger when the immutable
/// tip passes the snapshot's slot and the worker's maps expire (1847 s):
/// the snapshot's big ledger peers already known stay known, the five hot
/// ones keep the HAA, and the ones added after the switch come from the
/// ledger's big pools.
#[test]
fn a_switch_from_the_snapshot_to_the_ledger_keeps_the_known_big_ledger_peers() {
    with_hang_guard("blp_source_switch", || async {
        let (h, m) = relay(USE_LEDGER_AFTER + 1000, USE_LEDGER_AFTER + 1000).await;
        // A known target above the snapshot's 40 pools, so requests go on.
        let target = sync_target_known(&h).max(SNAPSHOT_POOLS + 10);
        let t0 = Instant::now();
        m.discover(&h, t0, target).await;
        let before = five_hot(&h).await;
        set_ledger(&h, SNAPSHOT_SLOT + 1000, SNAPSHOT_SLOT + 1000).await;
        // Past the maps' lifetime: the next request rebuilds them.
        m.discover(&h, t0 + Duration::from_secs(1848), target).await;
        assert_eq!(m.source_big_pools(&h).await, LEDGER_BIG_POOLS);
        let pm = h.node.peer_manager.read().await;
        assert!(
            pm.haa_satisfied(MIN_BLP),
            "the five hot big ledger peers still count (active: {})",
            pm.active_big_ledger_peer_count()
        );
        let lost: Vec<_> = before
            .iter()
            .filter(|a| !pm.big_ledger_peers().contains(a))
            .collect();
        assert!(lost.is_empty(), "known big ledger peers lost: {lost:?}");
        let big: HashSet<SocketAddr> = ledger_relays()[..LEDGER_BIG_POOLS]
            .iter()
            .copied()
            .collect();
        let added: Vec<_> = pm
            .big_ledger_peers()
            .iter()
            .filter(|a| !before.contains(a))
            .collect();
        assert!(!added.is_empty(), "the ledger's big pools were requested");
        assert!(added.iter().all(|a| big.contains(a)), "added: {added:?}");
    });
}

// ── A restart too old to be caught up ───────────────────────────────────────

fn syncing_governor(cfg: &crate::config::NodeConfig) -> Governor {
    let mut governor = Governor::new(GovernorConfig {
        targets: PeerTargets {
            target_warm: cfg.target_number_of_established_peers,
            target_hot: cfg.target_number_of_active_peers,
            max_cold: cfg.target_number_of_known_peers,
            target_warm_big_ledger: cfg.target_number_of_established_big_ledger_peers,
            target_hot_big_ledger: cfg.target_number_of_active_big_ledger_peers,
        },
        ..Default::default()
    });
    governor.update_targets(PeerTargets {
        target_warm: cfg.sync_target_number_of_established_peers,
        target_hot: cfg.sync_target_number_of_active_peers,
        max_cold: cfg.sync_target_number_of_known_peers,
        target_warm_big_ledger: cfg.sync_target_number_of_established_big_ledger_peers,
        target_hot_big_ledger: cfg.sync_target_number_of_active_big_ledger_peers,
    });
    governor
}

/// The SyncStatus emitter's active-BLP signal (`Node::run`): the minimum
/// when the HAA holds, the active big-ledger-peer count otherwise.
fn gsm_signal(pm: &NodePeerManager) -> usize {
    if pm.haa_satisfied(MIN_BLP) {
        MIN_BLP
    } else {
        pm.active_big_ledger_peer_count()
    }
}

/// A restarted Genesis relay: the caught-up marker from its last run is on
/// disk but its tip is more than 36 h old, so the GSM starts in PreSyncing
/// (`initializationGsmState`). Its immutable tip is past
/// `useLedgerAfterSlot`. Tick by tick (2 s on one simulated clock), in
/// `Node::run`'s order: the trusted-only clamp from the GSM state, the real
/// governor with the sync targets and the bulk-sync churn, then the
/// big-ledger-peer step given that tick's actions, then the actions (every
/// connect the clamp lets through succeeds), the ledger-peer pass every
/// 300 s, the GSM. Over 100 minutes the churns and cooldowns run many times.
/// The relay reaches five hot big ledger peers and leaves PreSyncing; once
/// the HAA holds it never drops, the GSM never goes back, no big ledger
/// peer being promoted is forgotten, and no tick holds the clamp.
async fn restart_too_old_reaches_five_hot_big_ledger_peers(h: &Harness, m: &Machinery) {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("caught_up.marker");
    std::fs::write(&marker, b"").unwrap();
    let registry = PeerStateRegistry::new();
    let mut gsm = GenesisStateMachine::new(
        GsmConfig {
            min_active_blp: MIN_BLP,
            min_caught_up_dwell_secs: 0,
            anti_thundering_herd_max_secs: 0,
            marker_path: marker,
            ..Default::default()
        },
        true,
        registry.clone(),
        Some(OLD_TIP_AGE_SECS),
    );
    assert_eq!(
        gsm.state(),
        GenesisSyncState::PreSyncing,
        "a restart too old to be caught up"
    );
    let st = registry.register("198.51.100.1:3001".parse().unwrap(), FragAnchor::Origin);
    st.on_roll_forward(FragEntry {
        slot: 10,
        hash: [1; 32],
        block_no: 1,
    });

    // Twenty ordinary peers learned through peer sharing: the ordinary
    // targets (5 active, 10 established) and churns work on them.
    {
        let mut pm = h.node.peer_manager.write().await;
        for i in 0..20u8 {
            pm.add_shared_peer(format!("198.18.2.{}:3001", 10 + i).parse().unwrap());
        }
    }
    let mut governor = syncing_governor(&h.node.config);
    governor.set_bulk_sync_mode(true);
    let target = sync_target_known(h);
    let t0 = Instant::now();
    let mut trace = Vec::new();
    let mut haa_held = false;
    let mut left_presyncing = false;
    let mut demotions = 0usize;
    let mut clamped_ticks = 0usize;
    for tick in 0..GOVERNOR_TICKS {
        let now = t0 + TICK * tick as u32;
        if tick > 0 && tick % PASS_TICKS == 0 {
            m.sync_pass(h, now).await;
        }
        // Node::run's order: the trusted-only clamp from the GSM state,
        // on the peer manager and the governor, then the actions.
        let clamp = {
            let pm = h.node.peer_manager.read().await;
            let clamp = h
                .node
                .bootstrap_peers_required(gsm.state())
                .then(|| pm.trusted_peer_addrs());
            pm.set_sync_trusted_clamp_active(clamp.is_some());
            clamp
        };
        clamped_ticks += usize::from(clamp.is_some());
        governor.set_sync_trusted_restriction(clamp.clone());
        let actions = m.governor_tick(&mut governor, &*h.node.peer_manager.read().await, now);
        m.step(h, now, target, &actions).await;
        let mut pm = h.node.peer_manager.write().await;
        for action in actions {
            match action {
                GovernorAction::PromoteToWarm(a) => {
                    governor.promotion_cold_completed(&a);
                    if clamp.as_ref().is_some_and(|t| !t.contains(&a)) {
                        continue; // LifecycleError::TrustedOnlyClamp
                    }
                    let was_big = pm.big_ledger_peers().contains(&a);
                    pm.peer_connected(&a, ConnectionDirection::Outbound);
                    assert!(
                        !was_big || pm.big_ledger_peers().contains(&a),
                        "a big ledger peer being promoted was forgotten: {a}"
                    );
                }
                GovernorAction::PromoteToHot(a) => {
                    pm.inner.promote_to_hot(&a);
                    governor.promotion_warm_completed(&a);
                }
                GovernorAction::DemoteToWarm(a) => {
                    demotions += 1;
                    pm.inner.demote_to_warm(&a);
                }
                GovernorAction::DemoteToCold(a) => {
                    demotions += 1;
                    pm.peer_disconnected(&a);
                }
                _ => {}
            }
        }
        let haa = pm.haa_satisfied(MIN_BLP);
        gsm.evaluate(gsm_signal(&pm), 1, OLD_TIP_AGE_SECS);
        let state = gsm.state();
        trace.push(format!(
            "tick {tick}: known_blp={} active_blp={} haa={haa} -> {state:?}",
            pm.big_ledger_peers().len(),
            pm.active_big_ledger_peer_count(),
        ));
        assert!(
            !(haa_held && !haa),
            "the HAA dropped after holding\n{}",
            trace.join("\n")
        );
        assert!(
            !(left_presyncing && state == GenesisSyncState::PreSyncing),
            "the GSM went back to PreSyncing\n{}",
            trace.join("\n")
        );
        haa_held |= haa;
        left_presyncing |= state != GenesisSyncState::PreSyncing;
    }
    assert!(haa_held, "five hot big ledger peers\n{}", trace.join("\n"));
    assert!(demotions > 0, "the churns ran\n{}", trace.join("\n"));
    assert!(
        left_presyncing,
        "the GSM left PreSyncing\n{}",
        trace.join("\n")
    );
    assert_eq!(clamped_ticks, 0, "no tick held the trusted-only clamp");
}

/// [`restart_too_old_reaches_five_hot_big_ledger_peers`] for a relay with
/// no local roots and no bootstrap peers.
#[test]
fn a_restart_too_old_to_be_caught_up_reaches_five_hot_big_ledger_peers_and_leaves_presyncing() {
    with_hang_guard("blp_restart", || async {
        let (h, m) = relay(USE_LEDGER_AFTER + 1000, USE_LEDGER_AFTER + 1000).await;
        restart_too_old_reaches_five_hot_big_ledger_peers(&h, &m).await;
    });
}

/// 11.2.4's mainnet topology (`configuration/cardano/mainnet-topology.json`):
/// two `bootstrapPeers`, an empty non-trustable local-root group,
/// `useLedgerAfterSlot` 200620811 and a peer snapshot. The bootstrap peers
/// are TEST-NET-1 addresses, never reachable. One unreachable public root
/// is added, through which registration is observed (11.2.4's public-root
/// group is empty).
fn mainnet_topology(public_root: SocketAddr) -> String {
    format!(
        r#"{{
  "bootstrapPeers": [
    {{ "address": "192.0.2.1", "port": 3001 }},
    {{ "address": "192.0.2.2", "port": 3001 }}
  ],
  "localRoots": [ {{ "accessPoints": [], "advertise": false, "trustable": false, "valency": 1 }} ],
  "peerSnapshotFile": "peer-snapshot.json",
  "publicRoots": [ {{ "accessPoints": [ {{ "address": "{}", "port": {} }} ], "advertise": false }} ],
  "useLedgerAfterSlot": {USE_LEDGER_AFTER}
}}"#,
        public_root.ip(),
        public_root.port()
    )
}

/// The shipped mainnet configuration, restarted with a tip more than 36 h
/// old (PR #1843's review, N1). cardano-node 11.2.4 runs mainnet in
/// GenesisMode and discards its `bootstrapPeers` there (`TopologyP2P.hs`
/// L104-108), so the node is `Unrestricted` with no bootstrap peers: the HAA
/// needs five active big ledger peers (`outboundConnectionsState`, ON
/// cardano-diffusion 1.4.1.0 `Governor/Types.hs` L59-118) and nothing
/// clamps it to trusted peers (`requiresBootstrapPeers` is False,
/// `Bootstrap.hs` L44-46). Through `Node::run`'s registration, the real
/// governor, the ledger-peers worker (snapshot at 200803835, then the
/// ledger) and twenty ledger-peer passes, the node reaches five hot big
/// ledger peers, leaves PreSyncing and never goes back.
#[test]
fn a_mainnet_relay_too_old_to_be_caught_up_discards_bootstrap_peers_and_leaves_presyncing() {
    with_hang_guard("blp_restart_mainnet", || async {
        let (h, m) = relay_with_topology(
            USE_LEDGER_AFTER + 1000,
            USE_LEDGER_AFTER + 1000,
            mainnet_topology,
        )
        .await;
        assert!(
            h.node.topology.bootstrap_peers.is_none(),
            "Genesis mode discards bootstrapPeers"
        );
        {
            let pm = h.node.peer_manager.read().await;
            assert_eq!(
                pm.association_mode(),
                super::networking::AssociationMode::Unrestricted
            );
            assert!(
                pm.trusted_peer_addrs().is_empty(),
                "no bootstrap peer and no trustable local root"
            );
        }
        restart_too_old_reaches_five_hot_big_ledger_peers(&h, &m).await;
    });
}

// ── Requests while the trusted-only clamp holds ─────────────────────────────

/// A Genesis relay with a trustable local root and a bootstrap peer, too old
/// to be caught up, run by `Node::run`'s own governor loop. cardano-node
/// reverts `bootstrapPeers` to `DontUseBootstrapPeers` in Genesis mode
/// (cardano-node 11.2.4 `TopologyP2P.hs` L104-108), so
/// `requiresBootstrapPeers` is False: no trusted-only clamp, and
/// big-ledger-peer requests go on (`enableProgressMakingActions`). The
/// running relay discards its bootstrap peers and learns its big ledger
/// peers with the clamp off.
#[test]
fn a_genesis_relay_discards_its_bootstrap_peers_and_requests_big_ledger_peers_unclamped() {
    with_hang_guard("blp_clamp_requests", || async {
        let mut h = prepared_with(String::new(), Some(closed_loopback_addr())).await;
        let path = h.dir.path().join("peer-snapshot.json");
        std::fs::write(path, peer_snapshot(h.node.network_magic)).unwrap();
        // No GSM actor: the state stays PreSyncing (a restart too old to be
        // caught up).
        let parts = h.node.gsm_actor_parts.take().expect("the GSM actor parts");
        parts.snapshot_tx.send_replace(crate::gsm::GsmSnapshot {
            state: GenesisSyncState::PreSyncing,
            loe_slot: Some(0),
            genesis_mode: true,
        });
        drop(parts);
        assert!(!h.node.topology.local_roots.is_empty());
        assert!(h
            .node
            .topology
            .bootstrap_peers
            .as_ref()
            .is_some_and(|b| !b.is_empty()));
        let pm = h.node.peer_manager.clone();
        let wait = async {
            loop {
                if !pm.read().await.big_ledger_peers().is_empty() {
                    return;
                }
                tokio::time::sleep(POLL).await;
            }
        };
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = wait => {}
            () = tokio::time::sleep(Duration::from_secs(30)) => {
                let pm = pm.read().await;
                panic!(
                    "clamp active: {}, big ledger peers known: {}",
                    pm.sync_trusted_clamp_active(),
                    pm.big_ledger_peers().len()
                )
            }
        }
        assert!(
            h.node.topology.bootstrap_peers.is_none(),
            "Genesis mode discards bootstrapPeers"
        );
        assert!(
            !pm.read().await.sync_trusted_clamp_active(),
            "no trusted-only clamp without bootstrap peers"
        );
    });
}

/// The gate's every arm (`requiresBootstrapPeers ubp lsj = isBootstrapPeersEnabled
/// ubp && lsj == TooOld`), with cardano-node's inputs: Genesis mode drops
/// the bootstrap peers, Praos mode uses them (an empty list included), and
/// the ledger is too old below CaughtUp.
#[test]
fn the_request_gate_is_requires_bootstrap_peers() {
    use super::networking::{requires_bootstrap_peers, UseBootstrapPeers};
    let some = UseBootstrapPeers::UseBootstrapPeers { access_points: 1 };
    let dont = UseBootstrapPeers::DontUseBootstrapPeers;
    assert!(requires_bootstrap_peers(some, true));
    assert!(!requires_bootstrap_peers(some, false));
    assert!(!requires_bootstrap_peers(dont, true));
    assert!(!requires_bootstrap_peers(dont, false));
    with_hang_guard("blp_gate_arms", || async {
        let mut h = Harness::new(PV).await;
        let path = h.dir.path().join("topology.json");
        let mut gate = |bootstrap: &str, genesis: bool, gsm: GenesisSyncState| {
            std::fs::write(
                &path,
                format!(
                    r#"{{ "bootstrapPeers": {bootstrap}, "localRoots": [ {{ "accessPoints": [ {{ "address": "198.18.9.2", "port": 3001 }} ], "advertise": false, "trustable": true, "hotValency": 1, "warmValency": 1 }} ], "publicRoots": [] }}"#
                ),
            )
            .unwrap();
            h.node.topology = Topology::load(&path).expect("a valid topology");
            h.node.big_ledger_peer_requests_enabled(genesis, gsm)
        };
        let some = r#"[ { "address": "198.18.9.1", "port": 3001 } ]"#;
        use GenesisSyncState::{CaughtUp, PreSyncing, Syncing};
        // Praos with bootstrap peers: closed while too old.
        assert!(!gate(some, false, Syncing));
        assert!(!gate(some, false, PreSyncing));
        assert!(!gate("[]", false, Syncing), "an empty list is in use");
        assert!(gate(some, false, CaughtUp));
        // Praos without bootstrap peers, and Genesis whatever its topology.
        assert!(gate("null", false, Syncing));
        assert!(gate(some, true, Syncing));
        assert!(gate(some, true, PreSyncing));
        assert!(gate("null", true, Syncing));
    });
}

/// A node without bootstrap peers that falls below CaughtUp keeps its peers, big ledger
/// peers and ordinary ones: no restriction to trusted peers holds. With one, the
/// untrusted peers go. The restriction and the choice of peers are the ones
/// that `Node::run` makes when the state changes.
#[test]
fn falling_behind_closes_peers_only_under_the_trusted_only_clamp() {
    with_hang_guard("blp_fall_behind", || async {
        let mut h = Harness::new(PV).await;
        let path = h.dir.path().join("topology.json");
        let big: SocketAddr = "198.18.9.3:3001".parse().unwrap();
        let ordinary: SocketAddr = "198.18.9.4:3001".parse().unwrap();
        for (bootstrap, swept) in [
            ("null", vec![]),
            (
                r#"[ { "address": "198.18.9.1", "port": 3001 } ]"#,
                vec![big, ordinary],
            ),
        ] {
            std::fs::write(
                &path,
                format!(
                    r#"{{ "bootstrapPeers": {bootstrap}, "localRoots": [], "publicRoots": [] }}"#
                ),
            )
            .unwrap();
            h.node.topology = Topology::load(&path).expect("a valid topology");
            let mut pm = NodePeerManager::new(Default::default());
            pm.add_ledger_peer(ordinary);
            pm.add_big_ledger_peer(big);
            for addr in [big, ordinary] {
                pm.peer_connected(&addr, ConnectionDirection::Outbound);
                pm.inner.promote_to_hot(&addr);
            }
            for state in [GenesisSyncState::Syncing, GenesisSyncState::PreSyncing] {
                let mut rule = super::bootstrap_peers::BootstrapPeersOnly::default();
                rule.step(
                    h.node.bootstrap_peers_required(state),
                    false,
                    Instant::now(),
                );
                let mut closed: Vec<_> = rule.given_up(&pm).into_iter().collect();
                closed.sort();
                assert_eq!(closed, swept, "bootstrap peers {bootstrap}, {state:?}");
            }
        }
    });
}

// ── The snapshot against our chain ──────────────────────────────────────────

/// The snapshot's block is looked for among the immutable blocks, at its slot or
/// the first one after it, and only once the immutable tip is there. A request that
/// has the worker puts the round off.
#[tokio::test]
async fn the_peer_snapshot_is_compared_with_the_immutable_chain() {
    use crate::ledger_peers::{PeerSnapshot, PeerSnapshotCheck, SnapshotPoint, UseLedgerPeers};
    let hash = |slot: u64| Hash32::from_bytes([slot as u8; 32]);
    let dir = tempfile::tempdir().unwrap();
    let mut db = dugite_storage::ChainDB::open(dir.path()).unwrap();
    let block = |slot: u64| vec![0x41, slot as u8];
    let (h10, h20, b10, b20) = (hash(10), hash(20), block(10), block(20));
    db.put_blocks_batch(&[(SlotNo(10), &h10, BlockNo(1), &b10, false)])
        .unwrap();
    let chain = dugite_storage::SharedChainDb::new(db);
    let snapshot = |slot: u64, hash: Hash32| {
        Some(PeerSnapshot {
            point: SnapshotPoint::Block {
                slot,
                hash: hash.as_bytes().to_vec(),
            },
            network_magic: 1,
            pools: vec![],
        })
    };
    let m = Machinery::with_worker(
        UseLedgerPeers::Always,
        snapshot(20, h20),
        Arc::new(dugite_network::peer::discovery::NoopDnsResolver),
    );
    let mut check = PeerSnapshotCheck::default();

    let results =
        super::check_peer_snapshot_against_chain(&mut check, &m.worker, &chain, true).await;
    assert!(results.is_empty(), "slot 20 is not immutable yet");

    chain
        .write()
        .await
        .put_blocks_batch(&[(SlotNo(20), &h20, BlockNo(2), &b20, false)])
        .unwrap();
    {
        let _request = m.worker.lock().await;
        let results =
            super::check_peer_snapshot_against_chain(&mut check, &m.worker, &chain, true).await;
        assert!(results.is_empty(), "the worker is taken");
    }
    // The same slot with another hash, then a slot with no block.
    for (next, same) in [
        (snapshot(20, h10), true),
        (snapshot(15, h20), false),
        (None, true),
    ] {
        let results =
            super::check_peer_snapshot_against_chain(&mut check, &m.worker, &chain, true).await;
        assert_eq!(results, vec![same]);
        m.worker.lock().await.set_snapshot(next);
    }
    let results =
        super::check_peer_snapshot_against_chain(&mut check, &m.worker, &chain, true).await;
    assert!(results.is_empty(), "once each");
}

// ── A request with no source yet, and a request that fails ─────────────────

/// A resolver for public roots given by name: every name answers `ips`;
/// the `panic_on`-th lookup panics.
struct ScriptedResolver {
    lookups: std::sync::atomic::AtomicUsize,
    panic_on: Option<usize>,
    ips: Vec<std::net::IpAddr>,
}

#[async_trait::async_trait]
impl dugite_network::peer::discovery::DnsResolver for ScriptedResolver {
    async fn srv_lookup(
        &self,
        _host: &str,
    ) -> Result<Vec<dugite_network::peer::discovery::SrvRecord>, String> {
        let k = self
            .lookups
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        assert!(Some(k) != self.panic_on, "the resolver fails");
        Ok(vec![])
    }
    async fn a_aaaa_lookup(&self, _host: &str) -> Vec<std::net::IpAddr> {
        self.ips.clone()
    }
}

/// A relay whose ledger is not yet past `useLedgerAfterSlot` and that has no
/// peer snapshot: the worker has no source and answers `Nothing`, so
/// cardano-node's request returns the configured public roots, resolved.
/// The new ones become public roots, never big ledger peers, and the next
/// request waits their TTL (60 s, `minTTL`).
#[test]
fn with_no_source_a_request_adds_the_public_roots() {
    with_hang_guard("blp_no_source", || async {
        let (h, _) = relay(USE_LEDGER_AFTER - 1000, USE_LEDGER_AFTER - 1000).await;
        let new_root: SocketAddr = "198.18.3.7:3001".parse().unwrap();
        let m = Machinery::with_worker(
            crate::ledger_peers::UseLedgerPeers::After(USE_LEDGER_AFTER),
            None,
            Arc::new(ScriptedResolver {
                lookups: Default::default(),
                panic_on: None,
                ips: vec![new_root.ip()],
            }),
        );
        let t0 = Instant::now();
        let roots = vec![("relays.example".to_string(), 3001)];
        m.tick_with(&h, t0, sync_target_known(&h), true, roots)
            .await;
        let pm = h.node.peer_manager.read().await;
        assert!(pm.big_ledger_peers().is_empty());
        assert_eq!(
            pm.inner.get_peer(&new_root).map(|p| p.source),
            Some(dugite_network::peer::manager::PeerSource::Topology),
            "the public root answered is a public root"
        );
        let target = sync_target_known(&h);
        assert_eq!(
            pm.big_ledger_peer_request_due(t0 + Duration::from_secs(59), target, true),
            None
        );
        assert!(pm
            .big_ledger_peer_request_due(t0 + Duration::from_secs(61), target, true)
            .is_some());
    });
}

/// While bootstrap peers are required the public roots are those (cardano-diffusion
/// 1.4.1.0 `PeerSelectionActions.hs` L71-79): no request goes to the ledger or to the
/// topology's public roots, whatever the target. The first round after that asks.
#[test]
fn no_public_root_is_asked_for_while_bootstrap_peers_are_required() {
    with_hang_guard("roots_bootstrap_required", || async {
        let (h, _) = relay(USE_LEDGER_AFTER - 1000, USE_LEDGER_AFTER - 1000).await;
        let new_root: SocketAddr = "198.18.3.8:3001".parse().unwrap();
        let resolver = Arc::new(ScriptedResolver {
            lookups: Default::default(),
            panic_on: None,
            ips: vec![new_root.ip()],
        });
        let m = Machinery::with_worker(
            crate::ledger_peers::UseLedgerPeers::After(USE_LEDGER_AFTER),
            None,
            resolver.clone(),
        );
        let now = Instant::now();
        let ask = |required: bool| {
            super::public_root_peer_step(
                &h.node.linked_tasks,
                &h.node.peer_manager,
                &m.worker,
                &h.node.ledger_seq,
                now,
                1000,
                required,
                vec![("relays.example".to_string(), 3001)],
            )
        };
        assert!(ask(true).await.is_none());
        assert_eq!(
            resolver.lookups.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        let request = ask(false).await.expect("a request is due at once");
        request.await.expect("the request task");
        let pm = h.node.peer_manager.read().await;
        assert!(pm.inner.get_peer(&new_root).is_some());
    });
}

/// Answers nothing for `silent.example`, and `ip` for any other name.
struct SilentForOne {
    asked: Arc<tokio::sync::Notify>,
    ip: std::net::IpAddr,
}

#[async_trait::async_trait]
impl dugite_network::peer::discovery::DnsResolver for SilentForOne {
    async fn srv_lookup(
        &self,
        host: &str,
    ) -> Result<Vec<dugite_network::peer::discovery::SrvRecord>, String> {
        if host == "silent.example" {
            self.asked.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(vec![])
    }
    async fn a_aaaa_lookup(&self, host: &str) -> Vec<std::net::IpAddr> {
        if host == "silent.example" {
            std::future::pending::<()>().await;
        }
        vec![self.ip]
    }
}

/// A public root whose name is never answered: the request ends all the same, with
/// the other roots (cardano-node gives a query 3 s), and meanwhile a SIGHUP can
/// take the worker.
#[test]
fn a_public_root_that_is_never_answered_holds_up_neither_request_nor_worker() {
    with_hang_guard("blp_silent_public_root", || async {
        let (h, _) = relay(USE_LEDGER_AFTER - 1000, USE_LEDGER_AFTER - 1000).await;
        let root: SocketAddr = "198.18.3.7:3001".parse().unwrap();
        let asked = Arc::new(tokio::sync::Notify::new());
        let m = Machinery::with_worker(
            crate::ledger_peers::UseLedgerPeers::After(USE_LEDGER_AFTER),
            None,
            Arc::new(SilentForOne {
                asked: asked.clone(),
                ip: root.ip(),
            }),
        );
        let roots = ["silent.example", "relays.example"].map(|n| (n.to_string(), 3001));
        let mut task = super::big_ledger_peer_step(
            &h.node.linked_tasks,
            &h.node.peer_manager,
            &m.worker,
            &h.node.ledger_seq,
            Instant::now(),
            sync_target_known(&h),
            true,
            &HashSet::new(),
            &[],
            roots.to_vec(),
        )
        .await
        .expect("a request starts");
        asked.notified().await;
        assert!(m.worker.try_lock().is_ok(), "the worker is free");
        assert_eq!(
            task.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
            "the request still waits"
        );
        let added = tokio::time::timeout(Duration::from_secs(60), task)
            .await
            .expect("the request ends")
            .unwrap();
        assert_eq!(added, vec![root]);
    });
}

/// A request whose job fails takes the exception path: after one answer
/// with no new peer (backoff 1, 2 s), a failure steps the backoff the
/// failure way (`min 1 0 - 1 = -1`) and the next request waits 2 s, where
/// one more answer without new peers would wait 4 s. (Each wait counts from
/// the request's completion, a little after the tick.)
#[test]
fn a_failed_request_takes_the_exception_backoff() {
    with_hang_guard("blp_request_failure", || async {
        let (h, _) = relay(USE_LEDGER_AFTER - 1000, USE_LEDGER_AFTER - 1000).await;
        let m = Machinery::with_worker(
            crate::ledger_peers::UseLedgerPeers::After(USE_LEDGER_AFTER),
            None,
            Arc::new(ScriptedResolver {
                lookups: Default::default(),
                panic_on: Some(2),
                ips: vec![],
            }),
        );
        let target = sync_target_known(&h);
        let roots = vec![("relays.example".to_string(), 3001)];
        let t0 = Instant::now();
        m.tick_with(&h, t0, target, true, roots.clone()).await;
        let t1 = t0 + Duration::from_secs(3);
        {
            let pm = h.node.peer_manager.read().await;
            assert!(
                pm.big_ledger_peer_request_due(t1, target, true).is_some(),
                "no new peer: the next request after 2 s"
            );
        }
        m.tick_with(&h, t1, target, true, roots).await;
        let pm = h.node.peer_manager.read().await;
        assert!(
            pm.big_ledger_peer_request_due(t1 + Duration::from_secs(3), target, true)
                .is_some(),
            "the failure waits 2 s, not 4 s"
        );
        assert!(h.node.ledger_halt.borrow().is_none(), "the node goes on");
    });
}

/// A panic in the ledger-peers worker itself halts the node, whichever peers were
/// asked for: cardano-node waits for the end of that thread (`Diffusion.hs` L796, L831).
#[test]
fn a_panic_in_the_ledger_peers_worker_halts_the_node() {
    with_hang_guard("ledger_peers_worker_panics", || async {
        for big in [true, false] {
            let (h, m) = relay(USE_LEDGER_AFTER + 1000, USE_LEDGER_AFTER + 1000).await;
            let panics = &h.node.linked_tasks.ledger_peers_panic;
            panics.store(true, std::sync::atomic::Ordering::SeqCst);
            let roots = super::public_root_access_points(&h.node.topology);
            let (node, now) = (&h.node, Instant::now());
            assert!(node.ledger_halt.borrow().is_none(), "control: it runs");
            let (tasks, pm, seq) = (&node.linked_tasks, &node.peer_manager, &node.ledger_seq);
            let request = if big {
                let target = sync_target_known(&h);
                let none = HashSet::new();
                super::big_ledger_peer_step(
                    tasks,
                    pm,
                    &m.worker,
                    seq,
                    now,
                    target,
                    true,
                    &none,
                    &[],
                    roots,
                )
                .await
            } else {
                let target = node.config.target_number_of_root_peers;
                super::public_root_peer_step(tasks, pm, &m.worker, seq, now, target, false, roots)
                    .await
            };
            let mut halt = node.ledger_halt.subscribe();
            request
                .expect("a request starts")
                .await
                .expect_err("the request has no answer");
            let halted = tokio::time::timeout(
                Duration::from_secs(10),
                halt.wait_for(|cause| cause.is_some()),
            );
            assert_eq!(
                halted.await.expect("the node runs on").unwrap().as_deref(),
                Some("the task 'ledger peers' panicked: test: the ledger-peers worker")
            );
        }
    });
}

// ── A SIGHUP reloads the peer snapshot ──────────────────────────────────────

/// cardano-node rereads the peer snapshot on SIGHUP with its startup checks,
/// except that nothing stops the node: a snapshot older than
/// `useLedgerAfterSlot` is refused and the current one stays; an unusable
/// one (wrong network) leaves the node without a snapshot; a newer one is
/// used, from the worker's next rebuild of its maps.
#[test]
fn a_sighup_reloads_the_peer_snapshot() {
    with_hang_guard("blp_sighup_snapshot", || async {
        let (h, m) = relay(USE_LEDGER_AFTER + 1000, USE_LEDGER_AFTER + 1000).await;
        let target = sync_target_known(&h).max(SNAPSHOT_POOLS + 10);
        let file = h.dir.path().join("peer-snapshot.json");
        let magic = h.node.network_magic;
        let t0 = Instant::now();
        m.tick(&h, t0, target).await;
        assert_eq!(m.snapshot_slot().await, Some(SNAPSHOT_SLOT));

        let newer = SNAPSHOT_SLOT + 500;
        let relays: Vec<SocketAddr> = (0..SNAPSHOT_POOLS)
            .map(|i| format!("198.18.2.{}:3001", 10 + i).parse().unwrap())
            .collect();
        std::fs::write(&file, peer_snapshot_at(magic, newer, &relays)).unwrap();
        m.sighup(&h).await;
        assert_eq!(m.snapshot_slot().await, Some(newer), "the newer snapshot");
        // Past the maps' lifetime, the next request draws from it.
        m.tick(&h, t0 + Duration::from_secs(1848), target).await;
        {
            let pm = h.node.peer_manager.read().await;
            assert!(
                relays.iter().any(|a| pm.big_ledger_peers().contains(a)),
                "big ledger peers from the reloaded snapshot"
            );
        }

        std::fs::write(
            &file,
            peer_snapshot_at(magic, USE_LEDGER_AFTER - 1, &relays),
        )
        .unwrap();
        m.sighup(&h).await;
        assert_eq!(
            m.snapshot_slot().await,
            Some(newer),
            "too old: refused, the current one stays"
        );

        std::fs::write(&file, peer_snapshot_at(magic + 1, newer, &relays)).unwrap();
        m.sighup(&h).await;
        assert_eq!(m.snapshot_slot().await, None, "wrong network: none");
    });
}

/// During startup a snapshot that fails its checks leaves the one in use, as
/// cardano-node's startup handler does (`isStartup`, `Run.hs` L742-795): only
/// one unreadable in Praos mode clears it. The snapshot is reread when the
/// topology could not be, too.
#[cfg(unix)]
#[test]
fn a_refused_snapshot_on_a_sighup_during_startup_leaves_the_one_in_use() {
    with_hang_guard("blp_startup_sighup_snapshot", || async {
        let (mut h, _m) = relay(USE_LEDGER_AFTER + 1000, USE_LEDGER_AFTER + 1000).await;
        let file = h.dir.path().join("peer-snapshot.json");
        let magic = h.node.network_magic;
        let relays = snapshot_relays();
        let mut snapshot = h.node.checked_peer_snapshot().expect("the startup checks");
        let slot =
            |s: &Option<crate::ledger_peers::PeerSnapshot>| s.as_ref().and_then(|s| s.slot());
        assert_eq!(slot(&snapshot), Some(SNAPSHOT_SLOT));

        let newer = SNAPSHOT_SLOT + 500;
        for (what, text) in [
            (
                "too old",
                peer_snapshot_at(magic, USE_LEDGER_AFTER - 1, &relays),
            ),
            (
                "another network's",
                peer_snapshot_at(magic + 1, newer, &relays),
            ),
            ("unreadable in Genesis mode", "{ not json".to_string()),
        ] {
            std::fs::write(&file, text).unwrap();
            let topology = Topology::load(&h.node.topology_path).expect("a valid topology");
            h.node.apply_startup_reload(Some(topology), &mut snapshot);
            assert_eq!(slot(&snapshot), Some(SNAPSHOT_SLOT), "{what}");
        }

        std::fs::write(&file, peer_snapshot_at(magic, newer, &relays)).unwrap();
        h.node.apply_startup_reload(None, &mut snapshot);
        assert_eq!(slot(&snapshot), Some(newer), "a good one replaces it");

        h.node.consensus_mode = "praos".into();
        std::fs::write(&file, "{ not json").unwrap();
        h.node.apply_startup_reload(None, &mut snapshot);
        assert!(snapshot.is_none(), "unreadable in Praos mode");
    });
}

// ── Roots and big ledger peers stay disjoint across a SIGHUP ────────────────

/// A big ledger peer from the snapshot that a SIGHUP topology reload names
/// as a local root (and a bootstrap peer) is a big ledger peer no more, and
/// later requests never add it back (`Governor/Monitor.hs` L382-389,
/// `BigLedgerPeers.hs` L172-175).
#[test]
fn a_big_ledger_peer_named_a_local_root_on_sighup_is_one_no_more() {
    with_hang_guard("blp_sighup_local_root", || async {
        let (h, m) = relay(USE_LEDGER_AFTER + 1000, USE_LEDGER_AFTER + 1000).await;
        let target = sync_target_known(&h).max(SNAPSHOT_POOLS + 10);
        let t0 = Instant::now();
        m.tick(&h, t0, target).await;
        let x = {
            let pm = h.node.peer_manager.read().await;
            *pm.big_ledger_peers()
                .iter()
                .min()
                .expect("big ledger peers from the snapshot")
        };
        let public_root = closed_loopback_addr();
        std::fs::write(
            &h.node.topology_path,
            topology_with(public_root, Some(x), USE_LEDGER_AFTER as i64),
        )
        .unwrap();
        let topology = Topology::load(&h.node.topology_path).expect("a valid topology");
        let public_roots = std::sync::RwLock::new(Vec::new());
        let roots = super::topology_roots::TopologyRoots::new(h.node.topology.clone());
        super::add_reloaded_topology_peers(
            &h.node.peer_manager,
            &public_roots,
            &roots,
            &dugite_network::peer::discovery::NoopDnsResolver,
            topology,
        )
        .await;
        assert_eq!(
            *public_roots.read().unwrap(),
            vec![(public_root.ip().to_string(), public_root.port())],
            "the reloaded topology's public roots"
        );
        {
            let pm = h.node.peer_manager.read().await;
            assert!(!pm.big_ledger_peers().contains(&x), "a root now");
            assert_eq!(
                pm.inner.get_peer(&x).map(|p| p.source),
                Some(dugite_network::peer::manager::PeerSource::Topology)
            );
        }
        // Later requests (past the maps' lifetime) never add it back.
        for k in 1..=3u64 {
            m.tick(&h, t0 + Duration::from_secs(1848 * k), target).await;
        }
        let pm = h.node.peer_manager.read().await;
        assert!(
            !pm.big_ledger_peers().contains(&x),
            "never a big ledger peer again"
        );
    });
}

// ── Node::run itself: the startup checks and the governor's requests ───────

/// A Genesis relay set up as [`relay`] sets it up, with `snapshot` as its
/// peer snapshot file, before `Node::run`.
async fn prepared(snapshot: String) -> Harness {
    prepared_with(snapshot, None).await
}

/// [`prepared`] with, if given, a trusted peer as a trustable local root
/// and a bootstrap peer.
async fn prepared_with(snapshot: String, trusted: Option<SocketAddr>) -> Harness {
    let mut h = Harness::new(PV).await;
    let (tip, _) = h.bootstrap(Era::Conway, PV).await;
    h.node.consensus_mode = "genesis".into();
    let path = h.dir.path().join("topology.json");
    std::fs::write(
        &path,
        topology_with(closed_loopback_addr(), trusted, USE_LEDGER_AFTER as i64),
    )
    .unwrap();
    std::fs::write(h.dir.path().join("peer-snapshot.json"), snapshot).unwrap();
    h.node.topology = Topology::load(&path).expect("a valid topology");
    h.node.topology_path = path;
    let (clock, _) = counted_clock(&h, tip + 1, RUN_SLOTS).await;
    h.node.slot_clock_now_for_test = Some(clock);
    h
}

/// `Node::run`'s outcome within `limit`, `None` while it is still running.
async fn run_for(h: &mut Harness, limit: Duration) -> Option<String> {
    match tokio::time::timeout(limit, h.node.run()).await {
        Ok(r) => Some(format!("{r:?}")),
        Err(_) => None,
    }
}

/// cardano-node refuses to start on a snapshot for another network, in
/// either consensus mode (`Run.hs` L742-794 with `isStartup = True`):
/// `Node::run` returns the error before anything else starts.
#[test]
fn node_run_refuses_a_snapshot_for_another_network() {
    with_hang_guard("blp_run_wrong_magic", || async {
        let mut h = prepared(String::new()).await;
        let path = h.dir.path().join("peer-snapshot.json");
        std::fs::write(path, peer_snapshot(h.node.network_magic + 1)).unwrap();
        let out = run_for(&mut h, Duration::from_secs(20)).await;
        let out = out.expect("Node::run returns");
        assert!(out.starts_with("Err"), "{out}");
        assert!(out.contains("NetworkMagic"), "{out}");
    });
}

/// In Genesis mode an unreadable snapshot is fatal too.
#[test]
fn node_run_refuses_an_unreadable_snapshot_in_genesis_mode() {
    with_hang_guard("blp_run_unreadable", || async {
        let mut h = prepared("{ not json".to_string()).await;
        let out = run_for(&mut h, Duration::from_secs(20)).await;
        let out = out.expect("Node::run returns");
        assert!(out.starts_with("Err"), "{out}");
    });
}

/// The running node's own governor loop asks its own worker for big ledger
/// peers, which come from the startup-checked snapshot.
#[test]
fn the_running_governor_learns_big_ledger_peers_from_the_snapshot() {
    with_hang_guard("blp_run_governor", || async {
        let mut h = prepared(String::new()).await;
        let path = h.dir.path().join("peer-snapshot.json");
        std::fs::write(path, peer_snapshot(h.node.network_magic)).unwrap();
        let pm = h.node.peer_manager.clone();
        let wait = async {
            loop {
                if !pm.read().await.big_ledger_peers().is_empty() {
                    return;
                }
                tokio::time::sleep(POLL).await;
            }
        };
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = wait => {}
            () = tokio::time::sleep(Duration::from_secs(30)) => {
                panic!("no big ledger peer became known")
            }
        }
        let pm = pm.read().await;
        let relays: HashSet<SocketAddr> = snapshot_relays().into_iter().collect();
        assert!(
            pm.big_ledger_peers().iter().all(|a| relays.contains(a)),
            "every big ledger peer is a snapshot relay"
        );
    });
}

/// Run a Genesis relay with no peer snapshot and [`LEDGER_POOLS`] pools in its
/// ledger, which stays on the stored chain, `useLedgerAfterSlot` = `use_ledger_after`, until its
/// governor's first big-ledger-peer request has been answered. Returns the big
/// ledger peers it then knows.
async fn answered_by_the_running_worker(use_ledger_after: i64) -> HashSet<SocketAddr> {
    let mut h = prepared(String::new()).await;
    let topology = topology_with(closed_loopback_addr(), None, use_ledger_after)
        .replace(",\n  \"peerSnapshotFile\": \"peer-snapshot.json\"", "");
    assert!(!topology.contains("peerSnapshotFile"), "{topology}");
    std::fs::write(&h.node.topology_path, topology).unwrap();
    h.node.topology = Topology::load(&h.node.topology_path).unwrap();
    register_pools(&mut *h.node.ledger_state.write().await);
    let pm = h.node.peer_manager.clone();
    let wait = async {
        let mut requested = false;
        loop {
            {
                let pm = pm.read().await;
                // Not due: a request is in progress, or its answer set the time
                // of the next one. Due again: the answer was applied.
                let due = pm
                    .big_ledger_peer_request_due(Instant::now(), usize::MAX, true)
                    .is_some();
                requested |= !due;
                if !pm.big_ledger_peers().is_empty() || (requested && due) {
                    return pm.big_ledger_peers().clone();
                }
            }
            tokio::time::sleep(POLL).await;
        }
    };
    tokio::select! {
        biased;
        r = h.node.run() => panic!("Node::run returned: {r:?}"),
        known = wait => known,
        () = tokio::time::sleep(Duration::from_secs(60)) => {
            panic!("no big-ledger-peer request was answered")
        }
    }
}

/// `Node::run` builds its ledger-peers worker with the topology's
/// `useLedgerAfterSlot`: with ledger peers off, the pools of the ledger it
/// holds never become big ledger peers. With `Always` they do.
#[test]
fn node_run_gives_its_worker_the_topologys_use_ledger_peers() {
    with_hang_guard("blp_run_use_ledger_peers", || async {
        let relays: HashSet<SocketAddr> = ledger_relays().into_iter().collect();
        let always = answered_by_the_running_worker(0).await;
        assert!(!always.is_empty(), "control: the ledger is a source");
        assert!(always.is_subset(&relays), "{always:?}");
        assert_eq!(answered_by_the_running_worker(-1).await, HashSet::new());
    });
}

// ── A promotion and a forget in one tick ────────────────────────────────────

/// One governor tick in `Node::run`'s order, known big ledger peers above
/// the known target: the governor starts promoting cold big ledger peers,
/// then the big-ledger-peer step, given that tick's actions, forgets cold
/// ones down to the target. None of the peers being promoted is forgotten,
/// as `BigLedgerPeers.aboveTarget` never forgets one in
/// `inProgressPromoteCold` (L262-266), and the others are.
#[test]
fn a_big_ledger_peer_being_promoted_is_not_forgotten_in_the_same_tick() {
    with_hang_guard("blp_promote_forget", || async {
        let (h, m) = relay(USE_LEDGER_AFTER + 1000, USE_LEDGER_AFTER + 1000).await;
        m.tick(&h, Instant::now(), sync_target_known(&h)).await;
        let known = h.node.peer_manager.read().await.big_ledger_peers().len();
        assert!(
            known > 12,
            "control: more known than promoted plus target: {known}"
        );
        // Ten established big ledger peers wanted, nothing else.
        let mut governor = Governor::new(GovernorConfig {
            targets: PeerTargets {
                target_warm: 0,
                target_hot: 0,
                max_cold: 1000,
                target_warm_big_ledger: 10,
                target_hot_big_ledger: 0,
            },
            ..Default::default()
        });
        let now = Instant::now();
        let actions = m.governor_tick(&mut governor, &*h.node.peer_manager.read().await, now);
        let promoting: Vec<SocketAddr> = actions
            .iter()
            .filter_map(|a| match a {
                GovernorAction::PromoteToWarm(x) => Some(*x),
                _ => None,
            })
            .collect();
        assert!(!promoting.is_empty(), "control: the governor promotes");
        assert_eq!(promoting.len(), 10, "control: ten promoted");
        let roots = super::public_root_access_points(&h.node.topology);
        let _ = super::big_ledger_peer_step(
            &h.node.linked_tasks,
            &h.node.peer_manager,
            &m.worker,
            &h.node.ledger_seq,
            now,
            2,
            false,
            &HashSet::new(),
            &actions,
            roots,
        )
        .await;
        let pm = h.node.peer_manager.read().await;
        for a in &promoting {
            assert!(
                pm.big_ledger_peers().contains(a),
                "forgotten while promoted: {a}"
            );
            assert!(
                pm.inner.get_peer(a).is_some(),
                "forgotten while promoted: {a}"
            );
        }
        assert_eq!(
            pm.big_ledger_peers().len(),
            promoting.len(),
            "every other cold one was forgotten"
        );
    });
}

// ── The ordinary pass under the sync targets ────────────────────────────────

/// cardano-node's Genesis sync targets ask for no root peers
/// (`defaultSyncTargets`: `targetNumberOfRootPeers = 0`), so a syncing
/// Genesis node requests no ordinary ledger peer that could claim a big
/// pool's relay first. Under the deadline target it requests them, from the
/// source that the immutable tip decides.
#[test]
fn a_syncing_genesis_node_takes_no_ordinary_ledger_peers() {
    with_hang_guard("blp_sync_pass", || async {
        for (slot, relays) in [
            (USE_LEDGER_AFTER + 1000, snapshot_relays()),
            (SNAPSHOT_SLOT + 1000, ledger_relays()),
        ] {
            let (h, m) = relay(slot, slot).await;
            assert_eq!(h.node.config.sync_target_number_of_root_peers, 0);
            let t0 = Instant::now();
            m.sync_pass(&h, t0).await;
            assert!(ordinary(&h).await.is_empty());
            m.pass(&h, t0).await;
            let known = ordinary(&h).await;
            assert!(!known.is_empty());
            assert!(known.iter().all(|a| relays.contains(a)), "{known:?}");
            assert!(h
                .node
                .peer_manager
                .read()
                .await
                .big_ledger_peers()
                .is_empty());
        }
    });
}

/// The ordinary ledger peers the node knows.
async fn ordinary(h: &Harness) -> HashSet<SocketAddr> {
    let pm = h.node.peer_manager.read().await;
    pm.inner
        .known_peers()
        .filter(|(a, p)| {
            p.source == dugite_network::peer::manager::PeerSource::Ledger
                && !pm.big_ledger_peers().contains(*a)
        })
        .map(|(a, _)| *a)
        .collect()
}

/// `RootPeers.belowTarget`: the node asks for as many ledger peers as it lacks root
/// peers, big ledger peers counted, and stops at the target. An answer with nothing
/// new makes it wait longer each time.
#[test]
fn ordinary_ledger_peers_are_requested_up_to_the_root_peer_target() {
    with_hang_guard("root_peer_target", || async {
        let slot = SNAPSHOT_SLOT + 1000;
        let (h, m) = relay(slot, slot).await;
        let t0 = Instant::now();
        m.tick(&h, t0, 10).await;
        let big = h.node.peer_manager.read().await.big_ledger_peers().len();
        assert!((1..=10).contains(&big), "{big}");
        // The public root is a root peer too.
        let target = big + 1 + 20;
        let due = |now| {
            let pm = h.node.peer_manager.clone();
            async move { pm.read().await.public_root_request_due(now, target) }
        };
        assert_eq!(due(t0).await, Some(20));
        // Each request comes 5 s after the last one's answer.
        for round in 0..40 {
            m.pass_with(&h, t0 + Duration::from_secs(300 * round), target)
                .await;
            assert!(ordinary(&h).await.len() <= 20);
        }
        assert_eq!(ordinary(&h).await.len(), 20);
        let later = t0 + Duration::from_secs(300 * 100);
        assert_eq!(due(later).await, None, "at the target");

        // A target that the 60 pools cannot fill.
        for round in 100..200 {
            m.pass_with(&h, t0 + Duration::from_secs(300 * round), 1000)
                .await;
        }
        let pm = h.node.peer_manager.read().await;
        let last = t0 + Duration::from_secs(300 * 199);
        let at = |secs| pm.public_root_request_due(last + Duration::from_secs(secs), 1000);
        assert_eq!(at(255), None, "backed off: 2^8 s");
        assert!(at(290).is_some());
    });
}

// ── The targets in force ────────────────────────────────────────────────────

/// One rule picks the targets at boot, at a GSM edge and on a SIGHUP: the
/// configured sync targets while syncing (`getPeerSelectionTargets`:
/// `(GenesisMode, TooOld) -> syncTargets`), else the deadline targets as
/// last reloaded. A reload while syncing changes nothing until CaughtUp,
/// and CaughtUp applies the reloaded ones, not the startup ones.
#[test]
fn the_targets_in_force_follow_one_rule() {
    let cfg = crate::config::NodeConfig::default();
    let mut rt = crate::config_reload::RuntimeConfig::from_node_config(&cfg);
    rt.target_number_of_active_peers = 7;
    rt.target_number_of_established_peers = 11;
    rt.target_number_of_known_peers = 70;
    rt.target_number_of_active_big_ledger_peers = 3;
    rt.target_number_of_established_big_ledger_peers = 6;
    rt.target_number_of_known_big_ledger_peers = 9;
    let syncing = super::peer_selection_targets(true, &cfg, &rt);
    assert_eq!(
        (
            syncing.target_hot,
            syncing.target_warm,
            syncing.max_cold,
            syncing.target_hot_big_ledger,
            syncing.target_warm_big_ledger
        ),
        (
            cfg.sync_target_number_of_active_peers,
            cfg.sync_target_number_of_established_peers,
            cfg.sync_target_number_of_known_peers,
            cfg.sync_target_number_of_active_big_ledger_peers,
            cfg.sync_target_number_of_established_big_ledger_peers
        )
    );
    let deadline = super::peer_selection_targets(false, &cfg, &rt);
    assert_eq!(
        (
            deadline.target_hot,
            deadline.target_warm,
            deadline.max_cold,
            deadline.target_hot_big_ledger,
            deadline.target_warm_big_ledger
        ),
        (7, 11, 70, 3, 6)
    );
    assert_eq!(
        super::known_big_ledger_peer_target(true, &cfg, &rt),
        cfg.sync_target_number_of_known_big_ledger_peers
    );
    assert_eq!(super::known_big_ledger_peer_target(false, &cfg, &rt), 9);
}

/// The deadline targets in force are the role's (`defaultDeadlineTargets`:
/// known 100 for a block producer, 150 for a relay), through the same load
/// a SIGHUP reload makes; the sync targets do not depend on the role.
#[test]
fn the_deadline_targets_in_force_are_the_roles() {
    use crate::config::{NodeConfig, NodeRole};
    let doc = serde_json::json!({
        "ByronGenesisFile": "b.json", "ShelleyGenesisFile": "s.json",
        "AlonzoGenesisFile": "a.json", "ConwayGenesisFile": "c.json",
            "DijkstraGenesisFile": "d.json"
    });
    let known = |role, syncing| {
        let cfg = NodeConfig::from_document_for_role(doc.clone(), role).unwrap();
        let rt = crate::config_reload::RuntimeConfig::from_node_config(&cfg);
        super::peer_selection_targets(syncing, &cfg, &rt).max_cold
    };
    assert_eq!(known(NodeRole::BlockProducer, false), 100);
    assert_eq!(known(NodeRole::Relay, false), 150);
    assert_eq!(known(NodeRole::BlockProducer, true), 150);
    assert_eq!(known(NodeRole::Relay, true), 150);
}

// ── AllowNonPublicLedgerPeers through Node::run ─────────────────────────────

/// A tracing writer into a shared buffer.
#[derive(Clone, Default)]
struct LogBuf(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
    type Writer = LogBuf;
    fn make_writer(&'a self) -> LogBuf {
        self.clone()
    }
}

/// The start of the WARN `Node::run` logs when `AllowNonPublicLedgerPeers`
/// is on.
const ALLOW_NON_PUBLIC_WARN: &str = "AllowNonPublicLedgerPeers is on";

/// `Node::run`'s WARN-level log until it knows a big ledger peer, with
/// `AllowNonPublicLedgerPeers` set to `allow` (and a snapshot of private
/// relays when it is on, public ones when it is off, so that a big ledger
/// peer becoming known shows that `Node::run` passed the point where it
/// logs). The capture is a subscriber scoped to the test's runtime thread,
/// which polls `Node::run` (`block_on`); other tests' threads never write to
/// it. tracing caches per call site, for the whole process, whether it is
/// enabled, so the cache is rebuilt after the subscriber is installed:
/// another test in the same process may have reached this `warn!` with no
/// subscriber first.
fn node_run_warn_log(allow: bool, name: &'static str) -> String {
    let buf = LogBuf::default();
    let out = buf.clone();
    with_hang_guard(name, move || async move {
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf)
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();
        crate::test_log::keep_callsites_live();
        let _guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        let mut h = prepared(String::new()).await;
        let relays: Vec<SocketAddr> = if allow {
            (0..SNAPSHOT_POOLS)
                .map(|i| format!("10.7.0.{}:3001", 10 + i).parse().unwrap())
                .collect()
        } else {
            snapshot_relays()
        };
        std::fs::write(
            h.dir.path().join("peer-snapshot.json"),
            peer_snapshot_at(h.node.network_magic, SNAPSHOT_SLOT, &relays),
        )
        .unwrap();
        h.node.config.allow_non_public_ledger_peers = allow;
        let pm = h.node.peer_manager.clone();
        let wait = async {
            loop {
                if !pm.read().await.big_ledger_peers().is_empty() {
                    return;
                }
                tokio::time::sleep(POLL).await;
            }
        };
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = wait => {}
            () = tokio::time::sleep(Duration::from_secs(30)) => {
                panic!("no big ledger peer became known")
            }
        }
        assert_eq!(pm.read().await.allows_non_public_ledger_peers(), allow);
    });
    let log = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
    log
}

/// With `AllowNonPublicLedgerPeers: true`, `Node::run` logs one WARN that
/// the address check is off (a dugite-only key: cardano-node has no such
/// filter to turn off).
#[test]
fn node_run_warns_when_allow_non_public_ledger_peers_is_on() {
    let log = node_run_warn_log(true, "blp_run_warn_on");
    let lines: Vec<&str> = log
        .lines()
        .filter(|l| l.contains(ALLOW_NON_PUBLIC_WARN))
        .collect();
    assert_eq!(lines.len(), 1, "{log}");
    assert!(lines[0].contains("WARN"), "{log}");
    assert!(lines[0].contains("devnets only"), "{log}");
    assert!(
        !lines[0].contains('#'),
        "no issue number in the log text: {log}"
    );
}

/// With the flag off (the default), `Node::run` does not log that WARN.
#[test]
fn node_run_does_not_warn_when_allow_non_public_ledger_peers_is_off() {
    let log = node_run_warn_log(false, "blp_run_warn_off");
    assert!(!log.contains(ALLOW_NON_PUBLIC_WARN), "{log}");
}

/// A devnet whose pools register private relays: with
/// `AllowNonPublicLedgerPeers` the running node learns them as big ledger
/// peers (without it the address checks refuse them all; see
/// `big_ledger_peers_are_address_checked`).
#[test]
fn node_run_applies_allow_non_public_ledger_peers() {
    with_hang_guard("blp_run_private", || async {
        let mut h = prepared(String::new()).await;
        let private: Vec<SocketAddr> = (0..SNAPSHOT_POOLS)
            .map(|i| format!("10.7.0.{}:3001", 10 + i).parse().unwrap())
            .collect();
        let path = h.dir.path().join("peer-snapshot.json");
        std::fs::write(
            path,
            peer_snapshot_at(h.node.network_magic, SNAPSHOT_SLOT, &private),
        )
        .unwrap();
        h.node.config.allow_non_public_ledger_peers = true;
        let pm = h.node.peer_manager.clone();
        let wait = async {
            loop {
                if !pm.read().await.big_ledger_peers().is_empty() {
                    return;
                }
                tokio::time::sleep(POLL).await;
            }
        };
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = wait => {}
            () = tokio::time::sleep(Duration::from_secs(30)) => {
                panic!("no private big ledger peer became known")
            }
        }
        let pm = pm.read().await;
        assert!(pm.allows_non_public_ledger_peers());
        let relays: HashSet<SocketAddr> = private.into_iter().collect();
        assert!(pm.big_ledger_peers().iter().all(|a| relays.contains(a)));
    });
}

// ── The topology notices and the SIGHUP Genesis discard ────────────────

/// The INFO-and-above log of `Topology::log_notices` for a topology with a
/// `peerSnapshotFile` or not, `useLedgerAfterSlot` = `use_ledger_after`, forging
/// credentials or not, in Genesis mode or Praos mode.
fn topology_notices(
    use_ledger_after: i64,
    snapshot: bool,
    producer: bool,
    genesis: bool,
) -> String {
    let mut topology = topology_with(closed_loopback_addr(), None, use_ledger_after);
    if !snapshot {
        topology = topology.replace(",\n  \"peerSnapshotFile\": \"peer-snapshot.json\"", "");
        assert!(!topology.contains("peerSnapshotFile"), "{topology}");
    }
    notices_of(topology, producer, genesis, InitiatorAndResponder)
}

/// The INFO-and-above log of `Topology::log_notices` for this topology file.
fn notices_of(topology: String, producer: bool, genesis: bool, mode: DiffusionMode) -> String {
    let buf = LogBuf::default();
    let out = buf.clone();
    with_hang_guard("topology_notices", move || async move {
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf)
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish();
        crate::test_log::keep_callsites_live();
        let _guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("topology.json");
        std::fs::write(&path, topology).unwrap();
        let topology = Topology::load(&path).expect("a valid topology");
        topology.log_notices(genesis, producer, mode);
    });
    let log = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
    log
}

/// Each notice of `readTopologyFile` (cardano-node 11.2.4 `TopologyP2P.hs`), in every
/// case: ledger peers on or off, a `peerSnapshotFile` or none, both roles, both modes.
#[test]
fn the_topology_notices_are_cardano_nodes() {
    const PREFIX: &str = "Cardano.Node.Configuration.Topology.readTopologyFile: ";
    const LEDGER_PEERS_BP: &str = "Use of ledger peers is not recommended for BP operation";
    const DISABLED: &str = "Ledger peers and peer snapshot, although specified in the topology \
                            file, are disabled in line with recommended BP operation";
    const IGNORED_BP: &str =
        "Peer snapshot file specified but topology disables ledger peers - ignoring file. To \
         turn off this message remove peerSnapshotFile from the topology file.";
    const IGNORED_RELAY: &str =
        "Peer snapshot file specified but topology disables ledger peers - ignoring file. To \
         turn off this message enable the use of ledger peers or remove peerSnapshotFile from \
         the topology file.";
    const USE_BOTH: &str = "It is recommended to use ledger peers and peer snapshot file for \
                            relay operations in Genesis mode";
    const USE_SNAPSHOT: &str =
        "It is recommended to specify an up-to-date ledger peer snapshot file for relay \
         operations in Genesis mode when the use of ledger peers is enabled.";
    let on = USE_LEDGER_AFTER as i64;
    for (producer, genesis, ledger_peers, snapshot, expected) in [
        (false, false, on, false, vec![]),
        (false, false, on, true, vec![]),
        (false, false, -1, false, vec![]),
        (false, false, -1, true, vec![("WARN", IGNORED_RELAY)]),
        (false, true, on, false, vec![("WARN", USE_SNAPSHOT)]),
        (false, true, on, true, vec![]),
        (false, true, -1, false, vec![("WARN", USE_BOTH)]),
        (false, true, -1, true, vec![("WARN", USE_BOTH)]),
        (true, false, on, false, vec![("WARN", LEDGER_PEERS_BP)]),
        (true, false, on, true, vec![("WARN", LEDGER_PEERS_BP)]),
        (true, false, -1, false, vec![]),
        (
            true,
            false,
            -1,
            true,
            vec![("INFO", DISABLED), ("WARN", IGNORED_BP)],
        ),
        (true, true, on, false, vec![("WARN", LEDGER_PEERS_BP)]),
        (true, true, on, true, vec![("WARN", LEDGER_PEERS_BP)]),
        (true, true, -1, false, vec![]),
        (true, true, -1, true, vec![("INFO", DISABLED)]),
    ] {
        let log = topology_notices(ledger_peers, snapshot, producer, genesis);
        let lines: Vec<&str> = log.lines().filter(|l| l.contains(PREFIX)).collect();
        let context = format!(
            "producer={producer} genesis={genesis} useLedgerAfterSlot={ledger_peers} \
             snapshot={snapshot}: {log}"
        );
        assert_eq!(lines.len(), expected.len(), "{context}");
        for (line, (level, notice)) in lines.iter().zip(expected) {
            assert!(line.contains(&format!(" {level} ")), "{context}");
            assert!(line.ends_with(&format!("{PREFIX}{notice}")), "{context}");
        }
    }
}

/// A block producer with `bootstrapPeers` is told which of its local roots it will not
/// connect to while its chain is too old: those that are not `trustable`. Nobody else is.
#[test]
fn a_producer_is_told_which_relays_it_drops_when_it_is_behind() {
    const WARNING: &str = "This block producer will not connect to these local roots";
    let point = |host: &str| serde_json::json!([ { "address": host, "port": 3001 } ]);
    let group = |hosts: serde_json::Value, trustable: bool| {
        serde_json::json!({
            "accessPoints": hosts, "advertise": false, "trustable": trustable, "valency": 1
        })
    };
    let topology = |bootstrap: serde_json::Value, trustable: bool| {
        serde_json::json!({
            "bootstrapPeers": bootstrap,
            "localRoots": [
                group(point("relay.example"), trustable),
                group(point("trusted.example"), true),
                group(serde_json::json!([]), false),
            ],
            "publicRoots": [],
            "useLedgerAfterSlot": -1
        })
        .to_string()
    };
    let (some, none) = (point("bootstrap.example"), serde_json::Value::Null);
    let empty = serde_json::json!([]);
    for (bootstrap, trustable, producer, genesis, warned) in [
        (&some, false, true, false, true),
        (&empty, false, true, false, true),
        (&some, true, true, false, false),
        (&none, false, true, false, false),
        (&some, false, false, false, false),
        (&some, false, true, true, false),
    ] {
        let log = notices_of(
            topology(bootstrap.clone(), trustable),
            producer,
            genesis,
            InitiatorAndResponder,
        );
        let lines: Vec<&str> = log.lines().filter(|l| l.contains(WARNING)).collect();
        assert_eq!(lines.len(), usize::from(warned), "{log}");
        for line in lines {
            assert!(line.contains(" WARN "), "{line}");
            assert!(line.contains("relay.example:3001"), "{line}");
            assert!(!line.contains("trusted.example"), "{line}");
        }
    }
}

/// A block producer that opens only one-way connections to its relays is told that they
/// have to dial it. One group of the other kind is enough for no warning, and groups
/// without peers do not count. With the global setting the node does not listen, and this
/// advice would be wrong.
#[test]
fn a_producer_is_told_when_its_relays_have_to_dial_it() {
    const WARNING: &str = "relays get its blocks only if they can dial it";
    let group = |mode: Option<&str>, has_peers: bool| {
        let host = serde_json::json!({ "address": "relay.example", "port": 3001 });
        let mut group = serde_json::json!({
            "accessPoints": if has_peers { vec![host] } else { vec![] },
            "advertise": false, "trustable": true, "valency": 1
        });
        if let Some(mode) = mode {
            group["diffusionMode"] = mode.into();
        }
        group
    };
    let (one_way, both) = (Some("InitiatorOnly"), Some("InitiatorAndResponder"));
    for (groups, producer, warned) in [
        (vec![group(one_way, true)], true, true),
        (vec![group(one_way, true), group(one_way, true)], true, true),
        (vec![group(one_way, true), group(None, false)], true, true),
        (vec![group(one_way, true), group(None, true)], true, false),
        (vec![group(one_way, true), group(both, true)], true, false),
        (vec![group(one_way, false)], true, false),
        (vec![], true, false),
        (vec![group(one_way, true)], false, false),
    ] {
        let topology = serde_json::json!({
            "localRoots": groups, "publicRoots": [], "useLedgerAfterSlot": -1
        });
        let log = notices_of(topology.to_string(), producer, false, InitiatorAndResponder);
        let lines: Vec<&str> = log.lines().filter(|l| l.contains(WARNING)).collect();
        assert_eq!(lines.len(), usize::from(warned), "{topology}: {log}");
        assert!(lines.iter().all(|l| l.contains(" WARN ")), "{log}");
        let log = notices_of(topology.to_string(), producer, false, InitiatorOnly);
        assert!(!log.contains(WARNING), "{topology}: {log}");
    }
}

/// A Genesis relay reloads (SIGHUP) a topology that now names a bootstrap
/// peer: as at startup, cardano-node's `readTopologyFile` reverts it to
/// `DontUseBootstrapPeers` (cardano-node 11.2.4 `TopologyP2P.hs` L104-108;
/// the SIGHUP handler rereads the topology through it), so the bootstrap
/// peer is not added. A public root added in the same reload shows that the
/// reload ran.
#[test]
fn a_sighup_in_genesis_mode_discards_bootstrap_peers() {
    let _one = only_sighup_test();
    with_hang_guard("sighup_genesis_discard", || async {
        // Registered first, so a SIGHUP sent before `Node::run`'s own
        // handler listens does not end the test process.
        let mut own = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            .expect("a SIGHUP listener");
        let mut h = prepared(String::new()).await;
        std::fs::write(
            h.dir.path().join("peer-snapshot.json"),
            peer_snapshot(h.node.network_magic),
        )
        .unwrap();
        let bootstrap: SocketAddr = "198.18.7.1:3001".parse().unwrap();
        let new_root: SocketAddr = "198.18.7.2:3001".parse().unwrap();
        let reloaded = format!(
            r#"{{
  "bootstrapPeers": [ {{ "address": "{}", "port": {} }} ],
  "localRoots": [],
  "publicRoots": [ {{ "accessPoints": [ {{ "address": "{}", "port": {} }} ], "advertise": false }} ],
  "useLedgerAfterSlot": {USE_LEDGER_AFTER},
  "peerSnapshotFile": "peer-snapshot.json"
}}"#,
            bootstrap.ip(),
            bootstrap.port(),
            new_root.ip(),
            new_root.port()
        );
        let topology_path = h.node.topology_path.clone();
        let pm = h.node.peer_manager.clone();
        let drive = async {
            // `Node::run` installs its SIGHUP handler before its governor
            // learns a big ledger peer.
            loop {
                if !pm.read().await.big_ledger_peers().is_empty() {
                    break;
                }
                tokio::time::sleep(POLL).await;
            }
            std::fs::write(&topology_path, &reloaded).unwrap();
            loop {
                // SAFETY: kill(2) on this process with a signal that the
                // listener above handles.
                unsafe {
                    libc::kill(libc::getpid(), libc::SIGHUP);
                }
                let _ = own.recv().await;
                tokio::time::sleep(Duration::from_millis(200)).await;
                if pm.read().await.inner.get_peer(&new_root).is_some() {
                    return;
                }
            }
        };
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = drive => {}
            () = tokio::time::sleep(Duration::from_secs(60)) => {
                panic!("the topology reload never added the new public root")
            }
        }
        assert!(
            pm.read().await.inner.get_peer(&bootstrap).is_none(),
            "the reloaded bootstrap peer was added in Genesis mode"
        );
    });
}

/// A topology with one trustable local root, `useLedgerAfterSlot` and
/// `bootstrapPeers` as given and no snapshot, with `public_root` as its one
/// public root.
fn local_roots_topology(
    root: SocketAddr,
    public_root: SocketAddr,
    use_ledger_after: i64,
    bootstrap: &str,
) -> String {
    format!(
        r#"{{
  "bootstrapPeers": {bootstrap},
  "localRoots": [ {{ "accessPoints": [ {{ "address": "{}", "port": {} }} ], "advertise": false, "trustable": true, "hotValency": 1, "warmValency": 1 }} ],
  "publicRoots": [ {{ "accessPoints": [ {{ "address": "{}", "port": {} }} ], "advertise": false }} ],
  "useLedgerAfterSlot": {use_ledger_after}
}}"#,
        root.ip(),
        root.port(),
        public_root.ip(),
        public_root.port()
    )
}

/// The association mode follows a topology reload (SIGHUP), as cardano-node's
/// does: the reload writes `useLedgerVar` and `useBootstrapPeersVar`
/// (cardano-node 11.2.4 `Run.hs` L733-738) and the governor rereads them in
/// `readAssociationMode` on every loop (cardano-diffusion 1.4.1.0
/// `Governor/Types.hs` L150-159). A Praos node with peer sharing off and a
/// local-roots-only topology is `LocalRootsOnly`; reloaded with ledger
/// peers on it is `Unrestricted`; reloaded back, `LocalRootsOnly`; reloaded
/// with a bootstrap peer (Praos mode keeps it), `Unrestricted`. Each reload
/// adds a new public root, which shows that it ran.
#[test]
fn a_sighup_rederives_the_association_mode() {
    let _one = only_sighup_test();
    with_hang_guard("sighup_association_mode", || async {
        use super::networking::AssociationMode;
        // Registered first, so a SIGHUP sent before `Node::run`'s own
        // handler listens does not end the test process.
        let mut own = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            .expect("a SIGHUP listener");
        let mut h = Harness::new(PV).await;
        let (tip, _) = h.bootstrap(Era::Conway, PV).await;
        h.node.consensus_mode = "praos".into();
        h.node.config.peer_sharing = Some(false);
        let root = closed_loopback_addr();
        let path = h.dir.path().join("topology.json");
        std::fs::write(
            &path,
            local_roots_topology(root, closed_loopback_addr(), -1, "null"),
        )
        .unwrap();
        h.node.topology = Topology::load(&path).expect("a valid topology");
        h.node.topology_path = path.clone();
        let (clock, _) = counted_clock(&h, tip + 1, RUN_SLOTS).await;
        h.node.slot_clock_now_for_test = Some(clock);
        let pm = h.node.peer_manager.clone();
        let mut modes = Vec::new();
        let drive = async {
            loop {
                if !pm.read().await.local_root_groups().is_empty() {
                    break;
                }
                tokio::time::sleep(POLL).await;
            }
            modes.push(pm.read().await.association_mode());
            let bootstrap = r#"[ { "address": "198.18.8.100", "port": 3001 } ]"#;
            for (i, use_ledger_after, bootstrap) in [
                (1u8, USE_LEDGER_AFTER as i64, "null"),
                (2, -1, "null"),
                (3, -1, bootstrap),
            ] {
                let marker: SocketAddr = format!("198.18.8.{i}:3001").parse().unwrap();
                std::fs::write(
                    &path,
                    local_roots_topology(root, marker, use_ledger_after, bootstrap),
                )
                .unwrap();
                loop {
                    // SAFETY: kill(2) on this process with a signal that the
                    // listener above handles.
                    unsafe {
                        libc::kill(libc::getpid(), libc::SIGHUP);
                    }
                    let _ = own.recv().await;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    if pm.read().await.inner.get_peer(&marker).is_some() {
                        break;
                    }
                }
                modes.push(pm.read().await.association_mode());
            }
        };
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = drive => {}
            () = tokio::time::sleep(Duration::from_secs(60)) => {
                panic!("a topology reload did not run")
            }
        }
        assert_eq!(
            modes,
            vec![
                AssociationMode::LocalRootsOnly,
                AssociationMode::Unrestricted,
                AssociationMode::LocalRootsOnly,
                AssociationMode::Unrestricted
            ]
        );
    });
}

/// A Genesis relay whose topology turns ledger peers off
/// (`useLedgerAfterSlot` -1) but names a `peerSnapshotFile` learns no big
/// ledger peer, through the worker exactly as `Node::run` builds it, over
/// many discovery rounds with the immutable tip before the snapshot's slot.
/// cardano-node: `updateLedgerPeerSnapshot` gives `DontUseLedgerPeers ->
/// empty` (`Run.hs` L762-765) and the ledger-peers thread returns empty maps
/// (ouroboros-network `LedgerPeers.hs` L279-282). This is what keeps a
/// `LocalRootsOnly` node's HAA sound while its established view leaves big
/// ledger peers out: without ledger peers it has none.
#[test]
fn ledger_peers_off_learns_no_big_ledger_peer_from_the_snapshot() {
    with_hang_guard("ledger_peers_off_snapshot", || async {
        let h = running_relay(
            USE_LEDGER_AFTER + 1000,
            USE_LEDGER_AFTER + 1000,
            |public_root| topology_with(public_root, None, -1),
        )
        .await;
        assert!(h.node.topology.peer_snapshot_file.is_some());
        let use_ledger_peers = crate::ledger_peers::UseLedgerPeers::from_topology(
            h.node.topology.use_ledger_after_slot,
        );
        assert!(!use_ledger_peers.is_enabled());
        let snapshot = h
            .node
            .checked_peer_snapshot()
            .expect("the startup checks pass");
        let m = Machinery::with_worker(
            use_ledger_peers,
            snapshot,
            Arc::new(dugite_network::peer::discovery::NoopDnsResolver),
        );
        let t0 = Instant::now();
        for round in 0..20u64 {
            m.discover(
                &h,
                t0 + Duration::from_secs(300 * round),
                sync_target_known(&h),
            )
            .await;
        }
        assert_eq!(m.source_big_pools(&h).await, 0, "big pools in the source");
        let pm = h.node.peer_manager.read().await;
        assert!(
            pm.big_ledger_peers().is_empty(),
            "big ledger peers learned: {:?}",
            pm.big_ledger_peers()
        );
        let known: Vec<_> = snapshot_relays()
            .into_iter()
            .filter(|a| pm.inner.get_peer(a).is_some())
            .collect();
        assert!(known.is_empty(), "snapshot relays known: {known:?}");
    });
}
