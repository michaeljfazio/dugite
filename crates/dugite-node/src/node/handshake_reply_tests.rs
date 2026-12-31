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
use super::peer_connection::{PeerConnection, PeerConnectionError};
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
pub(super) async fn open_after<S: AsyncRead + Unpin>(stream: &mut S, time: Duration) -> bool {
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

/// `MsgProposeVersions` with these keys and values, each as on the wire.
fn raw_proposal(entries: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut msg = vec![0x82, 0x00, 0xb9];
    msg.extend((entries.len() as u16).to_be_bytes());
    for (key, data) in entries {
        msg.extend_from_slice(key);
        msg.extend_from_slice(data);
    }
    msg
}

/// `codecHandshake` (ouroboros-network 2.1.1.0 `Protocol/Handshake/Codec.hs`) fails
/// on these, and the connection is closed without a reply.
#[tokio::test]
async fn a_proposal_that_does_not_decode_gets_no_reply() {
    let data = n2n_data(MAGIC, false);
    let entry = [&[0x0e], &data[..]].concat();
    let too_long = [&[0x59, 0x16, 0x80][..], &[0; 5760]].concat();
    for (msg, what) in [
        (
            raw_proposal(&[(&[15], &data), (&[14], &data)]),
            "out of order",
        ),
        (
            raw_proposal(&[(&[14], &data), (&[14], &data)]),
            "duplicated",
        ),
        // The unknown one between them does not start the order anew.
        (
            raw_proposal(&[(&[15], &data), (&[3], &data), (&[14], &data)]),
            "out of order around an unknown one",
        ),
        (
            [&[0x83, 0x00, 0xa1][..], &entry, &[0x00]].concat(),
            "a list of three",
        ),
        (
            [&[0x9f, 0x00, 0xa1][..], &entry, &[0xff]].concat(),
            "a list of indefinite length",
        ),
        (
            [&[0x82, 0x00, 0xbf][..], &entry, &[0xff]].concat(),
            "a map of indefinite length",
        ),
        (
            raw_proposal(&[(&[14], &data), (&[0x18, 99], &too_long)]),
            "more than 5760 bytes",
        ),
    ] {
        let (_, reply, accepted) = propose(&msg).await;
        assert!(reply.is_err(), "{what}: {reply:02x?}");
        assert!(accepted.is_err(), "{what}");
    }
}

/// `decodeVersions` skips a version it does not know, whatever its key is and
/// wherever it stands, and has no limit on their number.
#[tokio::test]
async fn unknown_versions_do_not_matter() {
    let data = n2n_data(MAGIC, false);
    let known: [(&[u8], &[u8]); 2] = [(&[14], &data), (&[15], &data)];
    for (key, what) in [
        (&[0x18, 99][..], "99"),
        (&[13], "13"),
        (&[16], "16, which cardano-node does not offer by default"),
        (&[0x20], "-1"),
        (&[0x1a, 0x00, 0x01, 0x00, 0x0e], "65550"),
        (
            &[0x1b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
            "2^64 - 1",
        ),
        (&[0xc2, 0x41, 0x0f], "15 as a bignum"),
        (&[0x61, b'x'], "a text"),
        (&[0x81, 0x0f], "a list"),
    ] {
        for at in 0..=known.len() {
            let mut entries = known.to_vec();
            entries.insert(at, (key, &[0x80]));
            let (_, reply, accepted) = propose(&raw_proposal(&entries)).await;
            assert_reply(reply, ACCEPT);
            assert_eq!(accepted.unwrap().version, 15, "{what} at {at}");
        }
    }

    let mut many: Vec<(&[u8], &[u8])> = vec![(&[0x18, 99], &[0x80]); 1000];
    many.extend(known);
    let (_, reply, accepted) = propose(&raw_proposal(&many)).await;
    assert_reply(reply, ACCEPT);
    assert_eq!(accepted.unwrap().version, 15);
}

/// `TInt 14`, however many bytes it takes.
#[tokio::test]
async fn a_version_number_may_be_longer_than_it_needs() {
    let data = n2n_data(MAGIC, false);
    let key = [0x1b, 0, 0, 0, 0, 0, 0, 0, 14];
    let (_, reply, accepted) = propose(&raw_proposal(&[(&key, &data)])).await;
    assert_reply(reply, ACCEPT);
    assert_eq!(accepted.unwrap().version, 14);
}

/// What `nodeToNodeCodecCBORTerm` (cardano-diffusion 1.4.1.0
/// `NodeToNode/Version.hs`) does not decode is a `HandshakeDecodeError`, also
/// where the magic is another one.
#[tokio::test]
async fn version_data_out_of_bound_is_a_decode_error() {
    let mut magic = vec![0x84, 0x1b, 0, 0, 0, 1];
    magic.extend(MAGIC.to_be_bytes());
    magic.extend([0xf4, 0x00, 0xf4]);
    let mut sharing = n2n_data(MAGIC, false);
    sharing[7] = 0x02;
    let mut five = n2n_data(MAGIC, false);
    five[0] = 0x85;
    five.push(0xf4);
    for (data, what) in [
        (magic, "a magic above 32 bits"),
        (sharing, "peerSharing 2"),
        (five, "the version data of 16"),
    ] {
        let (_, reply, accepted) = propose(&proposal(&[(14, data)])).await;
        let reply = reply.expect(what);
        assert!(
            reply.starts_with(REFUSE_DECODE_ERROR),
            "{what}: {reply:02x?}"
        );
        assert!(accepted.is_err(), "{what}");
    }
}

/// A refusal quotes the data it refuses, which can make it longer than one SDU. All of it
/// arrives before the close.
#[tokio::test]
async fn a_long_refusal_arrives_whole() {
    let data = [&[0x99, 0x15, 0xe0][..], &[0x01; 5600]].concat();
    let (mut stream, first, accepted) = propose(&proposal(&[(14, data)])).await;
    assert!(accepted.is_err());
    let mut reply = first.unwrap();
    while let Ok(more) = receive(&mut stream).await {
        reply.extend(more);
    }
    let text = format!(
        "unexpected encoding when decoding NodeToNodeVersionData: TList [{}]",
        vec!["TInt 1"; 5600].join(",")
    );
    let mut expected = [REFUSE_DECODE_ERROR, &[0x0e, 0x79]].concat();
    expected.extend((text.len() as u16).to_be_bytes());
    expected.extend(text.bytes());
    assert!(expected.len() > 3 * 12_288);
    assert_eq!(reply.len(), expected.len());
    assert!(reply == expected);
}

/// `Map.keys` of our versions in `acceptOrRefuse`.
#[tokio::test]
async fn a_version_mismatch_lists_our_versions_in_ascending_order() {
    let (_, reply, _) = propose(&proposal(&[(13, n2n_data(MAGIC, false))])).await;
    assert_eq!(
        reply.unwrap(),
        [REFUSE_VERSION_MISMATCH, &[0x82, 14, 15]].concat()
    );
}

#[tokio::test]
async fn a_version_query_is_answered_before_the_close() {
    let (_, reply, accepted) = propose(&proposal(&[(14, n2n_data(MAGIC, true))])).await;
    assert_reply(reply, QUERY_REPLY);
    assert!(accepted.is_err(), "no protocols run on a query");
}

/// Whether we take `reply` to our own proposal for an accepted version.
async fn connects_on(reply: &[u8]) -> bool {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (_peer, connection) = tokio::join!(
        async {
            let (mut stream, _) = listener.accept().await.unwrap();
            receive(&mut stream).await.expect("a proposal");
            // The top bit: from the responder.
            let frame = frame(HANDSHAKE | 0x8000, reply);
            stream.write_all(&frame).await.unwrap();
            stream
        },
        PeerConnection::connect(addr, u64::from(MAGIC), false, false, None, None)
    );
    connection.is_ok()
}

/// A peer we dial that answers with something else than an accept gets no
/// connection: a query reply, when we asked no query, is not even held to our
/// magic.
#[tokio::test]
async fn only_an_accepted_version_makes_a_connection() {
    let data = n2n_data(MAGIC, false);
    let answer = |head: &[u8]| [head, &data[..]].concat();
    assert!(
        connects_on(&answer(&[0x83, 0x01, 0x0e])).await,
        "accepts 14"
    );
    assert!(
        !connects_on(&answer(&[0x82, 0x03, 0xa1, 0x0e])).await,
        "query reply"
    );
    assert!(
        !connects_on(&answer(&[0x83, 0x01, 0x10])).await,
        "accepts 16"
    );
}

/// cardano-node 11.2.4 closes an answered version query at once: its accept thread closes
/// the socket when the connection manager says `Disconnected` (ouroboros-network 2.1.1.0
/// `Server.hs` L246-248), whatever `handshake_QUERY_SHUTDOWN_DELAY` the handler sleeps.
#[tokio::test]
async fn a_version_query_is_closed_once_it_is_answered() {
    let start = Instant::now();
    let (mut stream, reply, accepted) = propose(&proposal(&[(14, n2n_data(MAGIC, true))])).await;
    assert_reply(reply, QUERY_REPLY);
    assert!(matches!(accepted, Err(PeerConnectionError::Queried(_))));
    assert!(!open_after(&mut stream, Duration::from_secs(5)).await);
    assert!(start.elapsed() < Duration::from_secs(5));
}

/// The close does not cut the reply off for a querier that reads it later.
#[tokio::test]
async fn a_querier_that_reads_late_gets_the_whole_reply() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut stream = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let query = proposal(&[(14, n2n_data(MAGIC, true))]);
    send(&mut stream, HANDSHAKE, &query).await;
    let (ours, peer) = listener.accept().await.unwrap();
    let accepted = PeerConnection::accept(ours, peer, u64::from(MAGIC), false, false).await;
    assert!(matches!(accepted, Err(PeerConnectionError::Queried(_))));
    // Closed by now, and nothing of the reply read.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let data = n2n_data(MAGIC, false);
    let expected = [QUERY_REPLY, &[0xa2, 14], &data, &[15], &data].concat();
    assert_eq!(receive(&mut stream).await.unwrap(), expected);
    assert!(!open_after(&mut stream, Duration::from_secs(5)).await);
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
pub(super) fn free_addr() -> SocketAddr {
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

/// An answered query takes no inbound slot any more, though its peer does not close it.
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
        // The node frees the slot just after it has written the reply. Until then
        // the next peer waits in the listen queue.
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
            !open_after(&mut querier, Duration::from_secs(5)).await,
            "the node closes an answered query"
        );
    });
}

/// A client gets the answers of cardano-node 12.0.1, which offers versions 23 and 24
/// (`supportedNodeToClientVersions`, ouroboros-consensus 6.1.0.0 `Cardano/Node.hs` L361-362).
#[test]
fn a_local_client_gets_the_answer_of_cardano_node() {
    with_node(
        "n2c_answers",
        |_| {},
        |node| async move {
            let data = n2c_data(node.magic as u32, false);
            let v = |version: u16| {
                let [high, low] = (version | 0x8000).to_be_bytes();
                [0x19, high, low]
            };
            let only_magic = [&[0x81], &data[1..6]].concat();
            let mismatch = [
                REFUSE_VERSION_MISMATCH,
                &[0x82, 0x19, 0x80, 23, 0x19, 0x80, 24],
            ]
            .concat();
            let old: Vec<_> = (16..23).map(v).collect();
            let old: Vec<(&[u8], &[u8])> = old.iter().map(|key| (&key[..], &data[..])).collect();
            let v23 = v(23);
            let with_old = [&old[..], &[(&v23, &data)]].concat();
            let accepted = |version| [ACCEPT, &v(version)[..]].concat();
            for (msg, expected, what) in [
                (raw_proposal(&with_old), &accepted(23)[..], "16 to 23"),
                (
                    raw_proposal(&[(&v(23), &data), (&v(24), &data)]),
                    &accepted(24)[..],
                    "23 and 24",
                ),
                (raw_proposal(&old), &mismatch, "16 to 22"),
                (
                    raw_proposal(&[(&[23], &data)]),
                    &mismatch,
                    "23 without bit 15",
                ),
                (
                    raw_proposal(&[(&v(23), &only_magic)]),
                    REFUSE_DECODE_ERROR,
                    "[magic]",
                ),
                (
                    raw_proposal(&[(&v(23), &data), (&v(23), &data)]),
                    &[],
                    "23 twice",
                ),
            ] {
                let mut client = once_up(|| UnixStream::connect(&node.socket)).await;
                send(&mut client, HANDSHAKE, &msg).await;
                match receive(&mut client).await {
                    Ok(reply) => assert!(
                        !expected.is_empty() && reply.starts_with(expected),
                        "{what}: {reply:02x?}"
                    ),
                    Err(e) => assert!(expected.is_empty(), "{what}: {e}"),
                }
            }
        },
    );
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
            // MsgAcquire, which a running LocalTxMonitor answers. The connection may be
            // closed already.
            let acquire = frame(LOCAL_TX_MONITOR, &[0x81, 0x01]);
            let _ = client.write_all(&acquire).await;
            let end = tokio::time::timeout(Duration::from_secs(5), receive(&mut client)).await;
            assert!(end.expect("a close").is_err(), "answered");
        },
    );
}
