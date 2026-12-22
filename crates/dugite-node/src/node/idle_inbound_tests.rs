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

use dugite_network::MuxChannel;

use super::connection_lifecycle::{keepalive_server_task, ConnectionLifecycleManager};
use super::networking::{LocalRootGroupInfo, NodePeerManager, PeerManagerConfig};
use super::peer_connection::{PeerConnection, ServerProtocolOutcome, ServerProtocolTaskFn};
use crate::config::{AcceptedConnectionsLimit, NodeConfig};

const PING: [u8; 3] = [0x82, 0x00, 0x07];
const PONG: [u8; 3] = [0x82, 0x01, 0x07];
const KEEPALIVE_DONE: [u8; 2] = [0x81, 0x02];
const REQUEST_NEXT: [u8; 2] = [0x81, 0x00];
const AWAIT_REPLY: [u8; 2] = [0x81, 0x01];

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
async fn connect(addr: SocketAddr, magic: u64, initiator_only: bool) -> PeerConnection {
    let start = Instant::now();
    loop {
        match PeerConnection::connect(addr, magic, initiator_only, false, None, None).await {
            Ok(conn) => return conn,
            Err(e) if start.elapsed() > Duration::from_secs(60) => panic!("no connection: {e}"),
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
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

async fn recv(channel: &mut MuxChannel) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(20), channel.recv())
        .await
        .expect("an answer in time")
        .expect("an open connection")
}

async fn ping(keepalive: &mut MuxChannel) {
    keepalive.send(PING.to_vec()).await.unwrap();
    assert_eq!(recv(keepalive).await, PONG);
}

/// A silent peer holds the node's only inbound slot; it is closed, and an
/// honest peer gets in. (The callers set a longer idle timeout, so that the
/// slot is seen to be taken first on a loaded machine too.)
async fn silent_peer_frees_its_slot(addr: SocketAddr, magic: u64, initiator_only: bool) {
    let silent = connect(addr, magic, initiator_only).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let refused = connect(addr, magic, true).await;
    assert!(
        open_for(&refused, Duration::from_secs(3)).await.is_some(),
        "the silent peer does not hold the only slot"
    );
    assert!(silent.is_alive(), "closed before the idle timeout");

    let closed = open_for(&silent, CLOSE_LIMIT).await;
    assert!(closed.is_some(), "a silent peer keeps its slot");

    let mut honest = connect(addr, magic, true).await;
    let mut keepalive = honest.keepalive_client_channel.take().unwrap();
    ping(&mut keepalive).await;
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
struct Accepted {
    lc: ConnectionLifecycleManager,
    pm: NodePeerManager,
    peer: SocketAddr,
    remote: PeerConnection,
}

async fn accepted(initiator_only: bool) -> Accepted {
    const MAGIC: u64 = 764_824_073;
    let mut lc = ConnectionLifecycleManager::new_for_test();
    let mut pm = NodePeerManager::new(PeerManagerConfig::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (remote, (peer, conn)) = tokio::join!(
        PeerConnection::connect(addr, MAGIC, initiator_only, true, None, None),
        async {
            let (stream, peer) = listener.accept().await.unwrap();
            let conn = PeerConnection::accept(stream, peer, MAGIC, false, true).await;
            (peer, conn.unwrap())
        }
    );
    lc.register_inbound_connection(peer, conn, 1.0, &mut pm)
        .await
        .unwrap();
    Accepted {
        lc,
        pm,
        peer,
        remote: remote.unwrap(),
    }
}

/// Seconds of test clock until the remote end sees the connection closed, up
/// to `limit`. The clock is paused, the sockets are real.
async fn closed_after(remote: &PeerConnection, limit: u64) -> Option<u64> {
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
        tokio::time::sleep(Duration::from_millis(200)).await;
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
    tokio::time::sleep(Duration::from_millis(200)).await;
    keepalive.send(KEEPALIVE_DONE.to_vec()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    tokio::time::pause();
    for _ in 0..6 {
        assert_eq!(closed_after(&net.remote, 100).await, None);
        net.lc.close_idle_connections(&mut net.pm).await;
        assert!(net.lc.has_connection(&net.peer));
    }
    tokio::time::resume();

    let txsubmission = net.remote.txsubmission_client_channel.take().unwrap();
    txsubmission.send(vec![0x82]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    tokio::time::pause();
    let closed = closed_after(&net.remote, 600).await;
    assert!(
        closed.is_some_and(|secs| (90..=110).contains(&secs)),
        "closed after {closed:?} s"
    );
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
        pm.add_local_root_group(LocalRootGroupInfo {
            name: "neighbour".into(),
            addrs: vec![peer],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall: false,
            advertise: false,
            trustable: true,
        });
    }
    if promoted {
        lc.promote_to_hot(peer, &mut pm).await.unwrap();
    }
    lc.close_idle_connections(&mut pm).await;
    assert_eq!(
        lc.inbound_connection_count(),
        usize::from(lc.has_connection(&peer))
    );
    lc.has_connection(&peer)
}

/// A connection our own governor uses is its to give up (`CommitRemote`
/// answers `KeepTr`): one it promoted, or a duplex one to a local root.
#[tokio::test(flavor = "multi_thread")]
async fn an_idle_connection_that_we_use_stays() {
    assert!(!stays(false, false, false).await, "nobody uses it");
    assert!(stays(false, false, true).await, "promoted to hot");
    assert!(stays(true, false, false).await, "a local root");
    assert!(
        !stays(true, true, false).await,
        "our clients cannot run on an initiator-only connection"
    );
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
    let parked = || -> ServerProtocolTaskFn {
        std::sync::Arc::new(|_channel, cancel| {
            Box::pin(async move {
                cancel.cancelled().await;
                ServerProtocolOutcome::Cancelled
            })
        })
    };
    remote
        .start_server_protocols(
            parked(),
            parked(),
            parked(),
            keepalive_server_task(addr),
            parked(),
        )
        .unwrap();
    lc.register_warm_connection(addr, dialled.unwrap(), 1.0, &mut pm)
        .unwrap();

    // An hour, in steps short enough for the pings to be answered: the clock
    // is ours, the sockets are real.
    tokio::time::pause();
    for step in 1..=720 {
        tokio::time::advance(Duration::from_secs(5)).await;
        for _ in 0..4 {
            std::thread::sleep(Duration::from_micros(250));
            for _ in 0..70 {
                tokio::task::yield_now().await;
            }
        }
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
