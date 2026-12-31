//! An inbound connection the peer does not use is closed.
//!
//! cardano-node starts a 5 s timer (`defaultProtocolIdleTimeout`,
//! ouroboros-network 2.1.1.0 `ConnectionManager/Core.hs` L279-280) when a
//! connection is accepted and whenever the last responder on it ends
//! (`InboundGovernor.hs`, `RemoteIdle`). If it expires and we do not use the
//! connection ourselves, the connection is closed (`CommitRemote`,
//! `releaseInboundConnection`). These tests run the real `Node::run` and connect
//! to its listener over TCP.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use dugite_network::peer::governor::GovernorAction;
use dugite_network::peer::manager::PeerState;
use dugite_network::protocol::chainsync::server::ChainSyncServer;
use dugite_network::protocol::{
    PROTOCOL_N2N_KEEPALIVE as KEEPALIVE, PROTOCOL_N2N_PEERSHARING as PEERSHARING,
};
use dugite_network::{
    BlockLookupError, BlockProvider, ChainFollower, ChainUpdate, Intersection, MuxChannel,
    ServedBlock, TipInfo,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use super::connection_lifecycle::{keepalive_server_task, ConnectionLifecycleManager};
use super::handshake_reply_tests::{frame, n2n_data, proposal, propose_to, MAGIC};
use super::networking::{LocalRootGroupInfo, NodePeerManager, PeerManagerConfig};
use super::peer_connection::{PeerConnection, ServerProtocolOutcome, ServerProtocolTaskFn};
use crate::accept_limit::InboundConnections;
use crate::config::{AcceptedConnectionsLimit, NodeConfig};

pub(super) const PING: [u8; 3] = [0x82, 0x00, 0x07];
pub(super) const PONG: [u8; 3] = [0x82, 0x01, 0x07];
const KEEPALIVE_DONE: [u8; 2] = [0x81, 0x02];
const REQUEST_NEXT: [u8; 2] = [0x81, 0x00];
const AWAIT_REPLY: [u8; 2] = [0x81, 0x01];
const FIND_INTERSECT: [u8; 3] = [0x82, 0x04, 0x80];
const CHAINSYNC_DONE: [u8; 2] = [0x81, 0x07];
const BLOCKFETCH_DONE: [u8; 2] = [0x81, 0x01];
const TXSUBMISSION_INIT: [u8; 2] = [0x81, 0x06];
const TXSUBMISSION_DONE: [u8; 2] = [0x81, 0x04];
const PEERSHARING_DONE: [u8; 2] = [0x81, 0x02];
/// `MsgShareRequest` for the 8 peers we always ask for.
const SHARE_REQUEST: [u8; 3] = [0x82, 0x00, 0x08];

/// Longer than the idle timeout and the governor tick that enforces it.
const QUIET: Duration = Duration::from_secs(10);

/// Only bounds a failure: a connection still open after this is not going to be
/// closed for being idle.
const CLOSE_LIMIT: Duration = Duration::from_secs(40);

/// Run a node with no configured peers and at most `hard_limit` inbound
/// connections, and `peers` against its listen address and network magic.
fn with_node<F, Fut>(name: &'static str, hard_limit: u32, idle_timeout: Option<f64>, peers: F)
where
    F: FnOnce(SocketAddr, u64) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()>,
{
    let configure = move |config: &mut NodeConfig| {
        config.accepted_connections_limit = Some(AcceptedConnectionsLimit {
            hard_limit,
            soft_limit: hard_limit,
            delay: 0.0,
        });
        if let Some(secs) = idle_timeout {
            config.protocol_idle_timeout = secs;
        }
    };
    super::handshake_reply_tests::with_node(name, configure, move |node| {
        peers(node.n2n, node.magic)
    });
}

/// Connect to the node, waiting for its listener to come up.
pub(super) async fn connect(addr: SocketAddr, magic: u64, initiator_only: bool) -> PeerConnection {
    let start = Instant::now();
    loop {
        match PeerConnection::connect(addr, magic, initiator_only, false, None, None).await {
            Ok(conn) => return conn,
            Err(e) if start.elapsed() > Duration::from_secs(60) => panic!("no connection: {e}"),
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// Whether the node leaves a new connection, on which nothing is sent, open for `time`.
async fn stays_open(node: SocketAddr, time: Duration) -> bool {
    match tokio::net::TcpStream::connect(node).await {
        Ok(mut stream) => super::handshake_reply_tests::open_after(&mut stream, time).await,
        // Closed before `connect` had returned.
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => false,
        Err(e) => panic!("{e}"),
    }
}

/// How long the node leaves `conn` open from now, up to `limit`.
async fn open_for(conn: &PeerConnection, limit: Duration) -> Option<Duration> {
    let start = Instant::now();
    while start.elapsed() < limit {
        if !conn.is_alive() {
            return Some(start.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    None
}

pub(super) async fn recv(channel: &mut MuxChannel) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(20), channel.recv())
        .await
        .expect("an answer in time")
        .expect("an open connection")
}

/// Answer the pings of our clients, one after the other, as a node does.
pub(super) fn answer_pings(remote: &mut PeerConnection) {
    let mut channel = remote.keepalive_server_channel.take().unwrap();
    tokio::spawn(async move {
        while dugite_network::KeepAliveServer::run(&mut channel)
            .await
            .is_ok()
        {}
    });
}

/// Wait until our governor has given the peer up: our clients have ended.
pub(super) async fn given_up(
    lc: &mut ConnectionLifecycleManager,
    pm: &mut NodePeerManager,
    peer: SocketAddr,
) {
    let start = Instant::now();
    while pm.is_established(&peer) {
        assert!(start.elapsed() < Duration::from_secs(20), "not given up");
        tokio::time::sleep(Duration::from_millis(5)).await;
        lc.cleanup_dead_connections(pm).await;
    }
}

async fn ping(keepalive: &mut MuxChannel) {
    keepalive.send(PING.to_vec()).await.unwrap();
    assert_eq!(recv(keepalive).await, PONG);
}

/// A silent peer holds the node's only inbound slot. An honest peer waits in the
/// listen queue, as with cardano-node, and gets in once the silent one is closed.
/// (The callers set a longer idle timeout, so that the slot is seen to be taken
/// first on a loaded machine too.)
async fn silent_peer_frees_its_slot(addr: SocketAddr, magic: u64, initiator_only: bool) {
    let silent = connect(addr, magic, initiator_only).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let waiting = tokio::spawn(connect(addr, magic, true));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        !waiting.is_finished(),
        "the silent peer does not hold the only slot"
    );
    assert!(silent.is_alive(), "closed before the idle timeout");

    let closed = open_for(&silent, CLOSE_LIMIT).await;
    assert!(closed.is_some(), "a silent peer keeps its slot");

    let mut honest = waiting.await.unwrap();
    let mut keepalive = honest.keepalive_client_channel.take().unwrap();
    ping(&mut keepalive).await;
}

/// The one place is free again after a handshake that failed, and after one that the peer
/// never began (it has 10 s). A place that is lost is never accepted into again.
#[test]
fn a_handshake_that_fails_or_never_comes_gives_the_place_back() {
    let one = |config: &mut NodeConfig| {
        config.accepted_connections_limit = Some(AcceptedConnectionsLimit {
            hard_limit: 1,
            soft_limit: 1,
            delay: 0.0,
        });
        config.max_inbound_per_ip = 1;
        config.per_ip_rate_limit_n2n = 0;
    };
    super::handshake_reply_tests::with_node("failed_handshakes", one, |node| async move {
        connect(node.n2n, node.magic, true).await.shutdown().await;
        for _ in 0..3 {
            let other_network = node.magic + 1;
            let refused =
                PeerConnection::connect(node.n2n, other_network, true, false, None, None).await;
            assert!(refused.is_err(), "another network");
        }
        connect(node.n2n, node.magic, true).await.shutdown().await;

        let mut silent = tokio::net::TcpStream::connect(node.n2n).await.unwrap();
        let time = Duration::from_secs(2);
        let open = super::handshake_reply_tests::open_after(&mut silent, time).await;
        assert!(open, "it has the one place");
        connect(node.n2n, node.magic, true).await;
        let time = Duration::from_millis(100);
        let open = super::handshake_reply_tests::open_after(&mut silent, time).await;
        assert!(!open, "another got in beside it");
    });
}

#[test]
fn a_silent_initiator_only_peer_frees_its_slot() {
    with_node("silent_initiator_only", 1, Some(10.0), |addr, magic| {
        silent_peer_frees_its_slot(addr, magic, true)
    });
}

/// Offering a duplex connection, which we did not ask for, does not keep it.
#[test]
fn a_silent_duplex_peer_frees_its_slot() {
    with_node("silent_duplex", 1, Some(10.0), |addr, magic| {
        silent_peer_frees_its_slot(addr, magic, false)
    });
}

/// The slot of a connection that ends before it is registered, or whose mux ends
/// after it, is free again. A slot that is lost is never accepted into again.
#[tokio::test]
async fn a_connection_that_is_refused_or_dies_frees_its_slot() {
    let inbound = InboundConnections::default();

    let (remote, peer, mut conn) = connection(true).await;
    conn.count_as_inbound(inbound.slot(peer, false).unwrap());
    drop(remote);
    let ended = conn.mux_ended();
    tokio::time::timeout(Duration::from_secs(20), ended.cancelled())
        .await
        .expect("the mux ends with the connection");
    assert_eq!(inbound.count(), 1, "not registered yet");
    let mut lc = ConnectionLifecycleManager::new_for_test();
    let mut pm = NodePeerManager::new(PeerManagerConfig::default());
    lc.register_inbound_connection(peer, conn, 1.0, &mut pm)
        .await
        .expect_err("a closed connection is not registered");
    assert_eq!(inbound.count(), 0, "refused");
    assert_eq!(inbound.held_by(peer.ip()), 0, "refused");

    let (remote, peer, mut conn) = connection(true).await;
    conn.count_as_inbound(inbound.slot(peer, false).unwrap());
    let ended = conn.mux_ended();
    let mut net = registered((), peer, conn).await;
    assert_eq!(inbound.count(), 1, "registered");
    drop(remote);
    tokio::time::timeout(Duration::from_secs(20), ended.cancelled())
        .await
        .expect("the mux ends with the connection");
    net.lc.cleanup_dead_connections(&mut net.pm).await;
    assert!(!net.lc.has_connection(&peer));
    assert_eq!(inbound.count(), 0, "dead");
    assert_eq!(inbound.held_by(peer.ip()), 0, "dead");
}

/// An address holds its connections after the handshake too, and gets the place of one
/// that has ended.
#[test]
fn an_address_holds_no_more_connections_than_the_limit() {
    let two_each = |config: &mut NodeConfig| {
        config.max_inbound_per_ip = 2;
        config.per_ip_rate_limit_n2n = 1000;
        // Longer than the test: only its own closes free a place.
        config.protocol_idle_timeout = 600.0;
    };
    super::handshake_reply_tests::with_node("per_address", two_each, |node| async move {
        // Whether the node leaves a new connection open, and does not close it unread.
        let let_in = || async { stays_open(node.n2n, Duration::from_secs(2)).await };
        let first = connect(node.n2n, node.magic, true).await;
        let mut second = connect(node.n2n, node.magic, true).await;
        for _ in 0..3 {
            assert!(!let_in().await, "a third connection");
        }
        assert!(first.is_alive() && second.is_alive());

        second.shutdown().await;
        let start = Instant::now();
        while !let_in().await {
            assert!(start.elapsed() < CLOSE_LIMIT, "the place is not given back");
        }
        assert!(first.is_alive());
    });
}

#[tokio::test(start_paused = true)]
async fn a_flood_of_refused_connections_writes_one_line() {
    let _one = super::forge_clock_tests::one_log_test_at_a_time().await;
    let (log, _guard) = super::forge_clock_tests::capture_logs();
    let lines = || log.lines_with("refused one");
    let refused = std::sync::atomic::AtomicU64::new(0);
    let mut refusals = crate::accept_limit::Refusals::default();
    for n in 0..10_000u32 {
        // From one address, and from many.
        let ip = std::net::Ipv4Addr::from_bits(0x0a00_0000 + n / 2);
        refusals.note((ip, 3001).into(), "PerIpRateLimitN2n", &refused);
    }
    assert_eq!(lines().len(), 1);
    let hint = crate::accept_limit::MANY_PEERS_BEHIND_ONE_ADDRESS;
    assert!(lines()[0].contains(hint), "{:?}", lines());
    assert_eq!(refused.load(std::sync::atomic::Ordering::Relaxed), 10_000);

    tokio::time::advance(Duration::from_secs(60)).await;
    refusals.note(
        "192.0.2.1:3001".parse().unwrap(),
        "MaxInboundPerIp",
        &refused,
    );
    assert_eq!(lines().len(), 2);
    assert!(lines()[1].contains("left_out=9999"), "{:?}", lines());
}

/// The address of a local root holds as many connections as it opens.
#[test]
fn a_local_root_is_exempt_from_the_limit_per_address() {
    super::empty_topology_tests::with_hang_guard("local_root_per_address", || async {
        let one_each = |config: &mut NodeConfig| {
            config.max_inbound_per_ip = 1;
            config.per_ip_rate_limit_n2n = 1;
            config.protocol_idle_timeout = 600.0;
        };
        let (mut h, node) = super::handshake_reply_tests::node_without_peers(one_each).await;
        // Nothing listens there: only the address matters.
        let topology = r#"{ "localRoots": [ {
            "accessPoints": [ { "address": "127.0.0.1", "port": 1 } ],
            "advertise": false, "trustable": false, "valency": 1
        } ], "publicRoots": [] }"#;
        std::fs::write(&h.node.topology_path, topology).unwrap();
        h.node.topology = crate::topology::Topology::load(&h.node.topology_path).unwrap();
        let peer = async {
            let _first = connect(node.n2n, node.magic, true).await;
            let mut held = Vec::new();
            let start = Instant::now();
            // The first ones may come before the node has read its local roots.
            while held.len() < 3 {
                assert!(start.elapsed() < CLOSE_LIMIT, "{} are held", held.len());
                let mut stream = match tokio::net::TcpStream::connect(node.n2n).await {
                    Ok(stream) => stream,
                    // One of those, closed before `connect` had returned.
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                    Err(e) => panic!("{e}"),
                };
                let time = Duration::from_secs(1);
                if super::handshake_reply_tests::open_after(&mut stream, time).await {
                    held.push(stream);
                }
            }
        };
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = peer => {}
        }
    });
}

/// The timer starts again when the peer's last mini-protocol ends.
#[test]
fn a_peer_that_ends_its_protocols_is_closed() {
    with_node("ended_protocols", 8, None, |addr, magic| async move {
        let mut peer = connect(addr, magic, true).await;
        let mut keepalive = peer.keepalive_client_channel.take().unwrap();
        ping(&mut keepalive).await;
        assert_eq!(open_for(&peer, QUIET).await, None, "closed while in use");
        keepalive.send(KEEPALIVE_DONE.to_vec()).await.unwrap();
        let closed = open_for(&peer, CLOSE_LIMIT)
            .await
            .expect("a peer that has ended its protocols keeps its slot");
        assert!(closed >= Duration::from_secs(4), "closed after {closed:?}");
    });
}

/// A peer that waits for our next block, and one that only runs KeepAlive, are
/// quiet but in use.
#[test]
fn quiet_peers_that_use_us_stay() {
    with_node("quiet_peers", 8, None, |addr, magic| async move {
        let mut follower = connect(addr, magic, true).await;
        let mut chainsync = follower.chainsync_client_channel.take().unwrap();
        for step in 0.. {
            assert!(step < 100, "the follower never reached the tip");
            chainsync.send(REQUEST_NEXT.to_vec()).await.unwrap();
            if recv(&mut chainsync).await == AWAIT_REPLY {
                break;
            }
        }
        let mut pinger = connect(addr, magic, true).await;
        let mut keepalive = pinger.keepalive_client_channel.take().unwrap();
        ping(&mut keepalive).await;

        assert_eq!(open_for(&follower, QUIET).await, None, "the follower");
        assert!(pinger.is_alive(), "the KeepAlive-only peer");
        ping(&mut keepalive).await;
    });
}

/// `ProtocolIdleTimeout` in the config file sets the time.
#[test]
fn protocol_idle_timeout_is_configurable() {
    with_node("configured", 8, Some(3600.0), |addr, magic| async move {
        let silent = connect(addr, magic, true).await;
        assert_eq!(open_for(&silent, QUIET).await, None);
    });
}

/// Our node, with a connection that a peer opened to it.
struct Accepted<Remote = PeerConnection> {
    lc: ConnectionLifecycleManager,
    pm: NodePeerManager,
    peer: SocketAddr,
    remote: Remote,
}

/// What becomes of a connection.
#[derive(Debug, PartialEq)]
enum End {
    /// We close it, for being idle.
    Idle(u64),
    /// It fails.
    Dead(u64),
    Open,
}

/// Let `time` pass on the test clock and every task do what is due. The clock
/// is ours, the sockets are real.
pub(super) async fn pass(time: Duration) {
    tokio::time::pause();
    tokio::time::advance(time).await;
    tokio::time::resume();
    for _ in 0..4 {
        std::thread::sleep(Duration::from_micros(250));
        for _ in 0..70 {
            tokio::task::yield_now().await;
        }
    }
}

impl<Remote> Accepted<Remote> {
    /// Wait until `running` responders run and the peer has started `started`.
    #[track_caller]
    fn responders(
        &self,
        running: usize,
        started: u64,
    ) -> impl std::future::Future<Output = ()> + '_ {
        let at = std::panic::Location::caller();
        async move {
            let start = Instant::now();
            while self.lc.responders(&self.peer) != (running, started) {
                assert!(
                    start.elapsed() < Duration::from_secs(20),
                    "{at}: (running, started) is {:?}, not {:?}",
                    self.lc.responders(&self.peer),
                    (running, started)
                );
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
    }

    /// What becomes of the connection within `limit` seconds in which the peer
    /// sends nothing.
    async fn end(&mut self, limit: u64) -> End {
        for secs in 1..=limit {
            pass(Duration::from_secs(1)).await;
            self.lc.close_idle_connections(&mut self.pm).await;
            if !self.lc.has_connection(&self.peer) {
                return End::Idle(secs);
            }
            self.lc.cleanup_dead_connections(&mut self.pm).await;
            if !self.lc.has_connection(&self.peer) {
                return End::Dead(secs);
            }
        }
        End::Open
    }

    /// `secs` in which the peer only pings us, as cardano-node does.
    async fn pinged_for(&mut self, secs: u64, keepalive: &mut MuxChannel) {
        for _ in 0..secs / 10 {
            assert_eq!(self.end(10).await, End::Open);
            ping(keepalive).await;
        }
    }
}

/// Both ends of a new connection, and the address of the one that opened it.
pub(super) async fn connection(
    initiator_only: bool,
) -> (PeerConnection, SocketAddr, PeerConnection) {
    let magic = u64::from(MAGIC);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (remote, (peer, conn)) = tokio::join!(
        PeerConnection::connect(addr, magic, initiator_only, true, None, None),
        async {
            let (stream, peer) = listener.accept().await.unwrap();
            let conn = PeerConnection::accept(stream, peer, magic, false, true).await;
            (peer, conn.unwrap())
        }
    );
    (remote.unwrap(), peer, conn)
}

async fn accepted(initiator_only: bool) -> Accepted {
    let (remote, peer, conn) = connection(initiator_only).await;
    registered(remote, peer, conn).await
}

async fn registered<Remote>(
    remote: Remote,
    peer: SocketAddr,
    conn: PeerConnection,
) -> Accepted<Remote> {
    let mut lc = ConnectionLifecycleManager::new_for_test();
    let mut pm = NodePeerManager::new(PeerManagerConfig::default());
    lc.register_inbound_connection(peer, conn, 1.0, &mut pm)
        .await
        .unwrap();
    Accepted {
        lc,
        pm,
        peer,
        remote,
    }
}

/// A responder that does nothing until it is cancelled.
fn parked() -> ServerProtocolTaskFn {
    std::sync::Arc::new(|_channel, cancel| {
        Box::pin(async move {
            cancel.cancelled().await;
            ServerProtocolOutcome::Cancelled
        })
    })
}

/// Seconds of test clock until the remote end sees the connection closed, up
/// to `limit`. The clock is paused, the sockets are real.
pub(super) async fn closed_after(remote: &PeerConnection, limit: u64) -> Option<u64> {
    for secs in 0..=limit {
        if !remote.is_alive() {
            return Some(secs);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        std::thread::sleep(Duration::from_millis(1));
    }
    None
}

/// The first byte of a message and nothing more, in a state with no time limit
/// of its own (`BFIdle`, `StInit`, PeerSharing's `StIdle`) or a long one
/// (ChainSync's `StIdle`): it starts KeepAlive too (`EventStartOnDemand`,
/// network-mux 1.2.0.0 `Mux.hs` L750-756), whose 97 s close the connection.
#[tokio::test]
async fn a_message_begun_and_never_finished_is_given_97_seconds() {
    for protocol in ["chainsync", "blockfetch", "txsubmission", "peersharing"] {
        let mut net = accepted(true).await;
        let channel = match protocol {
            "chainsync" => net.remote.chainsync_client_channel.take(),
            "blockfetch" => net.remote.blockfetch_client_channel.take(),
            "txsubmission" => net.remote.txsubmission_client_channel.take(),
            _ => net.remote.peersharing_client_channel.take(),
        };
        // The head of a CBOR array of two.
        channel.expect(protocol).send(vec![0x82]).await.unwrap();
        net.responders(2, 1).await;
        tokio::time::pause();
        let closed = closed_after(&net.remote, 600).await;
        assert!(
            closed.is_some_and(|secs| (90..=110).contains(&secs)),
            "{protocol}: closed after {closed:?} s"
        );
        tokio::time::resume();
    }
}

/// The peer ends KeepAlive and leaves another mini-protocol waiting in a state
/// that has no time limit. cardano-node 11.2.4 keeps this connection, and so do
/// we: a responder is running, so it is not `RemoteIdle`, and the restarted
/// KeepAlive waits for a message or for another responder to start
/// (`StatusStartOnDemandAny`, network-mux 1.2.0.0 `Mux.hs` L966-970). Once one
/// starts, the 97 s count again.
#[tokio::test]
async fn ending_keepalive_ends_its_time_limit_as_in_cardano_node() {
    let mut net = accepted(true).await;
    let mut keepalive = net.remote.keepalive_client_channel.take().unwrap();
    ping(&mut keepalive).await;
    let blockfetch = net.remote.blockfetch_client_channel.take().unwrap();
    blockfetch.send(vec![0x82]).await.unwrap();
    net.responders(2, 2).await;
    keepalive.send(KEEPALIVE_DONE.to_vec()).await.unwrap();
    net.responders(1, 2).await;

    tokio::time::pause();
    for _ in 0..6 {
        assert_eq!(closed_after(&net.remote, 100).await, None);
        net.lc.close_idle_connections(&mut net.pm).await;
        assert!(net.lc.has_connection(&net.peer));
    }
    tokio::time::resume();

    let txsubmission = net.remote.txsubmission_client_channel.take().unwrap();
    txsubmission.send(vec![0x82]).await.unwrap();
    net.responders(3, 3).await;
    tokio::time::pause();
    let closed = closed_after(&net.remote, 600).await;
    assert!(
        closed.is_some_and(|secs| (90..=110).contains(&secs)),
        "closed after {closed:?} s"
    );
}

fn neighbour(peer: SocketAddr) -> LocalRootGroupInfo {
    LocalRootGroupInfo {
        name: "neighbour".into(),
        addrs: vec![peer],
        hot_valency: 1,
        warm_valency: 1,
        diffusion_mode: None,
        behind_firewall: false,
        trustable: true,
    }
}

/// Whether the sweep leaves a silent inbound peer's connection open.
async fn stays(local_root: bool, initiator_only: bool, promoted: bool) -> bool {
    let Accepted {
        mut lc,
        mut pm,
        peer,
        remote: _remote,
    } = accepted(initiator_only).await;
    lc.set_idle_timeout(Duration::ZERO);
    if local_root {
        pm.add_local_root_group(neighbour(peer));
    }
    if promoted {
        let warm = lc.promote_to_warm(peer, &mut pm).await;
        assert_eq!(warm.is_err(), initiator_only, "{warm:?}");
    }
    lc.close_idle_connections(&mut pm).await;
    assert_eq!(
        lc.inbound_connection_count(),
        usize::from(lc.has_connection(&peer))
    );
    lc.has_connection(&peer)
}

/// A connection our own governor uses is its to give up (`CommitRemote`
/// answers `KeepTr`), once it has promoted the peer. A local root is no exception.
#[tokio::test(flavor = "multi_thread")]
async fn an_idle_connection_that_we_use_stays() {
    assert!(!stays(false, false, false).await, "nobody uses it");
    assert!(stays(false, false, true).await, "promoted to warm");
    assert!(stays(true, false, true).await, "a local root");
    assert!(!stays(true, false, false).await, "one not promoted yet");
    assert!(
        !stays(true, true, true).await,
        "our clients cannot run on an initiator-only connection"
    );
}

/// Wait until `n` connections count as inbound.
async fn counted(inbound: &InboundConnections, n: usize, what: &str) {
    let start = Instant::now();
    while inbound.count() != n {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "{what}: {} count, not {n}",
            inbound.count()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// `connectionStateToCounters` (ouroboros-network 2.1.1.0
/// `ConnectionManager/Core.hs` L173-214), for a connection that we have opened.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_we_opened_counts_while_the_peer_uses_it_or_we_do_not() {
    let (ours, _, mut remote) = connection(false).await;
    let addr = ours.addr;
    let mut lc = ConnectionLifecycleManager::new_for_test();
    let mut pm = NodePeerManager::new(PeerManagerConfig::default());
    let inbound = InboundConnections::default();
    lc.set_inbound_connections(inbound.clone());
    answer_pings(&mut remote);
    lc.register_warm_connection(addr, ours, 1.0, &mut pm)
        .await
        .unwrap();
    assert_eq!(inbound.count(), 0, "OutboundDupState");

    let mut keepalive = remote.keepalive_client_channel.take().unwrap();
    ping(&mut keepalive).await;
    counted(&inbound, 1, "DuplexState").await;
    assert_eq!(inbound.held_by(addr.ip()), 1);
    assert_eq!(lc.inbound_tally(), [1; 3]);
    keepalive.send(KEEPALIVE_DONE.to_vec()).await.unwrap();
    counted(&inbound, 0, "OutboundDupState again").await;

    ping(&mut keepalive).await;
    counted(&inbound, 1, "DuplexState again").await;
    lc.release_outbound(addr, &mut pm).await.unwrap();
    given_up(&mut lc, &mut pm, addr).await;
    assert_eq!(inbound.count(), 1, "InboundState");
    keepalive.send(KEEPALIVE_DONE.to_vec()).await.unwrap();
    while lc.responders(&addr).0 != 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(inbound.count(), 1, "InboundIdleState");
    lc.promote_to_warm(addr, &mut pm).await.unwrap();
    assert_eq!(inbound.count(), 0, "OutboundDupState, taken back");
    lc.promote_to_hot(addr, &mut pm).await.unwrap();

    ping(&mut keepalive).await;
    counted(&inbound, 1, "DuplexState at last").await;
    lc.demote_to_cold(addr, &mut pm).await.unwrap();
    assert_eq!(lc.inbound_tally(), [0; 3], "TerminatingState");
    assert_eq!(inbound.held_by(addr.ip()), 0);
}

/// As above, for one that the peer has opened.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_the_peer_opened_does_not_count_while_only_we_use_it() {
    let (mut remote, peer, mut conn) = connection(false).await;
    let mut lc = ConnectionLifecycleManager::new_for_test();
    let mut pm = NodePeerManager::new(PeerManagerConfig::default());
    let inbound = InboundConnections::default();
    lc.set_inbound_connections(inbound.clone());
    let slot = inbound.slot(peer, false).unwrap();
    assert_eq!(inbound.count(), 1, "UnnegotiatedState Inbound");
    conn.count_as_inbound(slot);
    lc.register_inbound_connection(peer, conn, 1.0, &mut pm)
        .await
        .unwrap();
    assert_eq!(lc.inbound_tally(), [1; 3], "InboundIdleState");
    lc.promote_to_warm(peer, &mut pm).await.unwrap();
    assert_eq!(lc.inbound_tally(), [0; 3], "OutboundDupState");
    let mut keepalive = remote.keepalive_client_channel.take().unwrap();
    ping(&mut keepalive).await;
    counted(&inbound, 1, "DuplexState").await;
    drop(lc);
    assert_eq!(inbound.count(), 0, "dropped");
}

/// Our own demotion to cold gives the place back at once, not when the peer closes.
#[tokio::test]
async fn a_demotion_to_cold_gives_the_place_back() {
    let (_remote, peer, mut conn) = connection(false).await;
    let inbound = InboundConnections::new(1);
    conn.count_as_inbound(inbound.slot(peer, false).unwrap());
    let mut net = registered((), peer, conn).await;
    assert!(inbound.slot(peer, false).is_none(), "the place is taken");
    net.lc.demote_to_cold(peer, &mut net.pm).await.unwrap();
    assert_eq!((inbound.count(), inbound.held_by(peer.ip())), (0, 0));
    assert!(inbound.slot(peer, false).is_some());
}

/// `OutboundIdleState`: given up by us when the peer had been idle for the idle timeout.
/// Before that it is `InboundIdleState`.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_given_up_while_the_peer_was_idle_counts_once_the_peer_uses_it() {
    let (mut remote, peer, mut conn) = connection(false).await;
    let inbound = InboundConnections::default();
    conn.count_as_inbound(inbound.slot(peer, false).unwrap());
    conn.start_server_protocols(
        parked(),
        parked(),
        parked(),
        keepalive_server_task(peer),
        parked(),
        None,
    )
    .unwrap();
    conn.take_into_use();
    assert_eq!(inbound.count(), 0, "OutboundDupState");
    conn.release_from_use(Duration::from_secs(600));
    assert_eq!(inbound.count(), 1, "InboundIdleState");

    conn.take_into_use();
    let idle = Duration::from_millis(50);
    tokio::time::sleep(idle).await;
    conn.release_from_use(idle);
    assert_eq!(inbound.count(), 0, "OutboundIdleState");
    assert_eq!(inbound.held_by(peer.ip()), 0);

    let mut keepalive = remote.keepalive_client_channel.take().unwrap();
    ping(&mut keepalive).await;
    counted(&inbound, 1, "InboundState").await;
    keepalive.send(KEEPALIVE_DONE.to_vec()).await.unwrap();
    while conn.is_used_by_peer() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(inbound.count(), 1, "InboundIdleState again");
}

/// Our connection comes to count at the limit. The one that only the peer uses is closed,
/// and is forgotten, as we never knew it otherwise.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_that_comes_into_use_at_the_limit_takes_the_place_of_another() {
    let inbound = InboundConnections::new(1);
    let (_other, other, mut conn) = connection(false).await;
    conn.count_as_inbound(inbound.slot(other, false).unwrap());
    let ended = conn.mux_ended();
    let mut net = registered((), other, conn).await;
    net.lc.set_inbound_connections(inbound.clone());

    let (ours, _, mut remote) = connection(false).await;
    let addr = ours.addr;
    net.lc
        .register_warm_connection(addr, ours, 1.0, &mut net.pm)
        .await
        .unwrap();
    assert!(!ended.is_cancelled(), "only we use the new one");

    let mut keepalive = remote.keepalive_client_channel.take().unwrap();
    ping(&mut keepalive).await;
    tokio::time::timeout(Duration::from_secs(20), ended.cancelled())
        .await
        .expect("no room was made");
    net.lc.cleanup_dead_connections(&mut net.pm).await;
    assert!(!net.lc.has_connection(&other));
    let known = net.pm.inner.get_peer(&other).is_some();
    assert!(!known, "it was known only for its connection");
    assert!(net.lc.has_connection(&addr) && remote.is_alive());
    assert_eq!(net.lc.inbound_tally(), [1; 3]);
}

/// The operator reads which peer was closed: each time for a local root, once a minute for
/// the others.
#[tokio::test(start_paused = true)]
async fn the_log_names_the_connection_that_was_closed_to_make_room() {
    let _one = super::forge_clock_tests::one_log_test_at_a_time().await;
    let (log, _guard) = super::forge_clock_tests::capture_logs();
    let inbound = InboundConnections::new(1);
    let ours: SocketAddr = "192.0.2.1:3001".parse().unwrap();
    for n in 1..=5u16 {
        for local_root in [false, true] {
            let port = if local_root { 2000 } else { 1000 } + n;
            let peer = SocketAddr::new("192.0.2.2".parse().unwrap(), port);
            let _place = inbound.slot(peer, local_root).unwrap();
            // Upstream, so the other one is closed.
            inbound
                .free_slot(ours, false)
                .set_counts(crate::accept_limit::Counts::Duplex);
        }
    }
    let warned = log.lines_with("closed the connection of a local root");
    assert_eq!(warned.len(), 5, "{warned:?}");
    assert!(warned[4].contains("closed=192.0.2.2:2005"), "{warned:?}");
    let told = log.lines_with("closed one to make room");
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("closed=192.0.2.2:1001"), "{told:?}");
}

/// The connection that our governor gives up at the limit costs another its place, and
/// does not take that place itself (`releaseOutboundConnectionImpl`, L1903-1935).
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_given_up_at_the_limit_goes_on_counting_as_ours() {
    // One of the two is closed, by chance: try until it is the other one.
    for attempt in 0.. {
        assert!(attempt < 100, "always the same one");
        let inbound = InboundConnections::new(1);
        let (mut remote, peer, mut conn) = connection(false).await;
        conn.count_as_inbound(inbound.slot(peer, false).unwrap());
        conn.start_server_protocols(
            parked(),
            parked(),
            parked(),
            keepalive_server_task(peer),
            parked(),
            None,
        )
        .unwrap();
        conn.take_into_use();
        let other = inbound.slot(peer, false).unwrap();
        assert_eq!(inbound.count(), 1);

        conn.release_from_use(Duration::from_secs(600));
        if conn.is_pruned() {
            assert!(!other.pruned().is_cancelled());
            assert_eq!(inbound.count(), 1);
            continue;
        }
        assert!(other.pruned().is_cancelled());
        assert_eq!(inbound.count(), 0, "still OutboundDupState");
        assert!(conn.unused_for(Duration::ZERO), "it is closed when idle");

        let mut keepalive = remote.keepalive_client_channel.take().unwrap();
        ping(&mut keepalive).await;
        counted(&inbound, 1, "DuplexState").await;
        break;
    }
}

/// Run a node with a limit of one inbound connection and a local root, and `peer` as that
/// local root, which the node dials.
fn with_a_dialled_peer_at_limit_one<F, Fut>(name: &'static str, peer: F)
where
    F: FnOnce(tokio::net::TcpListener, super::handshake_reply_tests::Target) -> Fut
        + Send
        + 'static,
    Fut: std::future::Future<Output = ()>,
{
    super::empty_topology_tests::with_hang_guard(name, || async {
        let one = |config: &mut NodeConfig| {
            config.accepted_connections_limit = Some(AcceptedConnectionsLimit {
                hard_limit: 1,
                soft_limit: 1,
                delay: 0.0,
            });
        };
        let (mut h, node) = super::handshake_reply_tests::node_without_peers(one).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let topology = format!(
            r#"{{ "localRoots": [ {{
                "accessPoints": [ {{ "address": "127.0.0.1", "port": {port} }} ],
                "advertise": false, "trustable": false, "valency": 1
            }} ], "publicRoots": [] }}"#
        );
        std::fs::write(&h.node.topology_path, topology).unwrap();
        h.node.topology = crate::topology::Topology::load(&h.node.topology_path).unwrap();
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = peer(listener, node) => {}
        }
    });
}

/// A look brought forward comes well before the next regular one. When each look brings the
/// next one forward, there are ten in a second and no more.
#[tokio::test(start_paused = true)]
async fn looks_that_are_brought_forward_keep_a_distance() {
    let mut ticker = tokio::time::interval(Duration::from_secs(2));
    ticker.tick().await;
    let start = tokio::time::Instant::now();
    for _ in 0..50 {
        super::look_again_soon(&mut ticker);
        ticker.tick().await;
    }
    // The timer rounds each wait up to its next millisecond.
    let rounding = Duration::from_millis(60);
    let (looks, at) = (Duration::from_secs(5), start.elapsed());
    assert!((looks..looks + rounding).contains(&at), "{at:?}");
    ticker.tick().await;
    let (regular, at) = (Duration::from_secs(2), start.elapsed() - at);
    assert!((regular..regular + rounding).contains(&at), "{at:?}");
}

/// The governor makes a peer hot at once when it has taken the connection that the peer
/// has with us, not when it looks again 2 s later.
#[test]
fn a_peer_whose_connection_we_take_is_hot_at_once() {
    super::empty_topology_tests::with_hang_guard("taken_is_hot", || async {
        let _one = super::forge_clock_tests::one_log_test_at_a_time().await;
        let (mut h, node) = super::handshake_reply_tests::node_without_peers(|_| {}).await;
        let root = super::handshake_reply_tests::free_addr();
        // Not dialled, so that its own connection is the only one.
        let topology = format!(
            r#"{{ "localRoots": [ {{
                "accessPoints": [ {{ "address": "127.0.0.1", "port": {} }} ],
                "advertise": false, "trustable": true, "valency": 1, "behindFirewall": true
            }} ], "publicRoots": [] }}"#,
            root.port()
        );
        std::fs::write(&h.node.topology_path, topology).unwrap();
        h.node.topology = crate::topology::Topology::load(&h.node.topology_path).unwrap();
        // The node runs on this thread too.
        let (log, _guard) = super::forge_clock_tests::capture_logs();
        let peer = async {
            let start = Instant::now();
            let mut conn = loop {
                let conn =
                    PeerConnection::connect(node.n2n, node.magic, false, false, None, Some(root));
                match conn.await {
                    Ok(conn) => break conn,
                    Err(e) => assert!(start.elapsed() < Duration::from_secs(20), "{e}"),
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            while log.lines_with("cold -> warm complete: using").is_empty() {
                assert!(start.elapsed() < Duration::from_secs(60), "not taken");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let warm = Instant::now();
            // `MsgFindIntersect`
            let find = recv(conn.chainsync_server_channel.as_mut().unwrap()).await;
            assert_eq!(find[..2], [0x82, 0x04]);
            let waited = warm.elapsed();
            assert!(waited < Duration::from_millis(1500), "hot after {waited:?}");
        };
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = peer => {}
        }
    });
}

/// Take the node's connection, and use it.
async fn dialled_and_used(listener: &tokio::net::TcpListener, magic: u64) -> PeerConnection {
    let (stream, from) = listener.accept().await.unwrap();
    let conn = PeerConnection::accept(stream, from, magic, false, false);
    let mut dialled = conn.await.unwrap();
    let mut keepalive = dialled.keepalive_client_channel.take().unwrap();
    ping(&mut keepalive).await;
    dialled.keepalive_client_channel = Some(keepalive);
    dialled
}

/// The server has decided to accept when a connection of ours comes to count. The one
/// it then accepts would be over the limit, and is closed
/// (`includeInboundConnectionImpl`, L796-803).
#[test]
fn a_connection_accepted_over_the_limit_is_closed() {
    with_a_dialled_peer_at_limit_one("accepted_over_limit", |listener, node| async move {
        let mut dialled = dialled_and_used(&listener, node.magic).await;

        let open = stays_open(node.n2n, Duration::from_secs(2)).await;
        assert!(!open, "accepted over the limit");
        assert!(dialled.is_alive(), "a new connection takes no place");

        // It counts no more once it is gone.
        dialled.shutdown().await;
        connect(node.n2n, node.magic, true).await;
    });
}

/// One that has not made its handshake yet (`UnnegotiatedState Inbound`) can be closed to
/// make room too, long before the time limit of the handshake.
#[test]
fn a_connection_in_its_handshake_makes_room() {
    with_a_dialled_peer_at_limit_one("handshake_makes_room", |listener, node| async move {
        // The node may not listen yet.
        let start = Instant::now();
        let mut silent = loop {
            match tokio::net::TcpStream::connect(node.n2n).await {
                Ok(stream) => break stream,
                Err(e) => assert!(start.elapsed() < Duration::from_secs(20), "{e}"),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let time = Duration::from_secs(1);
        let open = super::handshake_reply_tests::open_after(&mut silent, time).await;
        assert!(open, "it has the one place");
        let dialled = dialled_and_used(&listener, node.magic).await;
        let time = Duration::from_secs(4);
        let open = super::handshake_reply_tests::open_after(&mut silent, time).await;
        assert!(!open, "no room was made");
        assert!(dialled.is_alive());
    });
}

/// A connection we dialled stays open for as long as the peer answers our
/// pings, although it runs no mini-protocol of its own: neither the idle
/// timeout nor the time limits of our responders (97 s for KeepAlive, 3373 s
/// for ChainSync) apply to a peer that has nothing to ask of us.
#[tokio::test]
async fn a_dialled_connection_on_which_the_peer_runs_nothing_stays() {
    let mut lc = ConnectionLifecycleManager::new_for_test();
    let mut pm = NodePeerManager::new(PeerManagerConfig::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (dialled, accepted) = tokio::join!(
        PeerConnection::connect(addr, 764_824_073, false, false, None, None),
        async {
            let (stream, peer) = listener.accept().await.unwrap();
            PeerConnection::accept(stream, peer, 764_824_073, false, false).await
        }
    );
    let mut remote = accepted.unwrap();
    remote
        .start_server_protocols(
            parked(),
            parked(),
            parked(),
            keepalive_server_task(addr),
            parked(),
            None,
        )
        .unwrap();
    lc.register_warm_connection(addr, dialled.unwrap(), 1.0, &mut pm)
        .await
        .unwrap();

    // An hour, in steps short enough for the pings to be answered.
    for step in 1..=720 {
        pass(Duration::from_secs(5)).await;
        lc.close_idle_connections(&mut pm).await;
        assert!(
            lc.has_connection(&addr) && remote.is_alive(),
            "closed after {} s",
            step * 5
        );
    }
    lc.cleanup_dead_connections(&mut pm).await;
    assert!(lc.has_connection(&addr), "our end is dead");
}

/// A peer that is a plain socket and answers our pings.
struct RawPeer {
    /// Bytes for one write each.
    write: mpsc::UnboundedSender<Vec<u8>>,
    /// The other frames from us.
    received: mpsc::UnboundedReceiver<(u16, Vec<u8>)>,
}

impl RawPeer {
    async fn ping(&mut self) {
        self.write.send(frame(KEEPALIVE, &PING)).unwrap();
        let pong = tokio::time::timeout(Duration::from_secs(20), self.received.recv());
        let pong = pong.await.expect("a pong in time");
        assert_eq!(pong, Some((KEEPALIVE | 0x8000, PONG.to_vec())));
    }
}

/// As [`accepted`], for a peer that writes its frames itself. The connection is
/// duplex; `ours` makes the peer a local root that our governor has taken. We share peers; `sharing` says
/// whether the peer does too.
async fn accepted_raw(ours: bool, sharing: bool) -> Accepted<RawPeer> {
    let mut data = n2n_data(MAGIC, false);
    data[7] = u8::from(sharing);
    let msg = proposal(&[(14, data)]);
    let (stream, _, conn) = propose_to(true, &msg, |accepted| accepted).await;
    let peer = stream.local_addr().unwrap();
    let (mut reader, mut writer) = stream.into_split();
    let (write, mut to_write) = mpsc::unbounded_channel::<Vec<u8>>();
    let (forward, received) = mpsc::unbounded_channel();
    let answers = write.clone();
    tokio::spawn(async move {
        while let Some(bytes) = to_write.recv().await {
            if writer.write_all(&bytes).await.is_err() {
                return;
            }
        }
    });
    tokio::spawn(async move {
        let mut header = [0; 8];
        while reader.read_exact(&mut header).await.is_ok() {
            let protocol = u16::from_be_bytes([header[4], header[5]]);
            let mut payload = vec![0; usize::from(u16::from_be_bytes([header[6], header[7]]))];
            if reader.read_exact(&mut payload).await.is_err() {
                return;
            }
            if protocol == KEEPALIVE && payload[0] == 0x82 {
                // `MsgKeepAliveResponse` with the cookie of the `MsgKeepAlive`.
                payload[1] = 0x01;
                let _ = answers.send(frame(protocol | 0x8000, &payload));
            } else {
                let _ = forward.send((protocol, payload));
            }
        }
    });
    let mut net = registered(RawPeer { write, received }, peer, conn.unwrap()).await;
    if ours {
        net.pm.add_local_root_group(neighbour(peer));
        net.lc.promote_to_warm(peer, &mut net.pm).await.unwrap();
    }
    net
}

/// A second proposal, once the first has been answered, ends the connection.
#[tokio::test]
async fn a_handshake_message_after_the_handshake_ends_the_connection() {
    let mut net = accepted_raw(false, false).await;
    net.remote.ping().await;
    let again = proposal(&[(14, n2n_data(MAGIC, false))]);
    net.remote.write.send(frame(0, &again)).unwrap();
    let end = net.end(3).await;
    assert!(matches!(end, End::Dead(_)), "{end:?}");
}

/// cardano-node gives a warm peer up by ending KeepAlive and PeerSharing in one
/// transaction (`closePeerConnection`, ouroboros-network 2.1.1.0
/// `PeerStateActions.hs` L1057-1061), so a PeerSharing client that has never
/// asked for peers sends `MsgDone` as its first message. That starts our
/// PeerSharing responder, for a moment, but not KeepAlive again: the peer runs
/// no client for it, and its 97 s would fail a good connection. The second
/// message may come later than the first, if it has to be sent again.
#[tokio::test]
async fn a_peer_that_ends_keepalive_and_peersharing_at_once() {
    let keepalive = frame(KEEPALIVE, &KEEPALIVE_DONE);
    let peersharing = frame(PEERSHARING, &PEERSHARING_DONE);
    for (order, first, later) in [
        (
            "KeepAlive first",
            [&keepalive[..], &peersharing].concat(),
            None,
        ),
        (
            "PeerSharing first",
            [&peersharing[..], &keepalive].concat(),
            None,
        ),
        ("PeerSharing later", keepalive.clone(), Some(&peersharing)),
    ] {
        for ours in [false, true] {
            let mut net = accepted_raw(ours, true).await;
            net.remote.ping().await;

            net.remote.write.send(first.clone()).unwrap();
            if let Some(later) = later {
                net.responders(0, 1).await;
                pass(Duration::from_millis(300)).await;
                net.remote.write.send(later.clone()).unwrap();
            }
            net.responders(0, 2).await;
            let end = net.end(300).await;
            if ours {
                assert_eq!(end, End::Open, "{order}: a connection of ours");
            } else {
                assert!(matches!(end, End::Idle(5..=7)), "{order}: {end:?}");
            }
        }
    }
}

/// Without an agreement on peer sharing cardano-node has no PeerSharing in the
/// bundle that it starts and ends (cardano-diffusion 1.4.1.0 `NodeToNode.hs`
/// L324-333), so a peer that gives us up ends KeepAlive only.
#[tokio::test]
async fn a_peer_that_does_not_share_ends_keepalive_only() {
    for ours in [false, true] {
        let mut net = accepted_raw(ours, false).await;
        net.remote.ping().await;
        let done = frame(KEEPALIVE, &KEEPALIVE_DONE);
        net.remote.write.send(done).unwrap();
        net.responders(0, 1).await;
        let end = net.end(300).await;
        if ours {
            assert_eq!(end, End::Open, "a connection of ours");
        } else {
            assert!(matches!(end, End::Idle(5..=7)), "{end:?}");
        }
    }
}

/// A peer that gives us up in two steps, as cardano-node's governor does. While
/// we are warm to it, it runs only KeepAlive. (TxSubmission2 stands for what a
/// hot peer runs: our ChainSync server reads the ChainDB, which takes a runtime
/// with more than one thread, and the test clock takes one with one.)
#[tokio::test]
async fn a_peer_goes_from_hot_to_warm_to_cold() {
    let mut net = accepted(true).await;
    let mut keepalive = net.remote.keepalive_client_channel.take().unwrap();
    let chainsync = net.remote.chainsync_client_channel.take().unwrap();
    let mut txsubmission = net.remote.txsubmission_client_channel.take().unwrap();
    let blockfetch = net.remote.blockfetch_client_channel.take().unwrap();
    let peersharing = net.remote.peersharing_client_channel.take().unwrap();
    ping(&mut keepalive).await;
    txsubmission.send(TXSUBMISSION_INIT.to_vec()).await.unwrap();
    recv(&mut txsubmission).await;
    net.responders(2, 2).await;
    net.pinged_for(60, &mut keepalive).await;

    // To warm. It has asked for no header and no block of ours.
    chainsync.send(CHAINSYNC_DONE.to_vec()).await.unwrap();
    blockfetch.send(BLOCKFETCH_DONE.to_vec()).await.unwrap();
    txsubmission.send(TXSUBMISSION_DONE.to_vec()).await.unwrap();
    net.responders(1, 4).await;
    net.pinged_for(300, &mut keepalive).await;

    // To cold.
    keepalive.send(KEEPALIVE_DONE.to_vec()).await.unwrap();
    peersharing.send(PEERSHARING_DONE.to_vec()).await.unwrap();
    net.responders(0, 5).await;
    let end = net.end(300).await;
    assert!(matches!(end, End::Idle(5..=7)), "{end:?}");
}

/// A peer may start again what it has ended; the idle time counts from the last
/// end.
#[tokio::test]
async fn a_peer_ends_a_protocol_and_starts_it_again() {
    let mut net = accepted(true).await;
    let mut keepalive = net.remote.keepalive_client_channel.take().unwrap();
    for started in [1, 2, 3] {
        ping(&mut keepalive).await;
        net.responders(1, started).await;
        net.pinged_for(20, &mut keepalive).await;
        keepalive.send(KEEPALIVE_DONE.to_vec()).await.unwrap();
        net.responders(0, started).await;
        assert_eq!(net.end(3).await, End::Open);
    }

    let mut txsubmission = net.remote.txsubmission_client_channel.take().unwrap();
    for started in [4, 5] {
        txsubmission.send(TXSUBMISSION_INIT.to_vec()).await.unwrap();
        recv(&mut txsubmission).await;
        // KeepAlive starts with it.
        net.responders(2, started).await;
        assert_eq!(net.end(20).await, End::Open);
        txsubmission.send(TXSUBMISSION_DONE.to_vec()).await.unwrap();
        net.responders(1, started).await;
        keepalive.send(KEEPALIVE_DONE.to_vec()).await.unwrap();
        net.responders(0, started).await;
        assert_eq!(net.end(3).await, End::Open);
    }
    assert!(matches!(net.end(20).await, End::Idle(1..=4)));
}

/// What a peer sends right after the end of a mini-protocol, in the same frame,
/// belongs to the next run of it.
#[tokio::test]
async fn a_peer_starts_a_protocol_again_in_the_frame_that_ends_it() {
    let mut net = accepted(true).await;
    let mut keepalive = net.remote.keepalive_client_channel.take().unwrap();
    let again = [&PING[..], &KEEPALIVE_DONE, &PING].concat();
    keepalive.send(again).await.unwrap();
    assert_eq!(recv(&mut keepalive).await, PONG);
    assert_eq!(recv(&mut keepalive).await, PONG);
    net.responders(1, 2).await;
}

/// Bytes after the end of a mini-protocol that are no message of it: they are
/// the first message of the next run, which fails, and the connection with it.
/// An unused connection would be closed too, but not before 5 s.
#[tokio::test]
async fn bytes_that_do_not_decode_after_the_end_of_a_protocol_end_the_connection() {
    // A message with an unknown tag, and CBOR that is no message.
    for bytes in [&[0x81, 0x18, 0x63][..], &[0x07]] {
        let mut net = accepted(true).await;
        let mut keepalive = net.remote.keepalive_client_channel.take().unwrap();
        // Not in one write with the rest: a reply that is still queued when a
        // mini-protocol fails is lost, as in network-mux (1.2.0.0 `Mux.hs`
        // L614-621).
        ping(&mut keepalive).await;
        let ended = [&KEEPALIVE_DONE[..], bytes].concat();
        keepalive.send(ended).await.unwrap();
        let end = net.end(3).await;
        assert!(matches!(end, End::Dead(_)), "{bytes:?}: {end:?}");
    }
}

/// A chain without a block, or with one in this slot, whose hash is zeros. The followers get no
/// further than genesis.
struct Chain {
    slot: Option<u64>,
}

struct AtGenesis {
    slot: Option<u64>,
    told: bool,
    changes: tokio::sync::watch::Sender<()>,
}

impl ChainFollower for AtGenesis {
    fn instruction(&mut self) -> Result<Option<(ChainUpdate, TipInfo)>, BlockLookupError> {
        let first = !std::mem::replace(&mut self.told, true);
        let back = ChainUpdate::RollBack(dugite_network::codec::Point::Origin);
        Ok(first.then(|| (back, Chain { slot: None }.get_tip())))
    }
    fn follow_from(
        &mut self,
        _: &dugite_network::codec::Point,
    ) -> Result<Intersection, BlockLookupError> {
        let other = self.slot.map(Intersection::InAnotherSlot);
        Ok(other.unwrap_or(Intersection::NotOnChain))
    }
    fn changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.changes.subscribe()
    }
}

impl BlockProvider for Chain {
    fn new_follower(&self) -> Box<dyn ChainFollower> {
        Box::new(AtGenesis {
            slot: self.slot,
            told: false,
            changes: tokio::sync::watch::Sender::new(()),
        })
    }
    fn get_block(&self, _: &[u8; 32]) -> Option<Vec<u8>> {
        None
    }
    fn has_block(&self, _: &[u8; 32]) -> bool {
        false
    }
    fn get_tip(&self) -> TipInfo {
        TipInfo {
            slot: 0,
            hash: [0; 32],
            block_number: 0,
        }
    }
    fn canonical_point_slot(&self, _: &[u8; 32]) -> Result<Option<u64>, BlockLookupError> {
        Ok(self.slot)
    }
    fn get_next_block_after_slot(&self, _: u64) -> Result<Option<ServedBlock>, BlockLookupError> {
        Ok(None)
    }
    /// Not asked for here.
    fn range(
        &self,
        _: &dugite_network::codec::Point,
        _: &dugite_network::codec::Point,
    ) -> Result<Option<Box<dyn dugite_network::BlockRange>>, BlockLookupError> {
        Ok(None)
    }
}

/// A peer that waits for our next header and never pings is given 97 s, as by
/// cardano-node: KeepAlive starts with ChainSync. The server waits 601 s or more
/// for a block.
#[tokio::test]
async fn a_peer_that_runs_only_chainsync_is_given_97_seconds() {
    let (mut remote, peer, mut conn) = connection(true).await;
    let chainsync: ServerProtocolTaskFn = std::sync::Arc::new(move |mut channel, _cancel| {
        Box::pin(async move {
            let mut server = ChainSyncServer::new();
            match server.run(&mut channel, &Chain { slot: None }).await {
                Ok(()) => ServerProtocolOutcome::ClientDone,
                Err(e) => ServerProtocolOutcome::Failed(e.to_string()),
            }
        })
    });
    conn.start_server_protocols(
        chainsync,
        parked(),
        parked(),
        keepalive_server_task(peer),
        parked(),
        None,
    )
    .unwrap();

    let mut sync = remote.chainsync_client_channel.take().unwrap();
    sync.send(FIND_INTERSECT.to_vec()).await.unwrap();
    recv(&mut sync).await;
    sync.send(REQUEST_NEXT.to_vec()).await.unwrap();
    // The rollback to genesis comes first.
    if recv(&mut sync).await != AWAIT_REPLY {
        sync.send(REQUEST_NEXT.to_vec()).await.unwrap();
        assert_eq!(recv(&mut sync).await, AWAIT_REPLY);
    }
    tokio::time::pause();
    let closed = closed_after(&remote, 600).await;
    assert!(
        closed.is_some_and(|secs| (90..=110).contains(&secs)),
        "closed after {closed:?} s"
    );
}

/// A known hash with a wrong slot is worth a warning, but the peer can send it as often as
/// it likes.
#[tokio::test]
async fn a_peer_cannot_flood_the_log_with_wrong_intersections() {
    let _one = super::forge_clock_tests::one_log_test_at_a_time().await;
    let (log, _guard) = super::forge_clock_tests::capture_logs();
    let (mut remote, peer, mut conn) = connection(true).await;
    let chainsync: ServerProtocolTaskFn = std::sync::Arc::new(move |mut channel, _cancel| {
        Box::pin(async move {
            let mut server = ChainSyncServer::new();
            match server.run(&mut channel, &Chain { slot: Some(5) }).await {
                Ok(()) => ServerProtocolOutcome::ClientDone,
                Err(e) => ServerProtocolOutcome::Failed(e.to_string()),
            }
        })
    });
    conn.start_server_protocols(
        chainsync,
        parked(),
        parked(),
        keepalive_server_task(peer),
        parked(),
        None,
    )
    .unwrap();

    let counted =
        || dugite_network::accept::CAUSED_BY_STRANGERS.load(std::sync::atomic::Ordering::Relaxed);
    let before = counted();
    let mut sync = remote.chainsync_client_channel.take().unwrap();
    // `[4, [[9, hash]]]`
    let mut wrong_slot = vec![0x82, 0x04, 0x81, 0x82, 0x09, 0x58, 0x20];
    wrong_slot.extend([0; 32]);
    for _ in 0..1000 {
        sync.send(wrong_slot.clone()).await.unwrap();
        // `MsgIntersectNotFound`
        assert_eq!(recv(&mut sync).await[..2], [0x82, 0x06]);
    }
    assert!(counted() - before >= 1000);
    let lines = log.lines_with("does not match the on-chain block's actual slot");
    assert_eq!(lines.len(), 1000, "each one can be seen at Debug");
    let warned = lines.iter().filter(|line| line.contains("WARN")).count();
    // None, if another test of this process has caused one in the last minute.
    assert!(warned <= 1, "{warned} warnings");
}

/// Peers that dial us come and go, local roots too: only the loss of a peer that our
/// governor has is a warning.
#[tokio::test]
async fn the_end_of_a_strangers_connection_is_no_warning() {
    let _one = super::forge_clock_tests::one_log_test_at_a_time().await;
    for (local_root, taken) in [(false, false), (true, false), (true, true)] {
        let (log, _guard) = super::forge_clock_tests::capture_logs();
        // Only a duplex one can be taken.
        let (remote, peer, mut conn) = connection(!taken).await;
        if local_root {
            conn.comes_from_local_root();
        }
        let ended = conn.mux_ended();
        let mut net = registered((), peer, conn).await;
        if taken {
            net.lc.promote_to_warm(peer, &mut net.pm).await.unwrap();
        }
        drop(remote);
        tokio::time::timeout(Duration::from_secs(20), ended.cancelled())
            .await
            .expect("the mux ends with the connection");
        net.lc.cleanup_dead_connections(&mut net.pm).await;
        assert!(!net.lc.has_connection(&peer));
        let removed = log.lines_with("removed dead");
        assert_eq!(removed.len(), 1, "{removed:?}");
        assert_eq!(removed[0].contains("WARN"), taken, "{removed:?}");
    }
}

/// The end of one of a peer's two connections, by either sweep, leaves the peer
/// and what we run on the other one.
#[tokio::test]
async fn the_end_of_one_of_two_connections_to_a_peer() {
    for idle in [true, false] {
        let mut net = accepted(false).await;
        net.lc.promote_to_warm(net.peer, &mut net.pm).await.unwrap();
        let (mut second, _, conn) = connection(false).await;
        net.lc
            .register_inbound_connection(net.peer, conn, 1.0, &mut net.pm)
            .await
            .unwrap();
        assert_eq!(net.lc.connection_count(), 2);
        let mut keepalive = net.remote.keepalive_client_channel.take().unwrap();
        ping(&mut keepalive).await;

        if idle {
            net.lc.set_idle_timeout(Duration::ZERO);
            net.lc.close_idle_connections(&mut net.pm).await;
        } else {
            second.shutdown().await;
            let start = Instant::now();
            while net.lc.connection_count() == 2 && start.elapsed() < Duration::from_secs(20) {
                tokio::time::sleep(Duration::from_millis(1)).await;
                net.lc.cleanup_dead_connections(&mut net.pm).await;
            }
        }
        assert_eq!(net.lc.connection_count(), 1);
        ping(&mut keepalive).await;

        let share = GovernorAction::PeerShareRequest(net.peer);
        net.lc.handle_governor_action(share, &mut net.pm).await;
        let mut asked = net.remote.peersharing_server_channel.take().unwrap();
        assert_eq!(recv(&mut asked).await, SHARE_REQUEST, "idle: {idle}");
    }
}

/// Nothing of ours goes out in our initiator direction before our governor takes the
/// connection. The peer can be a cardano-node with `DiffusionMode: InitiatorOnly`, which
/// negotiates duplex (ouroboros-network 2.1.1.0 `Governor/EstablishedPeers.hs` L185-193,
/// L297-301) and ends the connection at our first message, since it has no responder
/// (network-mux 1.2.0.0 `Mux/Ingress.hs` L124-132).
#[tokio::test]
async fn an_accepted_connection_carries_nothing_of_our_clients_until_it_is_taken() {
    let mut net = accepted(false).await;
    net.lc.set_idle_timeout(Duration::from_secs(1000));
    let remote = &mut net.remote;
    let mut responders = [
        remote.keepalive_server_channel.take().unwrap(),
        remote.peersharing_server_channel.take().unwrap(),
        remote.chainsync_server_channel.take().unwrap(),
        remote.blockfetch_server_channel.take().unwrap(),
        remote.txsubmission_server_channel.take().unwrap(),
    ];
    for secs in 0..60 {
        if secs == 30 {
            let share = GovernorAction::PeerShareRequest(net.peer);
            net.lc.handle_governor_action(share, &mut net.pm).await;
        }
        pass(Duration::from_secs(1)).await;
        for responder in &responders {
            let protocol = responder.protocol_id();
            assert!(!responder.has_unread(), "{protocol} after {secs} s");
        }
    }
    assert!(net.lc.has_connection(&net.peer) && net.remote.is_alive());

    net.lc.promote_to_warm(net.peer, &mut net.pm).await.unwrap();
    pass(Duration::from_secs(3)).await;
    let first = recv(&mut responders[0]).await;
    assert_eq!(first[..2], [0x82, 0x00], "MsgKeepAlive");
}

/// Our KeepAlive client starts when the governor takes a connection, whoever opened it,
/// and so before every hot client: with one of those the KeepAlive responder of a
/// cardano-node starts too, and gives us 97 s for the first ping.
#[tokio::test(flavor = "multi_thread")]
async fn keepalive_runs_before_any_hot_client() {
    for opened_by_us in [false, true] {
        let (dialled, from, accepted) = connection(false).await;
        let mut lc = ConnectionLifecycleManager::new_for_test();
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let (peer, _remote) = if opened_by_us {
            let peer = dialled.addr;
            let warm = lc.register_warm_connection(peer, dialled, 1.0, &mut pm);
            warm.await.unwrap();
            (peer, accepted)
        } else {
            let inbound = lc.register_inbound_connection(from, accepted, 1.0, &mut pm);
            inbound.await.unwrap();
            let hot = lc.promote_to_hot(from, &mut pm).await;
            assert!(hot.is_err(), "not taken yet");
            assert!(!lc.hot_clients_run_on(&from), "not taken yet");
            assert_eq!(lc.warm_clients_of(&from), [""; 0], "not taken yet");
            lc.promote_to_warm(from, &mut pm).await.unwrap();
            (from, dialled)
        };
        assert!(
            !lc.hot_clients_run_on(&peer),
            "hot before warm, opened by us: {opened_by_us}"
        );
        assert_eq!(lc.warm_clients_of(&peer), ["keepalive", "peersharing"]);
        lc.promote_to_hot(peer, &mut pm).await.unwrap();
        assert!(lc.hot_clients_run_on(&peer));
        assert_eq!(lc.warm_clients_of(&peer), ["keepalive", "peersharing"]);
    }
}

/// A connection that the peer opened, a local root that our governor promotes.
async fn accepted_from_neighbour() -> Accepted {
    let mut net = accepted(false).await;
    net.lc.set_idle_timeout(Duration::from_secs(10_000));
    net.pm.add_local_root_group(neighbour(net.peer));
    net
}

impl<Remote> Accepted<Remote> {
    async fn act(&mut self, action: fn(SocketAddr) -> GovernorAction) {
        let action = action(self.peer);
        self.lc.handle_governor_action(action, &mut self.pm).await;
    }

    /// The peer's state and failures.
    fn known_as(&self) -> (PeerState, u32) {
        let peer = self.pm.inner.get_peer(&self.peer).unwrap();
        (peer.state, peer.failure_count)
    }
}

/// `closePeerConnection` (ouroboros-network 2.1.1.0 `PeerStateActions.hs` L1043-1111):
/// both clients end with `MsgDone`, KeepAlive after the answer to a ping under way, and
/// the connection is ours until then. The peer's responders start again with the clients
/// of the next promotion, for which nothing of the last run is left.
#[tokio::test]
async fn a_connection_that_we_give_up_can_be_taken_again() {
    let mut net = accepted_from_neighbour().await;
    let mut keepalive = net.remote.keepalive_server_channel.take().unwrap();
    let mut peersharing = net.remote.peersharing_server_channel.take().unwrap();
    for round in 0..3 {
        net.act(GovernorAction::PromoteToWarm).await;
        assert_eq!(net.known_as(), (PeerState::Warm, 0), "{round}");
        pass(Duration::from_secs(3)).await;
        let mut pong = recv(&mut keepalive).await;
        assert_eq!(pong[..2], [0x82, 0x00], "{round}: MsgKeepAlive");
        assert!(!peersharing.has_unread(), "{round}: not asked yet");

        net.act(GovernorAction::DemoteToCold).await;
        assert_eq!(recv(&mut peersharing).await, PEERSHARING_DONE, "{round}");
        assert_eq!(net.end(30).await, End::Open, "{round}");
        assert!(!keepalive.has_unread(), "{round}: it is the peer's turn");
        assert_eq!(net.known_as(), (PeerState::Warm, 0), "{round}");
        let peer = net.pm.inner.get_peer(&net.peer).unwrap();
        assert!(!peer.can_activate(Instant::now()), "{round}");
        net.act(GovernorAction::PromoteToHot).await;
        assert_eq!(net.known_as(), (PeerState::Warm, 0), "{round}");
        assert!(net.lc.has_connection(&net.peer), "{round}");

        // `MsgKeepAliveResponse` with the cookie of the ping.
        pong[1] = 0x01;
        keepalive.send(pong).await.unwrap();
        assert_eq!(recv(&mut keepalive).await, KEEPALIVE_DONE, "{round}");
        given_up(&mut net.lc, &mut net.pm, net.peer).await;
        assert_eq!(net.known_as(), (PeerState::Cold, 0), "{round}");
        assert_eq!(net.lc.warm_clients_of(&net.peer), [""; 0], "{round}");

        assert_eq!(net.end(200).await, End::Open, "{round}");
        assert!(net.remote.is_alive(), "{round}");
        assert!(!keepalive.has_unread() && !peersharing.has_unread());
    }
}

/// Our PeerSharing client ends first. While the peer owes it an answer, our KeepAlive
/// client goes on pinging. Were KeepAlive's `MsgDone` first, PeerSharing's could start the
/// KeepAlive responder of a cardano-node again (network-mux 1.2.0.0 `Mux.hs`
/// L750-763), which would end the connection after 97 s.
#[tokio::test]
async fn keepalive_does_not_end_before_peersharing() {
    let mut net = accepted_from_neighbour().await;
    let mut keepalive = net.remote.keepalive_server_channel.take().unwrap();
    let mut peersharing = net.remote.peersharing_server_channel.take().unwrap();
    net.act(GovernorAction::PromoteToWarm).await;
    net.act(GovernorAction::PeerShareRequest).await;
    assert_eq!(recv(&mut peersharing).await, SHARE_REQUEST);
    pass(Duration::from_secs(3)).await;
    let mut pong = recv(&mut keepalive).await;
    pong[1] = 0x01;
    keepalive.send(pong).await.unwrap();
    pass(Duration::from_secs(1)).await;

    net.act(GovernorAction::DemoteToCold).await;
    pass(Duration::from_secs(1)).await;
    assert!(
        !keepalive.has_unread(),
        "nothing before PeerSharing's MsgDone"
    );
    pass(Duration::from_secs(10)).await;
    let mut pong = recv(&mut keepalive).await;
    assert_eq!(pong[..2], [0x82, 0x00], "MsgKeepAlive, as usual");
    pong[1] = 0x01;
    keepalive.send(pong).await.unwrap();
    pass(Duration::from_secs(1)).await;
    assert!(!keepalive.has_unread() && !peersharing.has_unread());
    assert_eq!(net.known_as(), (PeerState::Warm, 0));

    // `MsgSharePeers []`.
    peersharing.send(vec![0x82, 0x01, 0x80]).await.unwrap();
    assert_eq!(recv(&mut peersharing).await, PEERSHARING_DONE);
    assert_eq!(recv(&mut keepalive).await, KEEPALIVE_DONE);
    given_up(&mut net.lc, &mut net.pm, net.peer).await;
    assert_eq!(net.known_as(), (PeerState::Cold, 0));
}

/// The order on the wire, when both clients are free to end at once. Without PeerSharing,
/// KeepAlive ends alone. The egress task goes round its queues in an order that each
/// connection draws for itself, so there are ten.
#[tokio::test]
async fn the_last_message_of_a_connection_that_we_give_up_is_of_keepalive() {
    for (sharing, n) in [true, false]
        .into_iter()
        .flat_map(|s| (0..10).map(move |n| (s, n)))
    {
        let mut net = accepted_raw(true, sharing).await;
        net.lc.set_idle_timeout(Duration::from_secs(10_000));
        pass(Duration::from_secs(3)).await;
        net.act(GovernorAction::DemoteToCold).await;
        let mut expected = vec![(KEEPALIVE, KEEPALIVE_DONE.to_vec())];
        if sharing {
            expected.insert(0, (PEERSHARING, PEERSHARING_DONE.to_vec()));
        }
        for message in expected {
            let next = net.remote.received.recv();
            let next = tokio::time::timeout(Duration::from_secs(20), next);
            assert_eq!(next.await.unwrap(), Some(message), "{sharing}, {n}");
        }
        given_up(&mut net.lc, &mut net.pm, net.peer).await;
    }
}

/// `closePeerConnection` waits 120 s for our clients, and then stops the connection
/// (ouroboros-network 2.1.1.0 `PeerStateActions.hs` L1060-1080). That is no failure of the
/// peer, and another connection of the peer stays.
#[tokio::test]
async fn a_client_that_does_not_end_is_given_120_seconds() {
    for has_another in [false, true] {
        let (remote, peer, mut conn) = connection(false).await;
        conn.start_warm_protocols(
            Box::new(|_channel, _cancel| Box::pin(std::future::pending())),
            tokio_util::sync::CancellationToken::new(),
        )
        .unwrap();
        conn.take_into_use();
        let mut net = registered(remote, peer, conn).await;
        net.lc.set_idle_timeout(Duration::from_secs(10_000));
        net.pm.add_local_root_group(neighbour(peer));
        net.pm.connection_acquired(&peer);
        let (_second, _, conn) = connection(false).await;
        if has_another {
            net.lc
                .register_inbound_connection(peer, conn, 1.0, &mut net.pm)
                .await
                .unwrap();
        }
        let left = usize::from(has_another);

        // By the clock of the timer: between the steps of `end` it runs in real time, so on a
        // busy machine the steps alone say less than what has passed.
        let asked = tokio::time::Instant::now();
        net.act(GovernorAction::DemoteToCold).await;
        let mut steps = 0;
        while net.lc.connection_count() > left {
            assert_eq!(net.lc.connection_count(), left + 1);
            assert_eq!(net.known_as(), (PeerState::Warm, 0), "{has_another}");
            assert!(steps < 122, "{has_another}: not stopped");
            net.end(1).await;
            steps += 1;
        }
        let given = asked.elapsed();
        assert!(
            given >= Duration::from_secs(120),
            "{has_another}: {given:?}"
        );
        assert_eq!(net.known_as(), (PeerState::Cold, 0), "{has_another}");
    }
}

/// With the KeepAlive responder of a node: it ends with our `MsgDone`, does not
/// wait for a ping while we do not use the connection, and answers the client of the next
/// promotion. An unanswered ping would end the connection after 60 s.
#[tokio::test]
async fn the_responder_of_the_peer_answers_our_client_each_time_that_we_take_it() {
    let mut net = accepted_from_neighbour().await;
    let ours = net.remote.addr;
    net.remote
        .start_server_protocols(
            parked(),
            parked(),
            parked(),
            keepalive_server_task(ours),
            parked(),
            None,
        )
        .unwrap();
    // The PeerSharing responder is parked: it starts with our `MsgDone`, and stays.
    for round in 1..=3 {
        net.act(GovernorAction::PromoteToWarm).await;
        assert_eq!(net.known_as(), (PeerState::Warm, 0), "{round}");
        assert_eq!(net.end(200).await, End::Open, "{round}: promoted");
        net.act(GovernorAction::DemoteToCold).await;
        given_up(&mut net.lc, &mut net.pm, net.peer).await;
        assert_eq!(net.known_as(), (PeerState::Cold, 0), "{round}");
        assert_eq!(net.end(80).await, End::Open, "{round}: given up");
        assert!(net.remote.is_alive(), "{round}");
    }
}

/// A peer that does not answer the last ping: the connection fails after the 60 s of that
/// ping, and the peer is not charged, since our governor was giving it up
/// (`jobDemoteEstablishedPeer`, ouroboros-network 2.1.1.0
/// `Governor/EstablishedPeers.hs` L911-969).
#[tokio::test]
async fn a_peer_that_fails_while_we_give_it_up_is_not_charged() {
    let mut net = accepted_from_neighbour().await;
    let mut keepalive = net.remote.keepalive_server_channel.take().unwrap();
    net.act(GovernorAction::PromoteToWarm).await;
    pass(Duration::from_secs(3)).await;
    recv(&mut keepalive).await;
    net.act(GovernorAction::DemoteToCold).await;
    let end = net.end(130).await;
    assert!(matches!(end, End::Dead(50..=65)), "{end:?}");
    assert_eq!(net.known_as(), (PeerState::Cold, 0));
}

/// We do not ping a peer that dialled us and that we do not use. If it falls silent, that
/// is noticed as in cardano-node: by the 97 s of its KeepAlive responder, or by the idle
/// timeout if none runs.
#[tokio::test]
async fn a_silent_duplex_peer_that_we_do_not_use_is_noticed() {
    let mut net = accepted(false).await;
    let end = net.end(300).await;
    assert!(matches!(end, End::Idle(4..=7)), "{end:?}");

    let mut net = accepted(false).await;
    let mut keepalive = net.remote.keepalive_client_channel.take().unwrap();
    ping(&mut keepalive).await;
    let end = net.end(300).await;
    assert!(matches!(end, End::Dead(90..=110)), "{end:?}");
}
