//! Only bootstrap peers and trustable local roots while the chain is too old, see
//! `bootstrap_peers.rs`: the rule itself, what it does to the peer manager and the
//! governor, and `Node::run` in Praos mode.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dugite_network::peer::governor::{
    Governor, GovernorAction, GovernorConfig, LocalRootGroupTarget,
};
use dugite_primitives::era::Era;
use tokio::net::TcpListener;
use tokio::sync::RwLock;

use super::bootstrap_peers::{BootstrapPeersOnly, Change, CLEAN_STATE_TIMEOUT};
use super::empty_topology_tests::{counted_clock, with_hang_guard};
use super::era_tag_tests::Harness;
use super::networking::{ConnectionDirection, LocalRootGroupInfo, NodePeerManager};
use super::topology_roots::TopologyRoots;
use crate::gsm::{GenesisSyncState, GsmSnapshot};
use crate::topology::Topology;

const TICK: Duration = Duration::from_secs(2);
const PV: u64 = 10;

/// A node that starts has nothing to give up. PreSyncing and Syncing are both "too old",
/// so a change between them is no step.
#[test]
fn a_fresh_node_is_clean_at_once() {
    let mut rule = BootstrapPeersOnly::default();
    let now = Instant::now();
    assert_eq!(rule.step(false, true, now), Change::None);
    assert!(!rule.required());
    assert_eq!(rule.step(true, true, now), Change::Required { clean: true });
    assert!(rule.required());
    assert_eq!(rule.step(true, false, now), Change::None, "clean stays");
    assert_eq!(rule.step(false, false, now), Change::Lifted);
    assert!(!rule.required());
}

/// The connections have 15 minutes to end, from the change to too old on, and not again
/// after another change between PreSyncing and Syncing.
#[test]
fn connections_that_stay_time_out_after_15_minutes() {
    let mut rule = BootstrapPeersOnly::default();
    let mut now = Instant::now();
    assert_eq!(
        rule.step(true, false, now),
        Change::Required { clean: false }
    );
    let ticks = CLEAN_STATE_TIMEOUT.as_secs() / TICK.as_secs();
    for _ in 1..ticks {
        now += TICK;
        assert_eq!(rule.step(true, false, now), Change::None);
    }
    now += TICK;
    assert_eq!(rule.step(true, false, now), Change::TimedOut);
    // Clean and overdue in one step is clean, and nothing times out any more.
    assert_eq!(rule.step(true, true, now), Change::Clean);
    assert_eq!(
        rule.step(true, false, now + CLEAN_STATE_TIMEOUT),
        Change::None
    );
}

/// Time in which the run loop made no step is no time in which connections failed to end.
#[test]
fn a_held_up_run_loop_does_not_time_out() {
    let mut rule = BootstrapPeersOnly::default();
    let mut now = Instant::now();
    rule.step(true, false, now);
    for _ in 0..3 {
        now += CLEAN_STATE_TIMEOUT * 2;
        assert_eq!(rule.step(true, false, now), Change::None);
    }
}

/// Other bootstrap peers after a SIGHUP start over, with a new 15 minutes.
#[test]
fn other_bootstrap_peers_start_over() {
    let mut rule = BootstrapPeersOnly::default();
    let now = Instant::now();
    rule.step(true, true, now);
    assert!(!rule.follow_changes(0));
    assert_eq!(rule.step(true, false, now), Change::None);
    assert!(rule.follow_changes(1));
    assert_eq!(
        rule.step(true, false, now),
        Change::Required { clean: false }
    );
}

fn addr(n: u8) -> SocketAddr {
    format!("198.18.20.{n}:3001").parse().unwrap()
}

/// `bootstrapPeers`: `addr(1)`. Local roots: `addr(2)`, trustable, and `addr(3)`, not.
/// Public root: `addr(4)`.
fn topology(bootstrap: &[u8]) -> Topology {
    let point = |n: &u8| serde_json::json!({ "address": addr(*n).ip().to_string(), "port": 3001 });
    let root = |n: u8, trustable: bool| {
        serde_json::json!({
            "accessPoints": [point(&n)], "advertise": false, "trustable": trustable, "valency": 1
        })
    };
    serde_json::from_value(serde_json::json!({
        "bootstrapPeers": bootstrap.iter().map(point).collect::<Vec<_>>(),
        "localRoots": [root(2, true), root(3, false)],
        "publicRoots": [ { "accessPoints": [point(&4)], "advertise": false } ],
        "useLedgerAfterSlot": 0
    }))
    .unwrap()
}

async fn peers_of(topology: Topology) -> (TopologyRoots, RwLock<NodePeerManager>) {
    let pm = RwLock::new(NodePeerManager::new(Default::default()));
    let roots = TopologyRoots::new(topology);
    roots.publish(&pm).await;
    (roots, pm)
}

fn known(pm: &NodePeerManager) -> Vec<SocketAddr> {
    let mut known: Vec<_> = pm.inner.known_peers().map(|(addr, _)| *addr).collect();
    known.sort();
    known
}

/// What the governor would promote and demote under the rule, as in `Node::run`.
fn decide(rule: &BootstrapPeersOnly, pm: &NodePeerManager) -> (Vec<SocketAddr>, Vec<SocketAddr>) {
    let mut governor = Governor::new(GovernorConfig::default());
    governor.set_sync_trusted_restriction(rule.allowed(pm));
    let groups: Vec<_> = pm
        .local_root_groups()
        .iter()
        .map(|g: &LocalRootGroupInfo| LocalRootGroupTarget {
            members: g.addrs.iter().copied().collect(),
            warm_valency: g.warm_valency,
            hot_valency: g.hot_valency,
        })
        .collect();
    let (mut promoted, mut given_up) = (Vec::new(), Vec::new());
    for action in governor.compute_actions_with_blp(
        &pm.inner,
        &groups,
        pm.big_ledger_peers(),
        &HashSet::new(),
        None,
        &rule.given_up(pm),
    ) {
        match action {
            GovernorAction::PromoteToWarm(a) | GovernorAction::PromoteToHot(a) => promoted.push(a),
            GovernorAction::DemoteToCold(a) => given_up.push(a),
            _ => {}
        }
    }
    promoted.sort();
    given_up.sort();
    (promoted, given_up)
}

/// A caught-up node falls behind. First every connection of ours is given up, that to
/// the trustable local root too, and nothing is promoted; an established bootstrap peer
/// and a peer that follows us are no hindrance. Then the bootstrap peer and the trustable
/// local root are dialled, and neither the other local root nor a big or ordinary ledger
/// peer.
#[tokio::test]
async fn falling_back_gives_up_every_connection_before_it_makes_one() {
    let (big, follower) = (addr(5), addr(6));
    let (_, pm) = peers_of(topology(&[1, 7])).await;
    let mut pm = pm.write().await;
    assert!(pm.add_ledger_peer(big));
    pm.add_big_ledger_peer(big);
    for a in [addr(2), addr(3), addr(4), addr(7)] {
        pm.peer_connected(&a, ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&a);
    }
    pm.peer_connected(&follower, ConnectionDirection::Inbound);

    let mut rule = BootstrapPeersOnly::default();
    let now = Instant::now();
    let left = [addr(2), addr(3), addr(4)];
    assert_eq!(
        pm.established_but_bootstrap_peers(),
        left.into_iter().collect()
    );
    assert_eq!(
        rule.step(true, false, now),
        Change::Required { clean: false }
    );
    assert_eq!(decide(&rule, &pm), (vec![], left.to_vec()));

    for a in left {
        pm.peer_disconnected(&a);
    }
    assert!(pm.established_but_bootstrap_peers().is_empty());
    assert_eq!(decide(&rule, &pm), (vec![], vec![]), "not clean yet");
    assert_eq!(rule.step(true, true, now), Change::Clean);
    assert_eq!(decide(&rule, &pm), (vec![addr(1), addr(2)], vec![]));

    rule.step(false, true, now);
    let (promoted, _) = decide(&rule, &pm);
    for a in [addr(3), addr(4), big] {
        assert!(promoted.contains(&a), "{a} is dialled once caught up");
    }
}

/// No trusted peer is needed for a clean state: the node waits for one then, and is not
/// ended (`bootstrapPeersTimeout = Nothing`).
#[tokio::test]
async fn a_clean_state_needs_no_trusted_peer() {
    let pm = NodePeerManager::new(Default::default());
    let mut rule = BootstrapPeersOnly::default();
    let now = Instant::now();
    rule.step(true, pm.established_but_bootstrap_peers().is_empty(), now);
    assert_eq!(rule.allowed(&pm), Some(HashSet::new()));
    assert_eq!(
        rule.step(true, true, now + CLEAN_STATE_TIMEOUT * 2),
        Change::None
    );
}

/// Bootstrap peers are peers while they are required. Then the ones that are neither
/// established nor being dialled are forgotten, but not one that is a root of another
/// kind too. When the node falls behind they are back.
#[tokio::test]
async fn bootstrap_peers_are_peers_only_while_they_are_required() {
    // 2 is a local root and 4 a public root as well.
    let (roots, pm) = peers_of(topology(&[1, 2, 4, 7, 8])).await;
    let all: Vec<_> = [1, 2, 3, 4, 7, 8].map(addr).into();
    {
        let mut pm = pm.write().await;
        assert_eq!(known(&pm), all);
        pm.peer_connected(&addr(7), ConnectionDirection::Outbound);
        assert!(!pm.use_bootstrap_peers(true, &HashSet::new()), "they are");
        assert!(pm.use_bootstrap_peers(false, &HashSet::from([addr(8)])));
    }
    for _ in 0..2 {
        // A later lookup does not bring them back.
        roots.publish(&pm).await;
        let pm = pm.read().await;
        assert_eq!(known(&pm), [2, 3, 4, 7, 8].map(addr));
        assert_eq!(
            pm.trusted_peer_addrs(),
            [2, 7, 8].map(addr).into_iter().collect()
        );
    }
    assert!(pm.write().await.use_bootstrap_peers(true, &HashSet::new()));
    roots.publish(&pm).await;
    assert_eq!(known(&*pm.read().await), all);
}

/// Every name has the addresses that it holds now.
struct Answers(std::sync::Mutex<Vec<std::net::IpAddr>>);

#[async_trait::async_trait]
impl dugite_network::peer::discovery::DnsResolver for Answers {
    async fn srv_lookup(
        &self,
        _host: &str,
    ) -> Result<Vec<dugite_network::peer::discovery::SrvRecord>, String> {
        Ok(vec![])
    }
    async fn a_aaaa_lookup(&self, _host: &str) -> Vec<std::net::IpAddr> {
        self.0.lock().unwrap().clone()
    }
}

fn bootstrap_peers_named(names: &[&str]) -> Topology {
    let peers: Vec<_> = names
        .iter()
        .map(|name| serde_json::json!({ "address": name, "port": 3001 }))
        .collect();
    serde_json::from_value(serde_json::json!({
        "bootstrapPeers": peers,
        "localRoots": [], "publicRoots": [], "useLedgerAfterSlot": 0
    }))
    .unwrap()
}

fn addrs(of: &[u8]) -> HashSet<SocketAddr> {
    of.iter().map(|n| addr(*n)).collect()
}

/// A node that is behind and connected to 1, an address of its only bootstrap peer, whose
/// name then resolves to 3 only.
async fn connected_to_a_former_address(
) -> (TopologyRoots, RwLock<NodePeerManager>, BootstrapPeersOnly) {
    let dns = Answers(std::sync::Mutex::new(vec![addr(1).ip(), addr(2).ip()]));
    let (roots, pm) = peers_of(bootstrap_peers_named(&["a.example"])).await;
    roots.resolve(&dns, &pm).await;
    {
        let mut pm = pm.write().await;
        assert_eq!(pm.trusted_peer_addrs(), addrs(&[1, 2]));
        pm.peer_connected(&addr(1), ConnectionDirection::Outbound);
        pm.inner.promote_to_hot(&addr(1));
    }
    let mut rule = BootstrapPeersOnly::default();
    rule.step(true, true, Instant::now());
    *dns.0.lock().unwrap() = vec![addr(3).ip()];
    roots.resolve(&dns, &pm).await;
    (roots, pm, rule)
}

/// The name of the bootstrap peer we sync from resolves to other addresses: the connected
/// one stays trusted, also after another answer or a reload that keeps the name. It is
/// trusted no longer as soon as our connection to it ends, however it ends.
#[tokio::test]
async fn a_connected_bootstrap_peer_stays_trusted_when_its_name_resolves_elsewhere() {
    type End = fn(&mut NodePeerManager);
    let ends: [End; 4] = [
        |pm| pm.peer_disconnected(&addr(1)),
        |pm| pm.peer_failed(&addr(1)),
        |pm| pm.established_peer_failed(&addr(1), std::time::Duration::ZERO),
        // The peer keeps the connection that it opened.
        |pm| pm.outbound_released(&addr(1)),
    ];
    for (i, end) in ends.into_iter().enumerate() {
        let (roots, pm, rule) = connected_to_a_former_address().await;
        let stays = |pm: &NodePeerManager, trusted: &[u8]| {
            assert_eq!(pm.trusted_peer_addrs(), addrs(trusted), "end {i}");
            assert_eq!(rule.given_up(pm), HashSet::new(), "end {i}");
            assert!(!decide(&rule, pm).1.contains(&addr(1)), "end {i}");
        };
        stays(&*pm.read().await, &[1, 3]);
        let dns = Answers(std::sync::Mutex::new(vec![addr(4).ip()]));
        roots.resolve(&dns, &pm).await;
        stays(&*pm.read().await, &[1, 4]);
        roots
            .reconfigure(&pm, bootstrap_peers_named(&["a.example", "198.18.20.5"]))
            .await;
        stays(&*pm.read().await, &[1, 4, 5]);

        // At once, not when the names are looked up the next time.
        end(&mut *pm.write().await);
        assert_eq!(
            rule.allowed(&*pm.read().await),
            Some(addrs(&[4, 5])),
            "end {i}"
        );
        // A new connection to it does not make it a bootstrap peer again.
        pm.write()
            .await
            .peer_connected(&addr(1), ConnectionDirection::Outbound);
        roots.publish(&pm).await;
        let pm = pm.read().await;
        assert_eq!(pm.trusted_peer_addrs(), addrs(&[4, 5]), "end {i}");
        assert_eq!(rule.given_up(&pm), addrs(&[1]), "end {i}");
    }
}

/// The operator takes the bootstrap peer we are connected to out of the topology and sends
/// a SIGHUP: it is trusted no longer, and its connection is given up while the chain is too
/// old. That holds for a peer given by address, for one given by name, and for an address
/// that the name resolved to before.
#[tokio::test]
async fn a_bootstrap_peer_that_a_reload_takes_out_is_given_up() {
    for (name, former) in [
        ("198.18.20.1", false),
        ("a.example", false),
        ("a.example", true),
    ] {
        let (roots, pm, mut rule) = if former {
            connected_to_a_former_address().await
        } else {
            let (roots, pm) = peers_of(bootstrap_peers_named(&[name])).await;
            let dns = Answers(std::sync::Mutex::new(vec![addr(1).ip()]));
            roots.resolve(&dns, &pm).await;
            pm.write()
                .await
                .peer_connected(&addr(1), ConnectionDirection::Outbound);
            let mut rule = BootstrapPeersOnly::default();
            rule.step(true, true, Instant::now());
            (roots, pm, rule)
        };
        let case = format!("{name}, former {former}");
        assert!(pm.read().await.is_bootstrap_peer(&addr(1)), "{case}");
        assert_eq!(rule.given_up(&*pm.read().await), HashSet::new(), "{case}");

        // As `Node::run` does it on a SIGHUP.
        let shared = Arc::new(pm);
        super::add_reloaded_topology_peers(
            &shared,
            &Default::default(),
            &roots,
            &Answers(Default::default()),
            bootstrap_peers_named(&["198.18.20.4"]),
        )
        .await;
        let pm = shared.read().await;
        assert_eq!(pm.trusted_peer_addrs(), addrs(&[4]), "{case}");
        assert_eq!(rule.given_up(&pm), addrs(&[1]), "{case}: in a clean state");
        assert!(rule.follow_changes(pm.bootstrap_peers_changes()), "{case}");
        let quiet = pm.established_but_bootstrap_peers().is_empty();
        rule.step(true, quiet, Instant::now());
        assert_eq!(rule.given_up(&pm), addrs(&[1]), "{case}: started over");
        assert_eq!(rule.allowed(&pm), Some(HashSet::new()), "{case}");
        drop(pm);

        // Nothing else names it: it is not dialled again when the node has caught up. Not
        // while the peer keeps a connection of its own, which a lookup does not change.
        let mut peers = shared.write().await;
        assert!(known(&peers).contains(&addr(1)), "{case}: connected");
        peers.outbound_released(&addr(1));
        drop(peers);
        roots.publish(&shared).await;
        let mut peers = shared.write().await;
        assert!(
            known(&peers).contains(&addr(1)),
            "{case}: its own connection"
        );
        peers.peer_disconnected(&addr(1));
        assert_eq!(known(&peers), [addr(4)], "{case}: forgotten");
    }
}

/// A bootstrap peer that a reload takes out stays known after its connection has ended if
/// it is a local or a public root too, or if the ledger or a peer has named it since.
#[tokio::test]
async fn a_bootstrap_peer_that_is_taken_out_stays_known_when_something_else_names_it() {
    use super::networking::LedgerPeerAnswer;
    let removed: SocketAddr = "3.74.40.92:3001".parse().unwrap();
    let point = serde_json::json!({ "address": removed.ip().to_string(), "port": 3001 });
    let with = |bootstrap: serde_json::Value, local: bool, public: bool| -> Topology {
        let points = |there: bool| if there { vec![point.clone()] } else { vec![] };
        serde_json::from_value(serde_json::json!({
            "bootstrapPeers": bootstrap,
            "localRoots": [ {
                "accessPoints": points(local), "advertise": false, "trustable": false, "valency": 1
            } ],
            "publicRoots": [ { "accessPoints": points(public), "advertise": false } ],
            "useLedgerAfterSlot": 0
        }))
        .unwrap()
    };
    type Names = fn(&mut NodePeerManager, SocketAddr);
    let ledger: Names = |pm, addr| {
        let ttl = Duration::from_secs(60);
        let answer = LedgerPeerAnswer::LedgerPeers([addr].into(), ttl);
        pm.complete_ledger_peer_request(
            crate::ledger_peers::LedgerPeersKind::All,
            Instant::now(),
            answer,
        );
    };
    let cases: [(&str, bool, bool, Names, bool); 5] = [
        ("nothing", false, false, |_, _| {}, false),
        ("a local root", true, false, |_, _| {}, true),
        ("a public root", false, true, |_, _| {}, true),
        ("the ledger", false, false, ledger, true),
        (
            "a peer",
            false,
            false,
            |pm, addr| pm.add_shared_peer(addr),
            true,
        ),
    ];
    for (what, local, public, names, stays) in cases {
        let (roots, pm) = peers_of(with(serde_json::json!([point]), local, public)).await;
        pm.write()
            .await
            .peer_connected(&removed, ConnectionDirection::Outbound);
        pm.write().await.forget_replaced_bootstrap_peers();
        roots
            .reconfigure(&pm, with(serde_json::json!([]), local, public))
            .await;
        let mut pm = pm.write().await;
        assert!(pm.trusted_peer_addrs().is_empty(), "{what}");
        names(&mut pm, removed);
        pm.peer_disconnected(&removed);
        assert_eq!(known(&pm).contains(&removed), stays, "{what}");
    }
}

/// Counts the connections made to it, and closes each at once.
async fn counting_listener() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let count = Arc::new(AtomicUsize::new(0));
    let counter = count.clone();
    tokio::spawn(async move {
        while listener.accept().await.is_ok() {
            counter.fetch_add(1, Ordering::SeqCst);
        }
    });
    (addr, count)
}

/// `Node::run` in Praos mode without its GSM, whose state the test sets. The peers are
/// a bootstrap peer, a trustable local root, one that is not, and a public root.
struct Running {
    h: Harness,
    state: tokio::sync::watch::Sender<GsmSnapshot>,
    dials: [Arc<AtomicUsize>; 4],
}

impl Running {
    async fn new(bootstrap_peers: bool) -> Self {
        let mut listeners = Vec::new();
        for _ in 0..4 {
            listeners.push(counting_listener().await);
        }
        let point = |i: usize| {
            let a: SocketAddr = listeners[i].0;
            serde_json::json!({ "address": a.ip().to_string(), "port": a.port() })
        };
        let root = |i: usize, trustable: bool| {
            serde_json::json!({
                "accessPoints": [point(i)], "advertise": false,
                "trustable": trustable, "valency": 1
            })
        };
        let topology = serde_json::json!({
            "bootstrapPeers": bootstrap_peers.then(|| vec![point(0)]),
            "localRoots": [root(1, true), root(2, false)],
            "publicRoots": [ { "accessPoints": [point(3)], "advertise": false } ],
            "useLedgerAfterSlot": -1
        });
        let mut h = Harness::new(PV).await;
        let (tip, _) = h.bootstrap(Era::Conway, PV).await;
        let path = h.dir.path().join("topology.json");
        std::fs::write(&path, topology.to_string()).expect("write topology");
        h.node.topology = Topology::load(&path).expect("a valid topology");
        h.node.topology_path = path;
        let (clock, _) = counted_clock(&h, tip + 1, 50).await;
        h.node.slot_clock_now_for_test = Some(clock);
        assert_eq!(h.node.consensus_mode, "praos");
        let state = h
            .node
            .gsm_actor_parts
            .take()
            .expect("the GSM parts")
            .snapshot_tx;
        Self {
            h,
            state,
            dials: std::array::from_fn(|i| listeners[i].1.clone()),
        }
    }

    fn enter(state: &tokio::sync::watch::Sender<GsmSnapshot>, to: GenesisSyncState) {
        state.send_replace(GsmSnapshot::starting_in(to, false, false));
    }
}

async fn until(what: &str, mut holds: impl FnMut() -> bool) {
    let start = Instant::now();
    while !holds() {
        assert!(start.elapsed() < Duration::from_secs(60), "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A fresh Praos node with bootstrap peers dials those and its trustable local roots
/// only, and the others when it has caught up. When it falls behind the bootstrap peer
/// is dialled again.
///
/// Before: all four were dialled at once.
#[test]
fn a_fresh_praos_node_dials_only_trusted_peers_until_it_has_caught_up() {
    with_hang_guard("bootstrap_fresh_praos", || async {
        let mut r = Running::new(true).await;
        let dials = r.dials.clone();
        let count = |i: usize| dials[i].load(Ordering::SeqCst);
        let state = r.state;
        let drive = async {
            // Every peer that may be dialled is, at one tick. The second dial of one
            // comes some ticks later.
            until("trusted peers dialled", || count(0) >= 1 && count(1) >= 1).await;
            Running::enter(&state, GenesisSyncState::Syncing);
            until("one dialled again", || count(0) >= 2).await;
            assert_eq!((count(2), count(3)), (0, 0), "the others are not");

            Running::enter(&state, GenesisSyncState::CaughtUp);
            until("the others dialled", || count(2) >= 1 && count(3) >= 1).await;

            Running::enter(&state, GenesisSyncState::PreSyncing);
            let before = count(0);
            until("the bootstrap peer dialled again", || count(0) > before).await;
        };
        tokio::select! {
            biased;
            out = r.h.node.run() => panic!("Node::run returned: {out:?}"),
            () = drive => {}
        }
    });
}

/// Without bootstrap peers a Praos node that is not caught up, for good, dials all its
/// peers.
#[test]
fn a_praos_node_without_bootstrap_peers_dials_all_its_peers() {
    with_hang_guard("bootstrap_none_praos", || async {
        let mut r = Running::new(false).await;
        let dials = r.dials.clone();
        let count = |i: usize| dials[i].load(Ordering::SeqCst);
        tokio::select! {
            biased;
            out = r.h.node.run() => panic!("Node::run returned: {out:?}"),
            () = until("all dialled", || (1..4).all(|i| count(i) >= 1)) => {}
        }
        assert_eq!(r.state.borrow().state, GenesisSyncState::PreSyncing);
        assert_eq!(count(0), 0, "in no topology");
        assert!(!r
            .h
            .node
            .peer_manager
            .read()
            .await
            .sync_trusted_clamp_active());
    });
}

/// Connections that do not end stop the node, with a reason that says what to do.
#[test]
fn connections_that_never_end_halt_the_node() {
    with_hang_guard("bootstrap_timeout", || async {
        let mut h = Harness::new(PV).await;
        h.node.topology = topology(&[1]);
        let (roots, pm) = peers_of(topology(&[1])).await;
        let mut governor = Governor::new(GovernorConfig::default());
        let mut rule = BootstrapPeersOnly::default();
        // A dial that never ends.
        let in_flight = HashSet::from([addr(3)]);
        for _ in 0..2 {
            h.node
                .follow_bootstrap_peers_rule(
                    &mut rule,
                    GenesisSyncState::PreSyncing,
                    &pm,
                    &roots,
                    &mut governor,
                    &in_flight,
                )
                .await;
            assert_eq!(h.node.ledger_halted(), None);
        }
        let mut at = Instant::now();
        while rule.step(true, false, at) != Change::TimedOut {
            at += TICK;
        }
        h.node
            .follow_bootstrap_peers_rule(
                &mut rule,
                GenesisSyncState::Syncing,
                &pm,
                &roots,
                &mut governor,
                &in_flight,
            )
            .await;
        let reason = h.node.ledger_halted().expect("the node halts");
        assert!(reason.contains("within 15 minutes"), "{reason}");
        assert!(reason.contains("Restart the node"), "{reason}");
    });
}
