//! Big ledger peers through the node's real machinery: a node started by
//! `Node::run` (its startup snapshot checks, its peer manager), its ordinary
//! ledger-peer pass and the governor's big-ledger-peer step against the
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

use std::collections::HashSet;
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

use super::empty_topology_tests::{counted_clock, with_hang_guard};
use super::era_tag_tests::Harness;
use super::networking::{ConnectionDirection, NodePeerManager};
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
/// A tip age past 36 h (`syncing_startup_threshold_secs`, cardano-node's
/// `maxCaughtUpAge`): the restart is too old to be caught up.
const OLD_TIP_AGE_SECS: u64 = 200_000;
/// The governor's tick (`Node::run`).
const TICK: Duration = Duration::from_secs(2);
/// The ledger-peer pass runs every 300 s (`Node::run`), first at 300 s.
const PASS_TICKS: usize = 150;
/// Two passes.
const GOVERNOR_TICKS: usize = 2 * PASS_TICKS + 20;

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
    let pools: Vec<String> = snapshot_relays()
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
        r#"{{ "NetworkMagic": {magic}, "NodeToClientVersion": 23, "Point": {{ "blockPointHash": "7021b0be095d2f652a3cc45c655059bf1b9ef5d5e6717dbb168d1f42d7dd3f9b", "blockPointSlot": {SNAPSHOT_SLOT} }}, "bigLedgerPools": [ {} ] }}"#,
        pools.join(", ")
    )
}

/// A Genesis relay's topology: 11.2.4's mainnet `useLedgerAfterSlot` and a
/// peer snapshot; no local roots and no bootstrap peers (no trusted-only
/// clamp); one public root, unreachable, through which registration is
/// observed.
fn topology(public_root: SocketAddr) -> String {
    format!(
        r#"{{
  "bootstrapPeers": null,
  "localRoots": [],
  "publicRoots": [ {{ "accessPoints": [ {{ "address": "{}", "port": {} }} ], "advertise": false }} ],
  "useLedgerAfterSlot": {USE_LEDGER_AFTER},
  "peerSnapshotFile": "peer-snapshot.json"
}}"#,
        public_root.ip(),
        public_root.port()
    )
}

// ── The machinery under test ─────────────────────────────────────────────────

/// The node's ledger-peer machinery: the ledger-peers worker `Node::run`
/// builds (from the snapshot its startup checks accepted), the ordinary
/// ledger-peer pass and the governor's big-ledger-peer step.
struct Machinery {
    worker: Arc<tokio::sync::Mutex<crate::ledger_peers::LedgerPeersWorker>>,
}

impl Machinery {
    fn new(h: &Harness) -> Self {
        use rand::SeedableRng;
        let snapshot = h
            .node
            .checked_peer_snapshot()
            .expect("the startup checks pass");
        assert!(snapshot.is_some(), "the snapshot is in use");
        Self {
            worker: Arc::new(tokio::sync::Mutex::new(
                crate::ledger_peers::LedgerPeersWorker::new(
                    crate::ledger_peers::UseLedgerPeers::from_topology(
                        h.node.topology.use_ledger_after_slot,
                    ),
                    snapshot,
                    Arc::new(dugite_network::peer::discovery::NoopDnsResolver),
                    crate::ledger_peers::DnsLimits::default(),
                    rand::rngs::StdRng::seed_from_u64(1847),
                ),
            )),
        }
    }

    /// One discovery round at `now`: the 300 s pass, then one governor tick.
    async fn discover(&self, h: &Harness, now: Instant, target_known: usize) {
        self.pass(h).await;
        self.tick(h, now, target_known).await;
    }

    /// The 300 s ledger-peer pass.
    async fn pass(&self, h: &Harness) {
        super::ledger_peer_discovery_pass(
            &h.node.ledger_state,
            &h.node.topology,
            &h.node.peer_manager,
        )
        .await;
    }

    /// The governor tick's big-ledger-peer step (its request awaited).
    async fn tick(&self, h: &Harness, now: Instant, target_known: usize) {
        if let Some(task) = super::big_ledger_peer_step(
            &h.node.peer_manager,
            &self.worker,
            &h.node.ledger_seq,
            now,
            target_known,
            true,
            &HashSet::new(),
        )
        .await
        {
            task.await.expect("the request task");
        }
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
    let m = Machinery::new(&h);
    (h, m)
}

/// Register [`LEDGER_POOLS`] equal-stake pools, and put the immutable tip
/// (the LedgerSeq anchor) at `immutable_slot` and the volatile tip at
/// `volatile_slot`.
async fn set_ledger(h: &Harness, immutable_slot: u64, volatile_slot: u64) {
    let mut ls = h.node.ledger_state.write().await;
    let mut set = StakeSnapshot::empty(ls.epoch);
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
            },
        );
        set.pool_stake.insert(id, Lovelace(1_000_000_000_000));
    }
    ls.epochs.snapshots.set = Some(set);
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

fn governor_tick(governor: &mut Governor, pm: &NodePeerManager) -> Vec<GovernorAction> {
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
    governor.compute_actions_with_blp(
        &pm.inner,
        &local_root_targets,
        &big_ledger,
        &HashSet::new(),
        None,
        &HashSet::new(),
    )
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
/// `useLedgerAfterSlot`. Tick by tick (2 s): the governor's big-ledger-peer
/// step, the ledger-peer pass every 300 s, the real governor with the sync
/// targets, connects that succeed for big ledger peers, the GSM. The relay reaches five hot big ledger peers and leaves
/// PreSyncing; once the HAA holds it never drops, and the GSM never goes back.
#[test]
fn a_restart_too_old_to_be_caught_up_reaches_five_hot_big_ledger_peers_and_leaves_presyncing() {
    with_hang_guard("blp_restart", || async {
        let (h, m) = relay(USE_LEDGER_AFTER + 1000, USE_LEDGER_AFTER + 1000).await;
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

        let mut governor = syncing_governor(&h.node.config);
        let target = sync_target_known(&h);
        let t0 = Instant::now();
        let mut trace = Vec::new();
        let mut haa_held = false;
        let mut left_presyncing = false;
        for tick in 0..GOVERNOR_TICKS {
            if tick > 0 && tick % PASS_TICKS == 0 {
                m.pass(&h).await;
            }
            m.tick(&h, t0 + TICK * tick as u32, target).await;
            let mut pm = h.node.peer_manager.write().await;
            let big_ledger = pm.big_ledger_peers().clone();
            for action in governor_tick(&mut governor, &pm) {
                match action {
                    GovernorAction::PromoteToWarm(a) => {
                        governor.promotion_cold_completed(&a);
                        if big_ledger.contains(&a) {
                            pm.peer_connected(&a, ConnectionDirection::Outbound);
                        } else {
                            pm.peer_failed(&a);
                        }
                    }
                    GovernorAction::PromoteToHot(a) => {
                        pm.inner.promote_to_hot(&a);
                        governor.promotion_warm_completed(&a);
                    }
                    GovernorAction::DemoteToWarm(a) => {
                        pm.inner.demote_to_warm(&a);
                    }
                    GovernorAction::DemoteToCold(a) => pm.peer_disconnected(&a),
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
        assert!(
            left_presyncing,
            "the GSM left PreSyncing\n{}",
            trace.join("\n")
        );
    });
}
