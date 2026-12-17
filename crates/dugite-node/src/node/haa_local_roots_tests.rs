//! The Honest Availability Assumption and the sync-time clamp on nodes whose
//! peers `Node::run` registered from their topology, against cardano-node
//! 11.2.4:
//!
//! - A node `readAssociationMode` classifies `LocalRootsOnly` (no ledger
//!   peers, peer sharing off, no bootstrap peers: the local-devnet block
//!   producer) satisfies the HAA while every outbound established peer is a
//!   trustable local root, vacuously with none (cardano-diffusion 1.4.1.0
//!   `Cardano/Network/PeerSelection/Governor/Types.hs` L85-92), so its GSM
//!   leaves PreSyncing and reaches CaughtUp.
//! - A Genesis relay with local roots and no bootstrap peers is not clamped
//!   to trusted peers (`requiresBootstrapPeers`, Bootstrap.hs L44-46), so it
//!   reaches the big-ledger-peer quorum its HAA needs.
//! - In Genesis mode `bootstrapPeers` is discarded (`readTopologyFile`,
//!   TopologyP2P.hs L104-108).
//!
//! Every test registers its peers through the real `Node::run` (the topology
//! file loaded by `Topology::load`, then `run` up to the point where its peer
//! manager holds every local-root group), and then reads that live peer
//! manager. The HAA is the real `NodePeerManager::haa_satisfied`, the GSM
//! input the SyncStatus emitter's `gsm_active_blp_signal`, the GSM the real
//! `GenesisStateMachine`, the clamp the real `Node::compute_sync_trusted_restriction`
//! and the peer selection the real `Governor`. Every wait is bounded by a
//! count (slots, evaluations, governor ticks); real time only bounds a hang.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use dugite_network::peer::governor::{
    Governor, GovernorAction, GovernorConfig, LocalRootGroupTarget, PeerTargets,
};
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use super::empty_topology_tests::{counted_clock, with_hang_guard};
use super::era_tag_tests::Harness;
use super::networking::{AssociationMode, ConnectionDirection, NodePeerManager};
use crate::genesis_peer_state::{FragAnchor, FragEntry, PeerStateRegistry};
use crate::gsm::{GenesisStateMachine, GenesisSyncState, GsmConfig};
use crate::topology::{Topology, UseLedgerPeers};

const PV: u64 = 10;

const MIN_BLP: usize = 5;

/// GSM evaluations each case gets (counted, not timed).
const EVALUATIONS: usize = 50;

/// Slots the counted slot clock hands `Node::run` before it stands still.
const RUN_SLOTS: u64 = 50;

/// Governor ticks the Genesis relay gets to reach CaughtUp.
const GOVERNOR_TICKS: usize = 40;

/// Big-ledger peers the relay knows (from a peer snapshot or the ledger).
const KNOWN_BLPS: usize = 40;

/// How often the observer looks at the node. A polling cadence, not a bound.
const POLL: Duration = Duration::from_millis(5);

/// The chain-sync peer the GSM's registry holds: idle, nothing better than our
/// tip (the GSM's Syncing -> CaughtUp condition).
const SYNCED_PEER: &str = "198.51.100.1:3001";

/// A `bootstrapPeers` entry: TEST-NET-1 (RFC 5737), never reachable.
const BOOTSTRAP_PEER: &str = "192.0.2.1:3001";

/// A loopback address nothing listens on, so a dial to it fails at once.
fn closed_loopback_addr() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local addr");
    drop(listener);
    addr
}

/// `testnet/local-devnet/config/templates/dugite-bp.topology.tmpl.json`, the
/// relay's address aside: one trustable local root (the relay),
/// `useLedgerAfterSlot: -1`, and `bootstrapPeers` as given (`null` there).
fn bp_topology(relay: SocketAddr, bootstrap_peers: &str) -> String {
    format!(
        r#"{{
  "bootstrapPeers": {bootstrap_peers},
  "localRoots": [
    {{
      "accessPoints": [
        {{ "address": "{ip}", "port": {port} }}
      ],
      "advertise": false,
      "trustable": true,
      "valency": 1
    }}
  ],
  "publicRoots": [],
  "useLedgerAfterSlot": -1
}}"#,
        ip = relay.ip(),
        port = relay.port()
    )
}

/// `bootstrapPeers` naming [`BOOTSTRAP_PEER`].
fn one_bootstrap_peer() -> String {
    let a: SocketAddr = BOOTSTRAP_PEER.parse().unwrap();
    format!(r#"[{{ "address": "{}", "port": {} }}]"#, a.ip(), a.port())
}

/// A cardano-node `peerSnapshotFile` (`bigLedgerPools`) with [`KNOWN_BLPS`]
/// pools of one relay each, at `198.18.0.10:3001` onwards: RFC 2544
/// benchmarking addresses, not routed on the internet, which (unlike the
/// RFC 5737 documentation ranges) the ledger-peer filter accepts.
fn peer_snapshot() -> String {
    let pools: Vec<String> = (0..KNOWN_BLPS)
        .map(|i| {
            format!(
                r#"{{ "accumulatedStake": 0.01, "relativeStake": 0.01, "relays": [ {{ "address": "198.18.0.{}", "port": 3001 }} ] }}"#,
                10 + i
            )
        })
        .collect();
    format!(r#"{{ "bigLedgerPools": [ {} ] }}"#, pools.join(", "))
}

/// How a node is configured for [`run_until_registered`].
struct Setup {
    topology: String,
    /// Block-producer credentials (forging enabled).
    producer: bool,
    /// The `PeerSharing` config key (`None` = unset: the node-type default).
    peer_sharing: Option<bool>,
    genesis: bool,
    /// A `peerSnapshotFile` to write next to the topology, as
    /// `peer-snapshot.json` (the topology must name it).
    peer_snapshot: Option<String>,
}

/// Start the real `Node::run` with `setup` and stop it once its peer manager
/// holds every local-root group of the topology: by then `run` has registered
/// the topology's peers (config peers, bootstrap peers, local-root groups and
/// the peer snapshot's big-ledger peers) as it does in production. Returns the harness, whose `node.peer_manager` is
/// the peer manager `run` built.
async fn run_until_registered(setup: Setup) -> Harness {
    let mut h = Harness::new(PV).await;
    let (tip, _) = h.bootstrap(Era::Conway, PV).await;
    if setup.producer {
        h.enable_forging().await;
        h.node.has_forging_credentials = true;
    }
    h.node.config.peer_sharing = setup.peer_sharing;
    h.node.consensus_mode = if setup.genesis { "genesis" } else { "praos" }.into();
    let path = h.dir.path().join("topology.json");
    std::fs::write(&path, &setup.topology).expect("write topology");
    if let Some(snapshot) = &setup.peer_snapshot {
        std::fs::write(h.dir.path().join("peer-snapshot.json"), snapshot).expect("write snapshot");
    }
    h.node.topology = Topology::load(&path).expect("a valid topology");
    h.node.topology_path = path;
    let groups = h.node.topology.local_roots.len();
    // With ledger peers on, `run` also loads the snapshot's big-ledger peers.
    let ledger_peers = h.node.topology.use_ledger_peers() == UseLedgerPeers::UseLedgerPeers;
    let snapshot_blps = if setup.peer_snapshot.is_some() && ledger_peers {
        KNOWN_BLPS
    } else {
        0
    };
    assert!(
        groups > 0,
        "registration is observed through the local roots"
    );
    let (clock, _) = counted_clock(&h, tip + 1, RUN_SLOTS).await;
    h.node.slot_clock_now_for_test = Some(clock);

    let pm = h.node.peer_manager.clone();
    let registered = async {
        loop {
            let pm = pm.read().await;
            if pm.local_root_groups().len() >= groups
                && pm.big_ledger_peers().len() >= snapshot_blps
            {
                return;
            }
            drop(pm);
            tokio::time::sleep(POLL).await;
        }
    };
    tokio::select! {
        biased;
        r = h.node.run() => panic!("Node::run returned before registering its peers: {r:?}"),
        () = registered => {}
    }
    h
}

/// The single address of local-root group `group`.
fn local_root(pm: &NodePeerManager, group: usize) -> SocketAddr {
    let addrs = &pm.local_root_groups()[group].addrs;
    assert_eq!(addrs.len(), 1);
    addrs[0]
}

/// A real GSM, starting in PreSyncing (no marker, an old tip: Haskell
/// `initializationGsmState`), whose one chain-sync peer is idle with nothing
/// better than our tip.
struct Gsm {
    gsm: GenesisStateMachine,
    _registry: Arc<PeerStateRegistry>,
    _dir: tempfile::TempDir,
}

impl Gsm {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let registry = PeerStateRegistry::new();
        let config = GsmConfig {
            min_active_blp: MIN_BLP,
            min_caught_up_dwell_secs: 0,
            anti_thundering_herd_max_secs: 0,
            marker_path: dir.path().join("caught_up.marker"),
            ..Default::default()
        };
        let gsm = GenesisStateMachine::new(config, true, registry.clone(), Some(200_000));
        assert_eq!(gsm.state(), GenesisSyncState::PreSyncing);
        let st = registry.register(SYNCED_PEER.parse().unwrap(), FragAnchor::Origin);
        st.on_roll_forward(FragEntry {
            slot: 10,
            hash: [1; 32],
            block_no: 1,
        });
        st.on_await_reply();
        Self {
            gsm,
            _registry: registry,
            _dir: dir,
        }
    }

    /// One evaluation on the SyncStatus the emitter sends for `pm`.
    fn step(&mut self, pm: &NodePeerManager) -> GenesisSyncState {
        self.gsm
            .evaluate(pm.gsm_active_blp_signal(MIN_BLP), 3, 200_000);
        self.gsm.state()
    }
}

/// Evaluate a fresh GSM on `pm` up to [`EVALUATIONS`] times or until it
/// reaches CaughtUp. Returns the state after each evaluation.
fn drive_gsm(pm: &NodePeerManager) -> Vec<GenesisSyncState> {
    let mut gsm = Gsm::new();
    let mut states = Vec::new();
    for _ in 0..EVALUATIONS {
        states.push(gsm.step(pm));
        if states.last() == Some(&GenesisSyncState::CaughtUp) {
            break;
        }
    }
    states
}

const REACHES_CAUGHT_UP: [GenesisSyncState; 2] =
    [GenesisSyncState::Syncing, GenesisSyncState::CaughtUp];

fn stays_presyncing(states: &[GenesisSyncState]) -> bool {
    states.len() == EVALUATIONS && states.iter().all(|s| *s == GenesisSyncState::PreSyncing)
}

#[derive(Clone, Copy, Debug)]
enum Relay {
    /// Not established (nothing listens at its address).
    Absent,
    /// Established outbound, warm.
    Warm,
    /// Established outbound, hot.
    Hot,
}

/// What the devnet producer's HAA and GSM do with its relay in `relay`:
/// `Node::run` registers the producer (devnet topology, producer credentials,
/// PeerSharing unset, Genesis mode), then the relay's connection is set and
/// the HAA and a fresh GSM are evaluated, all under one peer-manager lock.
async fn producer_with_relay(relay: Relay) -> (AssociationMode, bool, Vec<GenesisSyncState>) {
    let h = run_until_registered(Setup {
        topology: bp_topology(closed_loopback_addr(), "null"),
        producer: true,
        peer_sharing: None,
        genesis: true,
        peer_snapshot: None,
    })
    .await;
    let mut pm = h.node.peer_manager.write().await;
    let root = local_root(&pm, 0);
    match relay {
        Relay::Absent => {}
        Relay::Warm => pm.peer_connected(&root, ConnectionDirection::Outbound),
        Relay::Hot => {
            pm.peer_connected(&root, ConnectionDirection::Outbound);
            pm.inner.promote_to_hot(&root);
        }
    }
    let (warm, hot) = (pm.warm_peer_count(), pm.hot_peer_count());
    let expected = match relay {
        Relay::Absent => (0, 0),
        Relay::Warm => (1, 0),
        Relay::Hot => (0, 1),
    };
    assert_eq!((warm, hot), expected, "{relay:?}: (warm, hot) peers");
    (
        pm.association_mode(),
        pm.haa_satisfied(MIN_BLP),
        drive_gsm(&pm),
    )
}

/// The devnet producer with its relay NOT established: `LocalRootsOnly`, no
/// established peer, so the HAA holds vacuously and the GSM reaches CaughtUp,
/// as cardano-node's does. Before the fix `Node::run` registered the
/// trustable relay as a bootstrap peer, so the HAA took the bootstrap branch
/// and needed an ACTIVE bootstrap peer: false, and the producer stayed in
/// PreSyncing.
#[test]
fn node_run_producer_with_its_relay_absent_reaches_caught_up() {
    with_hang_guard("producer_relay_absent", || async {
        let (mode, haa, states) = producer_with_relay(Relay::Absent).await;
        assert_eq!(mode, AssociationMode::LocalRootsOnly);
        assert!(haa, "LocalRootsOnly with no established peer is trusted");
        assert_eq!(states, REACHES_CAUGHT_UP);
    });
}

/// The devnet producer with its relay established WARM: the relay is a
/// trustable local root, so the HAA holds and the GSM reaches CaughtUp.
/// Before the fix: the bootstrap branch, no ACTIVE bootstrap peer, false.
#[test]
fn node_run_producer_with_its_relay_warm_reaches_caught_up() {
    with_hang_guard("producer_relay_warm", || async {
        let (mode, haa, states) = producer_with_relay(Relay::Warm).await;
        assert_eq!(mode, AssociationMode::LocalRootsOnly);
        assert!(haa, "a warm trustable local root is trusted");
        assert_eq!(states, REACHES_CAUGHT_UP);
    });
}

/// The devnet producer with its relay HOT: the HAA holds and the GSM reaches
/// CaughtUp. UNCHANGED by the fix: before it, the relay was registered as a
/// bootstrap peer and, hot, was the active bootstrap peer that branch needs.
#[test]
fn node_run_producer_with_its_relay_hot_reaches_caught_up() {
    with_hang_guard("producer_relay_hot", || async {
        let (mode, haa, states) = producer_with_relay(Relay::Hot).await;
        assert_eq!(mode, AssociationMode::LocalRootsOnly);
        assert!(haa);
        assert_eq!(states, REACHES_CAUGHT_UP);
    });
}

/// The devnet producer with its relay hot, `Node::run`-registered with
/// `peer_sharing` and `topology`: the association mode and whether the GSM
/// stays in PreSyncing; `extra` may add connections first.
async fn producer_case(
    topology: String,
    producer: bool,
    peer_sharing: Option<bool>,
    extra: impl FnOnce(&mut NodePeerManager),
) -> (AssociationMode, bool, Vec<GenesisSyncState>) {
    let h = run_until_registered(Setup {
        topology,
        producer,
        peer_sharing,
        genesis: true,
        peer_snapshot: None,
    })
    .await;
    let mut pm = h.node.peer_manager.write().await;
    let root = local_root(&pm, 0);
    pm.peer_connected(&root, ConnectionDirection::Outbound);
    pm.inner.promote_to_hot(&root);
    extra(&mut pm);
    (
        pm.association_mode(),
        pm.haa_satisfied(MIN_BLP),
        drive_gsm(&pm),
    )
}

/// The devnet topology on a RELAY (no credentials) is `Unrestricted`: a
/// relay's default PeerSharing is on (cardano-node 11.2.4 `POM.hs` L949-955:
/// `PeerSharingEnabled` unless a protocol file is given). In Genesis mode with
/// no bootstrap peers that is the big-ledger-peer branch, and with no
/// big-ledger peer the relay stays in PreSyncing. `PeerSharing: false` makes
/// it `LocalRootsOnly`; `PeerSharing: true` makes a PRODUCER `Unrestricted`.
#[test]
fn node_run_devnet_topology_follows_the_peer_sharing_setting() {
    with_hang_guard("peer_sharing_setting", || async {
        let topology = || bp_topology(closed_loopback_addr(), "null");
        let (mode, haa, states) = producer_case(topology(), false, None, |_| {}).await;
        assert_eq!(mode, AssociationMode::Unrestricted);
        assert!(!haa);
        assert!(stays_presyncing(&states), "{states:?}");

        let (mode, haa, states) = producer_case(topology(), false, Some(false), |_| {}).await;
        assert_eq!(mode, AssociationMode::LocalRootsOnly);
        assert!(haa);
        assert_eq!(states, REACHES_CAUGHT_UP);

        let (mode, haa, states) = producer_case(topology(), true, Some(true), |_| {}).await;
        assert_eq!(mode, AssociationMode::Unrestricted);
        assert!(!haa);
        assert!(stays_presyncing(&states), "{states:?}");
    });
}

/// Unchanged cases: a producer that is not `LocalRootsOnly`, or has an
/// established peer that is not a trustable local root, stays in PreSyncing.
/// An INBOUND peer does not count (Haskell assesses outbound established
/// peers only).
#[test]
fn node_run_producer_outside_local_roots_only_or_with_untrusted_peers_stays_presyncing() {
    with_hang_guard("producer_unchanged_cases", || async {
        let base = || bp_topology(closed_loopback_addr(), "null");

        // Ledger peers enabled: Unrestricted.
        let t = base().replace(r#""useLedgerAfterSlot": -1"#, r#""useLedgerAfterSlot": 0"#);
        let (mode, haa, states) = producer_case(t, true, None, |_| {}).await;
        assert_eq!(mode, AssociationMode::Unrestricted, "ledger peers");
        assert!(
            !haa && stays_presyncing(&states),
            "ledger peers: {states:?}"
        );

        // The local root is not trustable.
        let t = base().replace(r#""trustable": true"#, r#""trustable": false"#);
        let (mode, haa, states) = producer_case(t, true, None, |_| {}).await;
        assert_eq!(mode, AssociationMode::LocalRootsOnly, "non-trustable root");
        assert!(
            !haa && stays_presyncing(&states),
            "non-trustable root: {states:?}"
        );

        // An outbound connection to a peer that is not a local root.
        let other: SocketAddr = "203.0.113.7:3001".parse().unwrap();
        let (mode, haa, states) = producer_case(base(), true, None, |pm| {
            pm.peer_connected(&other, ConnectionDirection::Outbound);
            pm.inner.promote_to_hot(&other);
        })
        .await;
        assert_eq!(mode, AssociationMode::LocalRootsOnly, "outbound other");
        assert!(
            !haa && stays_presyncing(&states),
            "outbound other: {states:?}"
        );

        // An inbound peer: still CaughtUp.
        let downstream: SocketAddr = "127.0.0.1:3010".parse().unwrap();
        let (_, haa, states) = producer_case(base(), true, None, |pm| {
            pm.peer_connected(&downstream, ConnectionDirection::Inbound);
            pm.inner.promote_to_hot(&downstream);
        })
        .await;
        assert!(haa, "inbound peer");
        assert_eq!(states, REACHES_CAUGHT_UP);
    });
}

/// cardano-node discards `bootstrapPeers` in Genesis mode (TopologyP2P.hs
/// L104-108 `isGenesisCompatible GenesisMode UseBootstrapPeers{} = False`,
/// any list, the empty one included). `Node::run` does the same before it
/// reads the topology, so the producer with a `bootstrapPeers` list is still
/// `LocalRootsOnly` and reaches CaughtUp, and the bootstrap peer is never a
/// peer of the node.
#[test]
fn node_run_genesis_producer_discards_bootstrap_peers() {
    with_hang_guard("genesis_discards_bootstrap_peers", || async {
        for bootstrap_peers in [one_bootstrap_peer(), "[]".to_string()] {
            let h = run_until_registered(Setup {
                topology: bp_topology(closed_loopback_addr(), &bootstrap_peers),
                producer: true,
                peer_sharing: None,
                genesis: true,
                peer_snapshot: None,
            })
            .await;
            assert!(
                h.node.topology.bootstrap_peers.is_none(),
                "{bootstrap_peers}"
            );
            let mut pm = h.node.peer_manager.write().await;
            let boot: SocketAddr = BOOTSTRAP_PEER.parse().unwrap();
            assert!(!pm.trusted_peer_addrs().contains(&boot));
            assert!(!pm.connected_peer_addrs().contains(&boot));
            let root = local_root(&pm, 0);
            pm.peer_connected(&root, ConnectionDirection::Outbound);
            pm.inner.promote_to_hot(&root);
            assert_eq!(pm.association_mode(), AssociationMode::LocalRootsOnly);
            assert!(pm.haa_satisfied(MIN_BLP), "{bootstrap_peers}");
            assert_eq!(drive_gsm(&pm), REACHES_CAUGHT_UP, "{bootstrap_peers}");
        }
    });
}

/// `Node::run`'s registration, outside Genesis mode (where `bootstrapPeers`
/// is kept): only the `bootstrapPeers` entries are bootstrap peers, and each
/// local-root group carries its own `trustable` flag. The trusted set is
/// bootstrap peers ∪ trustable local roots; a hot trustable local root is NOT
/// an active bootstrap peer, so with the bootstrap peer unreachable the HAA's
/// bootstrap branch does not hold.
#[test]
fn node_run_registers_bootstrap_peers_and_trustable_groups() {
    with_hang_guard("registration_wiring", || async {
        let trustable_root = closed_loopback_addr();
        let plain_root = closed_loopback_addr();
        // The devnet topology with a bootstrap peer and a second,
        // non-trustable local-root group.
        let topology = bp_topology(trustable_root, &one_bootstrap_peer()).replace(
            "\n  ],\n  \"publicRoots\"",
            &format!(
                r#",
    {{
      "accessPoints": [ {{ "address": "{}", "port": {} }} ],
      "advertise": false,
      "trustable": false,
      "valency": 1
    }}
  ],
  "publicRoots""#,
                plain_root.ip(),
                plain_root.port()
            ),
        );
        let h = run_until_registered(Setup {
            topology,
            producer: true,
            peer_sharing: None,
            genesis: false,
            peer_snapshot: None,
        })
        .await;
        let mut pm = h.node.peer_manager.write().await;
        let groups: Vec<(String, Vec<SocketAddr>, bool)> = pm
            .local_root_groups()
            .iter()
            .map(|g| (g.name.clone(), g.addrs.clone(), g.trustable))
            .collect();
        assert_eq!(
            groups,
            vec![
                ("local-root-0".to_string(), vec![trustable_root], true),
                ("local-root-1".to_string(), vec![plain_root], false),
            ]
        );
        let boot: SocketAddr = BOOTSTRAP_PEER.parse().unwrap();
        assert_eq!(
            pm.trusted_peer_addrs(),
            HashSet::from([boot, trustable_root]),
            "bootstrap peers and trustable local roots"
        );
        assert_eq!(pm.association_mode(), AssociationMode::Unrestricted);
        pm.peer_connected(&trustable_root, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&trustable_root);
        assert!(
            !pm.haa_satisfied(MIN_BLP),
            "a hot trustable local root is not an active bootstrap peer"
        );
    });
}

/// The peer-selection governor `Node::run` builds from `cfg`, with the sync
/// targets it applies while the GSM is below CaughtUp (TooOld).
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

/// One governor evaluation on `pm`, with the inputs `Node::run`'s governor
/// tick passes it (local-root group targets, big-ledger peers, the
/// untrusted established set).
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
    let untrusted: HashSet<SocketAddr> = pm.untrusted_established_outbound().into_iter().collect();
    governor.compute_actions_with_blp(
        &pm.inner,
        &local_root_targets,
        &big_ledger,
        &HashSet::new(),
        None,
        &untrusted,
    )
}

/// The relays [`peer_snapshot`] lists.
fn snapshot_relays() -> Vec<SocketAddr> {
    (0..KNOWN_BLPS)
        .map(|i| format!("198.18.0.{}:3001", 10 + i).parse().unwrap())
        .collect()
}

/// Ledger peers off and a `peerSnapshotFile` set (the devnet producer's
/// topology plus a snapshot): as in cardano-node the snapshot is not read
/// (`updateLedgerPeerSnapshot`: `DontUseLedgerPeers -> empty`), so the node
/// has no big-ledger peer, never dials a snapshot relay, and an outbound
/// connection to one is an untrusted peer that keeps the `LocalRootsOnly`
/// HAA from holding. Before the fix dugite loaded the snapshot regardless;
/// the HAA leaves established big-ledger peers out of its view (Haskell
/// `viewEstablishedPeers`, correct only because Haskell then has none), so
/// a hot outbound snapshot relay was trusted: a trust bypass.
#[test]
fn node_run_without_ledger_peers_ignores_the_peer_snapshot() {
    with_hang_guard("no_ledger_peers_no_snapshot", || async {
        let topology = bp_topology(closed_loopback_addr(), "null").replace(
            r#""useLedgerAfterSlot": -1"#,
            r#""useLedgerAfterSlot": -1, "peerSnapshotFile": "peer-snapshot.json""#,
        );
        let h = run_until_registered(Setup {
            topology,
            producer: true,
            peer_sharing: None,
            genesis: true,
            peer_snapshot: Some(peer_snapshot()),
        })
        .await;
        let mut pm = h.node.peer_manager.write().await;
        assert_eq!(pm.association_mode(), AssociationMode::LocalRootsOnly);
        let root = local_root(&pm, 0);
        pm.peer_connected(&root, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&root);
        assert!(
            pm.haa_satisfied(MIN_BLP),
            "control: the trustable relay alone"
        );

        // An outbound connection to a snapshot relay is not trusted.
        let relays = snapshot_relays();
        pm.peer_connected(&relays[0], ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&relays[0]);
        assert!(
            !pm.haa_satisfied(MIN_BLP),
            "an outbound snapshot relay must not be trusted (big-ledger peers: {})",
            pm.big_ledger_peers().len()
        );
        assert!(stays_presyncing(&drive_gsm(&pm)));

        // Nothing was loaded, so no other snapshot relay is ever dialed (the
        // probed one is now a known peer of ours).
        assert!(pm.big_ledger_peers().is_empty(), "no big-ledger peer");
        let mut governor = syncing_governor(&h.node.config);
        for _ in 0..GOVERNOR_TICKS {
            for action in governor_tick(&mut governor, &pm) {
                if let GovernorAction::PromoteToWarm(a) | GovernorAction::PromoteToHot(a) = action {
                    assert!(
                        !relays[1..].contains(&a),
                        "the governor dialed snapshot relay {a}"
                    );
                }
            }
        }
    });
}

/// cardano-node 11.2.4's mainnet `useLedgerAfterSlot`
/// (`configuration/cardano/mainnet-topology.json` at tag 11.2.4).
const MAINNET_USE_LEDGER_AFTER_SLOT: u64 = 200_620_811;

/// The slot of cardano-node 11.2.4's mainnet peer snapshot
/// (`mainnet-peer-snapshot.json`, `Point.blockPointSlot`).
const MAINNET_SNAPSHOT_SLOT: u64 = 200_803_835;

/// The pools registered in the ledger for the discovery-pass tests: one
/// relay each at 198.18.1.x, equal stake, so 55 of them are big-ledger
/// pools (`accumulateBigLedgerStake`).
const LEDGER_POOLS: usize = 60;

/// A peer snapshot shaped like 11.2.4's mainnet one (its `Point` and network
/// magic), with [`KNOWN_BLPS`] synthetic pools at the [`snapshot_relays`].
fn mainnet_shaped_peer_snapshot() -> String {
    let pools: Vec<String> = (0..KNOWN_BLPS)
        .map(|i| {
            format!(
                r#"{{ "accumulatedStake": {acc}, "relativeStake": 0.0225, "relays": [ {{ "address": "198.18.0.{}", "port": 3001 }} ] }}"#,
                10 + i,
                acc = 0.0225 * (i + 1) as f64
            )
        })
        .collect();
    format!(
        r#"{{ "NetworkMagic": 764824073, "NodeToClientVersion": 23, "Point": {{ "blockPointHash": "7021b0be095d2f652a3cc45c655059bf1b9ef5d5e6717dbb168d1f42d7dd3f9b", "blockPointSlot": {MAINNET_SNAPSHOT_SLOT} }}, "bigLedgerPools": [ {} ] }}"#,
        pools.join(", ")
    )
}

/// The ledger pools' relays, in pool order.
fn ledger_relays() -> Vec<SocketAddr> {
    (0..LEDGER_POOLS)
        .map(|i| format!("198.18.1.{}:3001", 10 + i).parse().unwrap())
        .collect()
}

/// A Genesis relay with 11.2.4's mainnet ledger-peer settings and a snapshot,
/// [`LEDGER_POOLS`] pools registered in its ledger, its ledger tip at
/// `ledger_slot`, and five snapshot big-ledger peers hot: the Genesis
/// big-ledger HAA arm holds. Returns the harness.
async fn mainnet_relay_with_five_hot_snapshot_blps(ledger_slot: u64) -> Harness {
    use dugite_ledger::state::PoolRegistration;
    use dugite_primitives::hash::Hash28;
    use dugite_primitives::transaction::Relay;
    use dugite_primitives::value::Lovelace;

    let topology = bp_topology(closed_loopback_addr(), "null").replace(
        r#""useLedgerAfterSlot": -1"#,
        &format!(
            r#""useLedgerAfterSlot": {MAINNET_USE_LEDGER_AFTER_SLOT}, "peerSnapshotFile": "peer-snapshot.json""#
        ),
    );
    let h = run_until_registered(Setup {
        topology,
        producer: false,
        peer_sharing: None,
        genesis: true,
        peer_snapshot: Some(mainnet_shaped_peer_snapshot()),
    })
    .await;
    {
        let mut ls = h.node.ledger_state.write().await;
        let mut set = ls
            .epochs
            .snapshots
            .set
            .clone()
            .unwrap_or_else(|| dugite_ledger::state::StakeSnapshot::empty(ls.epoch));
        let pool_params = Arc::make_mut(&mut ls.certs.pool_params);
        for (i, relay) in ledger_relays().into_iter().enumerate() {
            let pool_id = Hash28::from_bytes([0x40 + i as u8; 28]);
            let SocketAddr::V4(v4) = relay else {
                unreachable!()
            };
            pool_params.insert(
                pool_id,
                PoolRegistration {
                    pool_id,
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
            set.pool_stake.insert(pool_id, Lovelace(1_000_000_000_000));
        }
        ls.epochs.snapshots.set = Some(set);
        ls.tip = dugite_primitives::block::Tip {
            point: Point::Specific(SlotNo(ledger_slot), Hash32::from_bytes([0x77; 32])),
            block_number: dugite_primitives::time::BlockNo(1),
        };
    }
    let mut pm = h.node.peer_manager.write().await;
    assert_eq!(pm.association_mode(), AssociationMode::Unrestricted);
    for addr in &snapshot_relays()[..MIN_BLP] {
        pm.peer_connected(addr, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(addr);
    }
    assert!(
        pm.haa_satisfied(MIN_BLP),
        "control: five hot snapshot big-ledger peers"
    );
    drop(pm);
    h
}

/// A relay whose ledger is past `useLedgerAfterSlot` but still at or behind
/// the snapshot's slot: cardano-node keeps taking every big-ledger pool from
/// the snapshot (ouroboros-network `stakeMapWithSlotOverSource`:
/// `snapshotSlotNo >= ledgerSlotNo'`, `snapshotSlotNo >= useLedgerAfter'`),
/// and the governor's known big-ledger peers are never cleared, so peers that
/// are hot stay hot big-ledger peers. A discovery pass must not drop the HAA.
#[test]
fn discovery_pass_before_the_snapshot_slot_keeps_the_snapshot_big_ledger_peers() {
    with_hang_guard("discovery_pass_snapshot_source", || async {
        let h =
            mainnet_relay_with_five_hot_snapshot_blps(MAINNET_USE_LEDGER_AFTER_SLOT + 1000).await;
        super::ledger_peer_discovery_pass(
            &h.node.ledger_state,
            &h.node.topology,
            &h.node.peer_manager,
        )
        .await;
        let pm = h.node.peer_manager.read().await;
        assert!(
            pm.haa_satisfied(MIN_BLP),
            "the five hot snapshot big-ledger peers still count (active: {})",
            pm.active_big_ledger_peer_count()
        );
        let missing: Vec<_> = snapshot_relays()
            .into_iter()
            .filter(|a| !pm.big_ledger_peers().contains(a))
            .collect();
        assert!(
            missing.is_empty(),
            "every snapshot big-ledger pool stays a big-ledger peer; missing {}",
            missing.len()
        );
    });
}

/// Past the snapshot's slot cardano-node takes every big-ledger pool from the
/// ledger (`accBigPoolStakeMap`), not a sample, and big-ledger peers already
/// hot stay big-ledger peers. A discovery pass must not drop the HAA.
#[test]
fn discovery_pass_after_the_snapshot_slot_takes_every_ledger_big_pool() {
    with_hang_guard("discovery_pass_ledger_source", || async {
        let h = mainnet_relay_with_five_hot_snapshot_blps(MAINNET_SNAPSHOT_SLOT + 1000).await;
        super::ledger_peer_discovery_pass(
            &h.node.ledger_state,
            &h.node.topology,
            &h.node.peer_manager,
        )
        .await;
        let pm = h.node.peer_manager.read().await;
        assert!(
            pm.haa_satisfied(MIN_BLP),
            "the five hot big-ledger peers still count (active: {})",
            pm.active_big_ledger_peer_count()
        );
        let ledger_big = ledger_relays()
            .into_iter()
            .filter(|a| pm.big_ledger_peers().contains(a))
            .count();
        // Equal stakes: `takeWhilePrev (acc <= 0.9)` keeps a pool while the
        // stake accumulated before it is at most 90%, so 55 of 60.
        assert_eq!(ledger_big, 55, "every big ledger pool is a big-ledger peer");
    });
}

/// A Genesis relay with a trustable local root (its block producer), peer
/// sharing on, ledger peers on and no usable bootstrap peers, driven tick by
/// tick through the real clamp (`compute_sync_trusted_restriction`), the real
/// `Governor` (sync targets while below CaughtUp, as `Node::run` applies
/// them), the HAA and the GSM. A promotion is refused where the
/// connection-lifecycle clamp refuses it; a dial succeeds for the
/// big-ledger peers only (the producer and the bootstrap peer are
/// unreachable). Returns the GSM state after each tick, every address the
/// governor asked to dial, and a per-tick trace for failure messages.
async fn genesis_relay(
    bootstrap_peers: &str,
) -> (Vec<GenesisSyncState>, HashSet<SocketAddr>, Vec<String>) {
    let topology = bp_topology(closed_loopback_addr(), bootstrap_peers).replace(
        r#""useLedgerAfterSlot": -1"#,
        r#""useLedgerAfterSlot": 0, "peerSnapshotFile": "peer-snapshot.json""#,
    );
    let h = run_until_registered(Setup {
        topology,
        producer: false,
        peer_sharing: None,
        genesis: true,
        peer_snapshot: Some(peer_snapshot()),
    })
    .await;
    {
        let pm = h.node.peer_manager.read().await;
        // A relay's default PeerSharing is on and ledger peers are on.
        assert_eq!(pm.association_mode(), AssociationMode::Unrestricted);
        assert_eq!(
            pm.big_ledger_peers().len(),
            KNOWN_BLPS,
            "Node::run loaded the snapshot's big-ledger peers"
        );
    }
    let mut governor = syncing_governor(&h.node.config);

    let mut gsm = Gsm::new();
    let mut state = GenesisSyncState::PreSyncing;
    let mut states = Vec::new();
    let mut dialed = HashSet::new();
    let mut trace = Vec::new();
    for _ in 0..GOVERNOR_TICKS {
        let mut pm = h.node.peer_manager.write().await;
        let clamp = h.node.compute_sync_trusted_restriction(true, state, &pm);
        pm.set_sync_trusted_clamp_active(clamp.is_some());
        governor.set_sync_trusted_restriction(clamp.clone());
        let big_ledger = pm.big_ledger_peers().clone();
        let actions = governor_tick(&mut governor, &pm);
        for action in actions {
            match action {
                GovernorAction::PromoteToWarm(a) => {
                    dialed.insert(a);
                    governor.promotion_cold_completed(&a);
                    if clamp.as_ref().is_some_and(|t| !t.contains(&a)) {
                        continue; // LifecycleError::TrustedOnlyClamp
                    }
                    if big_ledger.contains(&a) {
                        // A successful connect: warm, then straight to hot.
                        pm.peer_connected(&a, ConnectionDirection::Outbound);
                        pm.inner.promote_to_hot(&a);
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
        state = gsm.step(&pm);
        trace.push(format!(
            "clamp={:?} dialed={} active_blp={} haa={} -> {state:?}",
            clamp.as_ref().map(HashSet::len),
            dialed.len(),
            pm.active_big_ledger_peer_count(),
            pm.haa_satisfied(MIN_BLP),
        ));
        states.push(state);
        if state == GenesisSyncState::CaughtUp {
            break;
        }
    }
    (states, dialed, trace)
}

/// The Genesis relay with local roots and no bootstrap peers: cardano-node
/// has no trusted-only clamp without bootstrap peers (`requiresBootstrapPeers`
/// is False for `DontUseBootstrapPeers`), so the governor establishes
/// big-ledger peers, the HAA's big-ledger branch holds and the GSM reaches
/// CaughtUp. Before the fix dugite clamped any Genesis node with a local
/// root to its local roots, refused every big-ledger peer, and the relay
/// stayed in PreSyncing.
#[test]
fn node_run_genesis_relay_with_local_roots_reaches_caught_up_on_big_ledger_peers() {
    with_hang_guard("genesis_relay_local_roots", || async {
        let (states, dialed, trace) = genesis_relay("null").await;
        assert_eq!(
            states.last(),
            Some(&GenesisSyncState::CaughtUp),
            "states {states:?}\n{}",
            trace.join("\n")
        );
        assert!(
            dialed
                .iter()
                .filter(|a| a.ip().to_string().starts_with("198.18.0."))
                .count()
                >= MIN_BLP,
            "the governor dialed big-ledger peers: {dialed:?}"
        );
    });
}

/// The same relay with a `bootstrapPeers` list: in Genesis mode cardano-node
/// discards it (TopologyP2P.hs L104-108), so the relay behaves exactly as
/// without one: no clamp, big-ledger peers, CaughtUp; the bootstrap peer is
/// never dialed. Before the fix dugite kept the list, clamped the relay to
/// its bootstrap peer and local roots, and with the bootstrap peer
/// unreachable the relay stayed in PreSyncing.
#[test]
fn node_run_genesis_relay_ignores_bootstrap_peers() {
    with_hang_guard("genesis_relay_bootstrap_peers", || async {
        let (states, dialed, trace) = genesis_relay(&one_bootstrap_peer()).await;
        assert_eq!(
            states.last(),
            Some(&GenesisSyncState::CaughtUp),
            "states {states:?}\n{}",
            trace.join("\n")
        );
        let boot: SocketAddr = BOOTSTRAP_PEER.parse().unwrap();
        assert!(!dialed.contains(&boot), "the bootstrap peer was dialed");
    });
}

const FORGE_K: u64 = 3;
const FORGE_BLOCKS: usize = 8;

/// Forge over consecutive slots on a fresh producer harness (k =
/// [`FORGE_K`]) under the LoE the GSM actor publishes for `state`, until
/// [`FORGE_BLOCKS`] blocks are forged (or 400 slots pass). Returns
/// `(slot, block_no, adopted)` per forged block.
async fn forge_under_gsm_state(state: GenesisSyncState) -> Vec<(u64, u64, bool)> {
    let mut h = Harness::new_with(10, FORGE_K, dugite_storage::StorageConfig::default()).await;
    let (tip, _) = h.bootstrap(Era::Conway, 10).await;
    h.enable_forging().await;
    let imm_tip = match h.node.chain_db.read().await.get_immutable_tip_point() {
        None | Some(Point::Origin) => None,
        Some(Point::Specific(slot, hash)) => Some((slot.0, *hash.as_bytes())),
    };
    let loe = crate::gsm::loe_without_peers(state, imm_tip, FORGE_K)
        .expect("CaughtUp and PreSyncing publish an LoE without peers");
    h.node.loe_out.store(Arc::new(loe));

    let mut forged: Vec<(u64, u64, bool)> = Vec::new();
    let mut slot = tip + 1;
    while forged.len() < FORGE_BLOCKS && slot < tip + 400 {
        let before: Vec<Hash32> = h
            .node
            .chain_db
            .read()
            .await
            .get_all_fork_tips()
            .into_iter()
            .map(|t| t.0)
            .collect();
        let tip_before = h.ledger_tip_point().await;
        h.node.try_forge_block_at(SlotNo(slot)).await;
        let tip_after = h.ledger_tip_point().await;
        let db = h.node.chain_db.read().await;
        if tip_after != tip_before {
            if let Point::Specific(_, hash) = tip_after {
                let block_no = db.get_volatile_block_meta(&hash).unwrap().1 .0;
                forged.push((slot, block_no, true));
            }
        } else {
            for (hash, bn, _) in db.get_all_fork_tips() {
                if !before.contains(&hash) {
                    forged.push((slot, bn.0, false));
                }
            }
        }
        drop(db);
        slot += 1;
    }
    forged
}

/// The forge half of the evidence: under the LoE the GSM actor publishes for
/// the state the producer's GSM reaches (CaughtUp → LoE off), the real forge
/// adopts every block it forges over consecutive slots, `block_no` advancing
/// by one each time, well past `k` blocks beyond the immutable tip.
///
/// What this does NOT show: that the forge would stall under the PreSyncing
/// LoE. Chain selection lets the node's own forged blocks past the LoE
/// (`chain_sel_queue::tests::self_forged_blocks_bypass_the_loe`), so in dugite
/// the forge adopts in every GSM state, and this test fails only through the
/// GSM half (the producer must reach CaughtUp). cardano-node applies the LoE
/// to its own blocks too (ouroboros-consensus 5.5.0.0 `NodeKernel/Forge.hs`
/// L283-297 adds them through ChainSel, which trims to `k` past the LoE tip);
/// that difference is separate from the association mode.
#[test]
fn local_roots_only_producer_forges_and_adopts_under_the_gsm_loe() {
    // The work is counted (slots, blocks), never timed.
    with_hang_guard("producer_forges", || async {
        let (_, _, states) = producer_with_relay(Relay::Hot).await;
        let state = *states.last().unwrap();
        assert_eq!(state, GenesisSyncState::CaughtUp);

        let forged = forge_under_gsm_state(state).await;
        assert_eq!(
            forged.len(),
            FORGE_BLOCKS,
            "forged (slot, block_no, adopted) = {forged:?}"
        );
        assert!(
            forged.iter().all(|f| f.2),
            "every forged block adopted: {forged:?}"
        );
        assert!(
            forged
                .windows(2)
                .all(|w| w[1].1 == w[0].1 + 1 && w[1].0 > w[0].0),
            "block_no advances by one per forged block: {forged:?}"
        );
        assert!(
            forged.len() as u64 > FORGE_K + 1,
            "the run goes past k blocks beyond the immutable tip"
        );
    });
}
