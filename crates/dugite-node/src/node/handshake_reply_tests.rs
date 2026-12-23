//! A handshake reply reaches the peer before we close the connection.
//!
//! The peer is a plain socket that writes and reads mux frames itself, so that
//! it can also propose what our own client never would.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use dugite_primitives::era::Era;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};

use super::empty_topology_tests::{counted_clock, with_hang_guard};
use super::era_tag_tests::Harness;
use super::peer_connection::{AnsweredQueries, AnsweredQuery, PeerConnection, PeerConnectionError};
use crate::config::NodeConfig;
use crate::topology::Topology;

const PV: u64 = 10;
pub(super) const MAGIC: u32 = 764_824_073;

/// The first bytes of a reply: `MsgAcceptVersion`, `MsgRefuse` with each of its
/// three reasons, `MsgQueryReply`.
pub(super) const ACCEPT: &[u8] = &[0x83, 0x01];
const REFUSE_VERSION_MISMATCH: &[u8] = &[0x82, 0x02, 0x82, 0x00];
const REFUSE_DECODE_ERROR: &[u8] = &[0x82, 0x02, 0x83, 0x01];
const REFUSE_REFUSED: &[u8] = &[0x82, 0x02, 0x83, 0x02];
const QUERY_REPLY: &[u8] = &[0x82, 0x03];

pub(super) const HANDSHAKE: u16 = 0;
const CHAINSYNC: u16 = 2;
const LOCAL_TX_MONITOR: u16 = 9;

pub(super) fn n2n_data(magic: u32, query: bool) -> Vec<u8> {
    let mut data = vec![0x84, 0x1a];
    data.extend(magic.to_be_bytes());
    data.extend([0xf4, 0x00, if query { 0xf5 } else { 0xf4 }]);
    data
}

pub(super) fn n2c_data(magic: u32, query: bool) -> Vec<u8> {
    let mut data = vec![0x82, 0x1a];
    data.extend(magic.to_be_bytes());
    data.push(if query { 0xf5 } else { 0xf4 });
    data
}

/// `MsgProposeVersions` with these versions, as on the wire.
pub(super) fn proposal(versions: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut msg = vec![0x82, 0x00, 0xa0 | versions.len() as u8];
    for (version, data) in versions {
        msg.push(0x19);
        msg.extend(version.to_be_bytes());
        msg.extend(data);
    }
    msg
}

/// One mux frame. The top bit of `protocol` is the sender's direction.
pub(super) fn frame(protocol: u16, payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![0; 4];
    frame.extend(protocol.to_be_bytes());
    frame.extend((payload.len() as u16).to_be_bytes());
    frame.extend(payload);
    frame
}

/// Send `message` as the initiator.
pub(super) async fn send<S: AsyncWrite + Unpin>(stream: &mut S, protocol: u16, message: &[u8]) {
    for payload in message.chunks(12_288) {
        let frame = frame(protocol, payload);
        stream.write_all(&frame).await.expect("an open connection");
    }
}

/// The payload of the next frame, or the error that ended the connection.
pub(super) async fn receive<S: AsyncRead + Unpin>(stream: &mut S) -> std::io::Result<Vec<u8>> {
    let read = async {
        let mut header = [0; 8];
        stream.read_exact(&mut header).await?;
        let mut payload = vec![0; usize::from(u16::from_be_bytes([header[6], header[7]]))];
        stream.read_exact(&mut payload).await?;
        Ok(payload)
    };
    tokio::time::timeout(Duration::from_secs(20), read)
        .await
        .expect("an answer or a close")
}

#[track_caller]
pub(super) fn assert_reply(reply: std::io::Result<Vec<u8>>, expected: &[u8]) {
    let reply = reply.expect("a reply before the close");
    assert!(reply.starts_with(expected), "{reply:02x?}");
}

/// Whether the connection is still open after `time`.
async fn open_after<S: AsyncRead + Unpin>(stream: &mut S, time: Duration) -> bool {
    tokio::time::timeout(time, stream.read(&mut [0]))
        .await
        .is_err()
}

pub(super) type Accepted = Result<PeerConnection, PeerConnectionError>;

/// Propose `msg` to `PeerConnection::accept` over TCP, and return its reply and
/// its result.
async fn propose(msg: &[u8]) -> (TcpStream, std::io::Result<Vec<u8>>, Accepted) {
    propose_then(msg, |accepted| accepted).await
}

/// As [`propose`], doing `then` with the result at once.
async fn propose_then<R>(
    msg: &[u8],
    then: impl FnOnce(Accepted) -> R,
) -> (TcpStream, std::io::Result<Vec<u8>>, R) {
    propose_to(false, msg, then).await
}

/// As [`propose_then`]; `peer_sharing` is our side's.
pub(super) async fn propose_to<R>(
    peer_sharing: bool,
    msg: &[u8],
    then: impl FnOnce(Accepted) -> R,
) -> (TcpStream, std::io::Result<Vec<u8>>, R) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ((stream, reply), accepted) = tokio::join!(
        async {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            send(&mut stream, HANDSHAKE, msg).await;
            let reply = receive(&mut stream).await;
            (stream, reply)
        },
        async {
            let (stream, peer) = listener.accept().await.unwrap();
            let magic = u64::from(MAGIC);
            then(PeerConnection::accept(stream, peer, magic, false, peer_sharing).await)
        }
    );
    (stream, reply, accepted)
}

/// A refused peer is told why.
#[tokio::test]
async fn a_wrong_magic_is_refused_before_the_close() {
    let (_, reply, accepted) = propose(&proposal(&[(14, n2n_data(MAGIC + 1, false))])).await;
    assert_reply(reply, REFUSE_REFUSED);
    assert!(accepted.is_err());
}

#[tokio::test]
async fn an_unknown_version_is_refused_before_the_close() {
    let (_, reply, accepted) = propose(&proposal(&[(13, n2n_data(MAGIC, false))])).await;
    assert_reply(reply, REFUSE_VERSION_MISMATCH);
    assert!(accepted.is_err());
}

/// `acceptOrRefuse` (ouroboros-network 2.1.1.0 `Handshake/Client.hs` L197-210)
/// decodes the version data of the greatest common version, and refuses with
/// `HandshakeDecodeError` if it cannot.
#[tokio::test]
async fn undecodable_version_data_is_refused_before_the_close() {
    let msg = proposal(&[(14, n2n_data(MAGIC, false)), (15, vec![0x80])]);
    let (_, reply, accepted) = propose(&msg).await;
    assert_reply(reply, REFUSE_DECODE_ERROR);
    assert!(accepted.is_err());
}

/// The version data of a lower version is not looked at.
#[tokio::test]
async fn undecodable_version_data_of_a_lower_version_does_not_matter() {
    let msg = proposal(&[(14, vec![0x80]), (15, n2n_data(MAGIC, false))]);
    let (_, reply, accepted) = propose(&msg).await;
    assert_reply(reply, ACCEPT);
    assert_eq!(accepted.unwrap().version, 15);
}

#[tokio::test]
async fn a_version_query_is_answered_before_the_close() {
    let (_, reply, accepted) = propose(&proposal(&[(14, n2n_data(MAGIC, true))])).await;
    assert_reply(reply, QUERY_REPLY);
    assert!(accepted.is_err(), "no protocols run on a query");
}

/// A connection whose version query `accept` has answered, and its peer.
async fn answered_query() -> (TcpStream, AnsweredQuery) {
    let (stream, reply, accepted) = propose(&proposal(&[(14, n2n_data(MAGIC, true))])).await;
    assert_reply(reply, QUERY_REPLY);
    match accepted {
        Err(PeerConnectionError::Queried(_, query)) => (stream, query),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("protocols run on a query"),
    }
}

/// `handshake_QUERY_SHUTDOWN_DELAY` (ouroboros-network 2.1.1.0
/// `Protocol/Handshake.hs` L282-283).
#[tokio::test]
async fn a_querier_has_20_seconds_to_close() {
    let (mut stream, query) = answered_query().await;
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    query.close().await;
    assert_eq!(start.elapsed().as_secs(), 20);
    tokio::time::resume();
    assert!(!open_after(&mut stream, Duration::from_secs(5)).await);
}

#[tokio::test]
async fn the_wait_ends_when_the_querier_closes() {
    let (stream, query) = answered_query().await;
    drop(stream);
    tokio::time::timeout(Duration::from_secs(10), query.close())
        .await
        .expect("still waiting for a peer that has closed");
}

/// More than any ingress queue holds: queued, it would end the mux.
#[tokio::test]
async fn what_a_querier_still_sends_is_not_queued() {
    let (mut stream, query) = answered_query().await;
    AnsweredQueries::new().leave_open(query);
    send(&mut stream, CHAINSYNC, &vec![0; 5 * 1024 * 1024]).await;
    assert!(open_after(&mut stream, Duration::from_millis(500)).await);
}

#[tokio::test]
async fn a_query_past_the_cap_is_closed_at_once() {
    let queries = AnsweredQueries::with_capacity(1);
    let (mut first, query) = answered_query().await;
    queries.leave_open(query);
    let query = proposal(&[(14, n2n_data(MAGIC, true))]);
    let (mut second, reply, ()) = propose_then(&query, |accepted| match accepted {
        Err(PeerConnectionError::Queried(_, query)) => queries.leave_open(query),
        _ => panic!("not a query"),
    })
    .await;
    assert_reply(reply, QUERY_REPLY);
    assert!(!open_after(&mut second, Duration::from_secs(5)).await);
    assert!(open_after(&mut first, Duration::from_millis(100)).await);
}

/// A peer that closes its sending side with its proposal still reads the
/// answer: Haskell's handshake server writes it without reading on.
#[tokio::test]
async fn a_peer_that_only_reads_on_gets_its_reply() {
    // Many times: the end of the stream races with the reply.
    for _ in 0..50 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (reply, _) = tokio::join!(
            async {
                let mut stream = TcpStream::connect(addr).await.unwrap();
                let msg = proposal(&[(14, n2n_data(MAGIC + 1, false))]);
                send(&mut stream, HANDSHAKE, &msg).await;
                stream.shutdown().await.unwrap();
                receive(&mut stream).await
            },
            async {
                let (stream, peer) = listener.accept().await.unwrap();
                PeerConnection::accept(stream, peer, u64::from(MAGIC), false, false).await
            }
        );
        assert_reply(reply, REFUSE_REFUSED);
    }
}

/// Where a running node can be reached.
pub(super) struct Target {
    pub(super) n2n: SocketAddr,
    pub(super) magic: u64,
    pub(super) socket: PathBuf,
}

/// A free loopback address for a node to listen on. It is below the ephemeral
/// ports, so no other test in this process is given it before the node binds.
fn free_addr() -> SocketAddr {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let base = (std::process::id() % 9000) as u16;
    loop {
        let port = 20_000 + (base + NEXT.fetch_add(1, Ordering::Relaxed)) % 9000;
        if let Ok(free) = std::net::TcpListener::bind(("127.0.0.1", port)) {
            return free.local_addr().unwrap();
        }
    }
}

/// A node with no configured peers, before `Node::run`.
pub(super) async fn node_without_peers(
    configure: impl FnOnce(&mut NodeConfig),
) -> (Harness, Target) {
    let mut h = Harness::new(PV).await;
    let (tip, _) = h.bootstrap(Era::Conway, PV).await;
    let path = h.dir.path().join("topology.json");
    std::fs::write(&path, r#"{ "localRoots": [], "publicRoots": [] }"#).unwrap();
    h.node.topology = Topology::load(&path).unwrap();
    h.node.topology_path = path;
    let (clock, _) = counted_clock(&h, tip + 1, 50).await;
    h.node.slot_clock_now_for_test = Some(clock);
    h.node.listen_addr = free_addr();
    configure(&mut h.node.config);
    let target = Target {
        n2n: h.node.listen_addr,
        magic: h.node.network_magic,
        socket: h.node.socket_path.clone(),
    };
    (h, target)
}

/// Run a node with no configured peers, and `peers` against it.
pub(super) fn with_node<F, Fut>(
    name: &'static str,
    configure: impl FnOnce(&mut NodeConfig) + Send + 'static,
    peers: F,
) where
    F: FnOnce(Target) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()>,
{
    with_node_then(name, configure, peers, |_| {});
}

/// As [`with_node`], and look at the node once `peers` is done.
pub(super) fn with_node_then<F, Fut>(
    name: &'static str,
    configure: impl FnOnce(&mut NodeConfig) + Send + 'static,
    peers: F,
    then: impl FnOnce(&super::Node) + Send + 'static,
) where
    F: FnOnce(Target) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()>,
{
    with_hang_guard(name, move || async move {
        let (mut h, target) = node_without_peers(configure).await;
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = peers(target) => {}
        }
        then(&h.node);
    });
}

/// Repeat `connect` until the node listens.
pub(super) async fn once_up<S, Fut>(connect: impl Fn() -> Fut) -> S
where
    Fut: std::future::Future<Output = std::io::Result<S>>,
{
    let start = Instant::now();
    loop {
        match connect().await {
            Ok(stream) => return stream,
            Err(e) if start.elapsed() > Duration::from_secs(60) => panic!("no connection: {e}"),
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// An answered query takes no inbound slot while its peer holds it open:
/// Haskell drops it from the connection manager's state before it waits.
/// (The entry that holds the peer's place in the per-IP count is the one that
/// counts against the hard limit.)
#[test]
fn an_answered_query_frees_its_slot() {
    let one_slot = |config: &mut NodeConfig| {
        config.accepted_connections_limit = Some(crate::config::AcceptedConnectionsLimit {
            hard_limit: 1,
            soft_limit: 1,
            delay: 0.0,
        });
        // The attempts below all come from one address.
        config.per_ip_rate_limit_n2n = 1000;
    };
    with_node("query_slot", one_slot, |node| async move {
        let magic = node.magic as u32;
        let mut querier = once_up(|| TcpStream::connect(node.n2n)).await;
        send(
            &mut querier,
            HANDSHAKE,
            &proposal(&[(14, n2n_data(magic, true))]),
        )
        .await;
        assert_reply(receive(&mut querier).await, QUERY_REPLY);
        // The node frees the slot just after it has written the reply, so an
        // attempt or two may still find it taken. A slot held for the querier's
        // 20 s is not free by the limit.
        let proposal = proposal(&[(14, n2n_data(magic, false))]);
        let start = Instant::now();
        let reply = loop {
            let mut other = TcpStream::connect(node.n2n).await.unwrap();
            // A refused connection may be closed before we have sent.
            let _ = other.write_all(&frame(HANDSHAKE, &proposal)).await;
            match receive(&mut other).await {
                Err(_) if start.elapsed() < Duration::from_secs(8) => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                reply => break reply,
            }
        };
        assert_reply(reply, ACCEPT);
        assert!(
            open_after(&mut querier, Duration::from_millis(100)).await,
            "the close is the querier's for 20 s"
        );
    });
}

/// Node-to-client refusals and query replies arrive too, and a queried
/// connection runs no mini-protocol: ouroboros-network runs both kinds of
/// connection with the same `makeConnectionHandler`.
#[test]
fn a_local_client_gets_its_handshake_reply() {
    with_node(
        "n2c_replies",
        |_| {},
        |node| async move {
            const V23: u16 = 23 | 0x8000;
            let magic = node.magic as u32;
            for (versions, expected) in [
                (vec![(V23, n2c_data(magic + 1, false))], REFUSE_REFUSED),
                (
                    vec![(9 | 0x8000, n2c_data(magic, false))],
                    REFUSE_VERSION_MISMATCH,
                ),
                (vec![(V23, vec![0x80])], REFUSE_DECODE_ERROR),
            ] {
                let mut client = once_up(|| UnixStream::connect(&node.socket)).await;
                send(&mut client, HANDSHAKE, &proposal(&versions)).await;
                assert_reply(receive(&mut client).await, expected);
                assert!(
                    !open_after(&mut client, Duration::from_secs(5)).await,
                    "a refused connection stays open"
                );
            }

            let mut client = UnixStream::connect(&node.socket).await.unwrap();
            let query = proposal(&[(V23, n2c_data(magic, true))]);
            send(&mut client, HANDSHAKE, &query).await;
            assert_reply(receive(&mut client).await, QUERY_REPLY);
            // MsgAcquire, which a running LocalTxMonitor answers.
            send(&mut client, LOCAL_TX_MONITOR, &[0x81, 0x01]).await;
            assert!(
                open_after(&mut client, Duration::from_secs(2)).await,
                "answered or closed"
            );
        },
    );
}
