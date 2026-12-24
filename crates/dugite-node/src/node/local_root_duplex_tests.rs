//! A connection a local root opened to us IS that local root.
//!
//! cardano-node binds every outbound initiator-and-responder socket to its
//! listen address (ouroboros-network 2.1.1.0 `ConnectionManager/Core.hs`
//! L1477-1490), so the accepting side sees the neighbour under the address its
//! topology names, and the governor never churns it. These tests run both
//! nodes' lifecycle managers over real loopback TCP connections.

use super::client_error_tests::Log;
use super::connection_lifecycle::{ConnectError, ConnectionLifecycleManager};
use super::networking::{LocalRootGroupInfo, NodePeerManager, PeerManagerConfig};
use super::peer_connection::PeerConnection;
use super::{
    accept_n2n, bind_n2n_listener, charge_failed_connect, dial_failed, outbound_pairing_addr,
};
use crate::config::DiffusionMode;
use crate::topology::LocalRootGroup;
use dugite_network::peer::governor::{
    Governor, GovernorAction, GovernorConfig, LocalRootGroupTarget,
};
use dugite_network::peer::manager::{PeerSource, PeerState};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

const MAGIC: u64 = 764_824_073;

/// One node: its N2N listener, lifecycle manager, peer manager and governor.
struct TestNode {
    listener: tokio::net::TcpListener,
    addr: SocketAddr,
    lc: ConnectionLifecycleManager,
    pm: NodePeerManager,
    governor: Governor,
}

impl TestNode {
    /// A node listening on loopback, its outbound connections bound as
    /// `Node::run` binds them.
    fn new() -> Self {
        let listener = bind_n2n_listener("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut lc = ConnectionLifecycleManager::new_for_test();
        if let Some(local) = outbound_pairing_addr(DiffusionMode::InitiatorAndResponder, addr) {
            lc.set_local_listen_addr(local);
        }
        Self {
            listener,
            addr,
            lc,
            pm: NodePeerManager::new(PeerManagerConfig::default()),
            governor: Governor::new(GovernorConfig::default()),
        }
    }

    fn add_local_root(&mut self, addr: SocketAddr) {
        self.add_root(addr, false);
    }

    fn add_root(&mut self, addr: SocketAddr, behind_firewall: bool) {
        self.pm.add_local_root_group(LocalRootGroupInfo {
            name: "neighbour".into(),
            addrs: vec![addr],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall,
            trustable: true,
        });
    }

    /// Dial `to` and register the connection on both nodes.
    async fn dial(&mut self, to: &mut TestNode) {
        let accept = async {
            let (stream, peer) = accept_n2n(&to.listener).await.unwrap();
            let conn = PeerConnection::accept(stream, peer, MAGIC, false, false)
                .await
                .unwrap();
            (peer, conn)
        };
        let (dialled, (peer, conn)) =
            tokio::join!(self.lc.promote_to_warm(to.addr, &mut self.pm), accept);
        dialled.unwrap();
        to.lc
            .register_inbound_connection(peer, conn, 1.0, &mut to.pm)
            .await
            .unwrap();
    }

    /// The governor's decisions at `now`, on the inputs `Node::run` gives it.
    fn decide(&mut self, now: Instant) -> Vec<GovernorAction> {
        let groups: Vec<LocalRootGroupTarget> = self
            .pm
            .local_root_groups()
            .iter()
            .map(|g| LocalRootGroupTarget {
                members: g.addrs.iter().copied().collect(),
                warm_valency: g.warm_valency,
                hot_valency: g.hot_valency,
            })
            .collect();
        let fresh = self.pm.fresh_inbound_set(now);
        self.governor.compute_actions_with_blp_at(
            now,
            &self.pm.inner,
            &groups,
            &Default::default(),
            &fresh,
            None,
            &Default::default(),
        )
    }

    /// Carry out `actions` on connections this node already has, as the run loop does.
    /// The peer it would dial is returned for the test to dial.
    async fn carry_out(&mut self, actions: Vec<GovernorAction>) -> Option<SocketAddr> {
        let mut to_dial = None;
        for action in actions {
            match action {
                GovernorAction::PromoteToWarm(a) => {
                    self.governor.promotion_cold_completed(&a);
                    if self.lc.may_dial(&a, &self.pm) {
                        to_dial = Some(a);
                    } else {
                        self.lc.handle_governor_action(action, &mut self.pm).await;
                    }
                }
                GovernorAction::PromoteToHot(a) => {
                    self.lc.handle_governor_action(action, &mut self.pm).await;
                    self.governor.promotion_warm_completed(&a);
                }
                other => self.lc.handle_governor_action(other, &mut self.pm).await,
            }
        }
        to_dial
    }
}

/// Two nodes, each the other's only local root. The neighbour dials us; our
/// governor then runs through the 15 min inbound maturation and past its
/// 3300 s hot churn. It never demotes the neighbour, whose link stays up.
#[tokio::test(flavor = "multi_thread")]
async fn churn_never_tears_down_the_link_a_local_root_opened() {
    let mut us = TestNode::new();
    let mut neighbour = TestNode::new();
    us.add_local_root(neighbour.addr);
    neighbour.add_local_root(us.addr);
    let start = Instant::now();

    neighbour.dial(&mut us).await;
    let us_addr = us.addr;
    neighbour
        .lc
        .promote_to_hot(us_addr, &mut neighbour.pm)
        .await
        .unwrap();

    let mut demoted = Vec::new();
    for secs in [2, 4, 901, 903, 3301, 3303] {
        let now = start + Duration::from_secs(secs);
        let actions = us.decide(now);
        demoted.extend(actions.iter().filter_map(|a| match a {
            GovernorAction::DemoteToWarm(p) | GovernorAction::DemoteToCold(p) => Some((secs, *p)),
            _ => None,
        }));
        if let Some(addr) = us.carry_out(actions).await {
            assert_eq!(addr, neighbour.addr);
            us.dial(&mut neighbour).await;
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    neighbour
        .lc
        .cleanup_dead_connections(&mut neighbour.pm)
        .await;

    assert_eq!(
        demoted,
        vec![],
        "the governor demoted the local root's link"
    );
    assert_eq!(
        neighbour.pm.inner.get_peer(&us_addr).map(|p| p.state),
        Some(PeerState::Hot),
        "the neighbour lost its hot link to us"
    );
    assert_eq!(us.lc.connected_addrs(), vec![neighbour.addr]);
    assert_eq!(us.lc.connection_count(), 1, "one duplex connection");
    assert_eq!(
        us.pm.inner.get_peer(&neighbour.addr).map(|p| p.state),
        Some(PeerState::Hot),
        "the inbound link serves as our hot local root"
    );
}

/// A local root behind a firewall is never dialled: its promotion fails until it has
/// dialled us, and uses its connection then.
#[tokio::test(flavor = "multi_thread")]
async fn a_root_behind_a_firewall_is_used_when_it_dials_us_and_never_dialled() {
    let mut us = TestNode::new();
    let mut neighbour = TestNode::new();
    us.add_root(neighbour.addr, true);
    neighbour.add_local_root(us.addr);
    let actions = us.decide(Instant::now());
    let promote = GovernorAction::PromoteToWarm(neighbour.addr);
    assert!(actions.contains(&promote), "{actions:?}");
    assert_eq!(us.carry_out(actions).await, None, "not dialled");
    // Nor by any other way to promote it.
    assert!(us
        .lc
        .promote_to_warm(neighbour.addr, &mut us.pm)
        .await
        .is_err());
    let dialled = tokio::time::timeout(Duration::from_millis(300), neighbour.listener.accept());
    assert!(dialled.await.is_err(), "nobody dials it");
    let peer = us.pm.inner.get_peer(&neighbour.addr).unwrap();
    assert_eq!(peer.state, PeerState::Cold);
    assert_eq!(peer.failure_count, 1, "tried again later");

    // The delay has passed.
    let peer = us.pm.inner.get_peer_mut(&neighbour.addr).unwrap();
    peer.next_connect_after = None;
    let neighbour_addr = neighbour.addr;
    neighbour.dial(&mut us).await;
    let start = Instant::now();
    for secs in [0, 2, 4] {
        let actions = us.decide(start + Duration::from_secs(secs));
        assert_eq!(us.carry_out(actions).await, None);
    }
    let peer = us.pm.inner.get_peer(&neighbour_addr).unwrap();
    assert_eq!(peer.state, PeerState::Hot);
    assert_eq!(us.lc.connection_count(), 1, "its own connection");
}

/// After the link is closed, a redial still comes from the listen address:
/// closed N2N sockets leave no TIME_WAIT holding the port pair, as
/// cardano-node's `SO_LINGER` 0 ensures (`Socket.hs` L160-167).
#[tokio::test]
async fn a_redial_after_a_close_comes_from_the_listen_address() {
    let mut us = TestNode::new();
    let mut neighbour = TestNode::new();
    for closed_by_dialler in [true, false] {
        neighbour.dial(&mut us).await;
        assert_eq!(us.lc.connected_addrs(), vec![neighbour.addr]);
        let (first, second) = if closed_by_dialler {
            (&mut neighbour, &mut us)
        } else {
            (&mut us, &mut neighbour)
        };
        for mut c in first.lc.drain_connections() {
            c.shutdown().await;
        }
        for mut c in second.lc.drain_connections() {
            c.shutdown().await;
        }
    }
    us.dial(&mut neighbour).await;
    assert_eq!(neighbour.lc.connected_addrs(), vec![us.addr]);
}

/// A local root that accepts TCP but never answers the handshake does not hold
/// the address pair once we give up on it: the redial succeeds at once.
///
/// This fails on macOS when the socket closes normally (`EADDRINUSE` for about
/// 60 s). A default Linux (TCP timestamps on) may pass even then; there
/// `connect_from_resets_on_close_before_any_handshake` is the guard.
#[tokio::test]
async fn a_redial_after_a_handshake_timeout_comes_from_the_listen_address() {
    let us = TestNode::new();
    let neighbour = TestNode::new();
    let dial = || PeerConnection::connect(neighbour.addr, MAGIC, false, false, None, Some(us.addr));

    let (hung, silent) = tokio::join!(dial(), accept_n2n(&neighbour.listener));
    let (_silent, peer) = silent.unwrap();
    assert_eq!(peer, us.addr);
    assert!(hung.is_err(), "nobody answered the handshake");
    // Let the aborted mux task drop the socket.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let accept = async {
        let accepted = accept_n2n(&neighbour.listener);
        let (stream, peer) = tokio::time::timeout(Duration::from_secs(5), accepted)
            .await
            .expect("the redial did not reach the neighbour")
            .unwrap();
        let conn = PeerConnection::accept(stream, peer, MAGIC, false, false).await;
        (peer, conn)
    };
    let ((), (peer, _conn)) = tokio::join!(
        async { dial().await.map(drop).expect("redial at once") },
        accept
    );
    assert_eq!(peer, us.addr);
}

/// Our dial to a root that dialled us first fails on the address pair its
/// connection holds. That is not the root's failure; a dial nobody answers is.
#[tokio::test]
async fn losing_the_dial_to_a_root_that_dialled_us_is_no_failure() {
    let mut us = TestNode::new();
    let mut neighbour = TestNode::new();
    us.add_local_root(neighbour.addr);
    neighbour.dial(&mut us).await;

    let gone = bind_n2n_listener("127.0.0.1:0".parse().unwrap()).unwrap();
    let gone_addr = gone.local_addr().unwrap();
    drop(gone);
    us.add_local_root(gone_addr);

    for (addr, failures) in [(neighbour.addr, 0), (gone_addr, 1)] {
        let dial = PeerConnection::connect(addr, MAGIC, false, false, None, Some(us.addr));
        assert!(dial.await.is_err());
        charge_failed_connect(Some(&us.lc), &mut us.pm, &addr);
        assert_eq!(
            us.pm.inner.get_peer(&addr).map(|p| p.failure_count),
            Some(failures),
            "{addr}"
        );
    }
}

/// A connection we open as initiator only has no responder to pair with, so
/// it does not claim our listen address (`Core.hs` L1481-1489 binds only for
/// `InitiatorAndResponderDiffusionMode`).
#[tokio::test]
async fn an_initiator_only_connection_does_not_bind_the_listen_address() {
    let us = TestNode::new();
    let neighbour = TestNode::new();
    for (initiator_only, bound) in [(true, false), (false, true)] {
        let accept = async {
            let (stream, peer) = accept_n2n(&neighbour.listener).await.unwrap();
            let conn = PeerConnection::accept(stream, peer, MAGIC, false, false).await;
            (peer, conn)
        };
        let (out, (peer, _conn)) = tokio::join!(
            PeerConnection::connect(
                neighbour.addr,
                MAGIC,
                initiator_only,
                false,
                None,
                Some(us.addr),
            ),
            accept
        );
        out.unwrap();
        assert_eq!(peer == us.addr, bound, "initiator_only={initiator_only}");
    }
}

/// Every accepted socket resets on close: cardano-node sets `SO_LINGER` 0 on
/// the listener (`Diffusion/Utils.hs` `withSockets` runs `configureSocket`),
/// and on Linux an accepted socket inherits it.
#[tokio::test]
async fn an_accepted_socket_resets_on_close() {
    let us = TestNode::new();
    let (_dialled, accepted) = tokio::join!(
        tokio::net::TcpStream::connect(us.addr),
        accept_n2n(&us.listener)
    );
    let (stream, _) = accepted.unwrap();
    assert_eq!(
        socket2::SockRef::from(&stream).linger().unwrap(),
        Some(Duration::ZERO)
    );
}

/// A root that dials us from its listen address and never starts the
/// handshake does not block our own dial to it once we give up on it.
///
/// Like the test above for our own dial, this can pass on a default Linux
/// without the fix; `an_accepted_socket_resets_on_close` is the guard there.
#[tokio::test]
async fn a_root_that_went_silent_can_be_dialled_at_once() {
    let us = TestNode::new();
    let neighbour = TestNode::new();
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.set_reuseport(true).unwrap();
    socket.bind(neighbour.addr).unwrap();
    let (_silent, accepted) = tokio::join!(socket.connect(us.addr), accept_n2n(&us.listener));
    let (stream, peer) = accepted.unwrap();
    assert_eq!(peer, neighbour.addr);
    let timed_out = PeerConnection::accept(stream, peer, MAGIC, false, false).await;
    assert!(timed_out.is_err(), "nobody started the handshake");
    // Let the aborted mux task drop the socket.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let accept = async {
        let accepted = accept_n2n(&neighbour.listener);
        let (stream, peer) = tokio::time::timeout(Duration::from_secs(5), accepted)
            .await
            .expect("our dial did not reach the root")
            .unwrap();
        let conn = PeerConnection::accept(stream, peer, MAGIC, false, false).await;
        (peer, conn)
    };
    let dial = PeerConnection::connect(neighbour.addr, MAGIC, false, false, None, Some(us.addr));
    let ((), (peer, _conn)) = tokio::join!(
        async { dial.await.map(drop).expect("a dial at once") },
        accept
    );
    assert_eq!(peer, us.addr);
}

/// The line gives the count and the wait that the governor goes by, the random
/// part included: a wait computed a second time would differ.
#[track_caller]
pub(super) fn assert_gives_the_wait(
    line: &str,
    pm: &NodePeerManager,
    addr: SocketAddr,
    failures: u32,
) {
    let field = |name: &str| {
        let (_, rest) = line
            .split_once(&format!("{name}="))
            .unwrap_or_else(|| panic!("no {name}: {line}"));
        rest.split(' ').next().unwrap().to_owned()
    };
    let peer = pm.inner.get_peer(&addr).unwrap();
    assert_eq!(peer.failure_count, failures);
    assert_eq!(field("failures"), failures.to_string(), "{line}");
    let left = peer
        .next_connect_after
        .unwrap()
        .saturating_duration_since(Instant::now())
        .as_secs_f64();
    let said: f64 = field("delay_secs").parse().unwrap();
    // Read a little later than logged, and logged to a tenth.
    assert!((-0.06..1.0).contains(&(said - left)), "{left}: {line}");
}

/// The wait after a failed dial grows to 160 s. The log says so, or the node looks
/// as if it had given the root up.
#[test]
fn a_failed_dial_of_a_local_root_logs_the_wait() {
    let mut pm = NodePeerManager::new(PeerManagerConfig::default());
    let roots: Vec<SocketAddr> = (1..=7)
        .map(|n| format!("192.0.2.{n}:3001").parse().unwrap())
        .collect();
    let access_points: Vec<_> = roots
        .iter()
        .map(|a| serde_json::json!({ "address": a.ip().to_string(), "port": a.port() }))
        .collect();
    let groups = serde_json::json!([{ "accessPoints": access_points, "advertise": false }]);
    pm.set_local_root_flags(&serde_json::from_value::<Vec<LocalRootGroup>>(groups).unwrap());

    let (log, _guard) = Log::capture();
    for (before, &addr) in (0..).zip(&roots) {
        pm.inner.add_peer(addr, PeerSource::Topology);
        pm.inner.get_peer_mut(&addr).unwrap().failure_count = before;
        dial_failed(None, &mut pm, &addr, &ConnectError::Io("refused".into()));
        let lines = log.lines_with(&format!("addr={addr} "));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("could not connect to a local root: refused"));
        assert_gives_the_wait(&lines[0], &pm, addr, before + 1);
    }
}

/// A root that has to dial us, and has not yet, is looked at again after the same
/// wait as one whose dial failed.
#[tokio::test]
async fn waiting_for_a_local_root_logs_the_wait() {
    let mut us = TestNode::new();
    let addr: SocketAddr = "192.0.2.1:3001".parse().unwrap();
    us.add_root(addr, true);
    let (log, _guard) = Log::capture();
    us.lc
        .handle_governor_action(GovernorAction::PromoteToWarm(addr), &mut us.pm)
        .await;
    let lines = log.lines_with("waiting for a local root");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_gives_the_wait(&lines[0], &us.pm, addr, 1);
}

/// So does a connection that we close because of the peer, and one that dies.
#[tokio::test]
async fn a_lost_connection_logs_the_wait() {
    let mut us = TestNode::new();
    let mut closed = TestNode::new();
    let mut dead = TestNode::new();
    for neighbour in [&mut closed, &mut dead] {
        us.add_local_root(neighbour.addr);
        us.dial(neighbour).await;
    }
    let (log, _guard) = Log::capture();

    let number = us.lc.connection_numbers(closed.addr)[0];
    assert!(us.lc.fail_connection(closed.addr, number, &mut us.pm).await);
    let lines = log.lines_with("lost the connection to a peer that we used");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_gives_the_wait(&lines[0], &us.pm, closed.addr, 1);

    dead.lc
        .disconnect_failed(us.addr, &mut dead.pm)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while us.lc.has_connection(&dead.addr) {
            tokio::time::sleep(Duration::from_millis(10)).await;
            us.lc.cleanup_dead_connections(&mut us.pm).await;
        }
    })
    .await
    .expect("the connection dies");
    let lines = log.lines_with("removed dead connection (last to peer)");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_gives_the_wait(&lines[0], &us.pm, dead.addr, 1);
}
