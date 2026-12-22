//! An error in any initiator mini-protocol ends the whole connection at once.
//!
//! Every mini-protocol, initiator or responder, is a job of the connection's
//! mux, and `monitor` answers a job's exception by failing the mux
//! (network-mux 1.2.0.0 `Network/Mux.hs`, `EventJobResult (MiniProtocolException
//! ..)`: `writeTVar muxStatus (Failed e)`, `throwIO e`). The peer selection
//! governor's `peerMonitoringLoop` (`PeerStateActions.hs` L662-775) sees it at
//! once and records a failure. These tests run the node's own client tasks
//! against a remote over a real TCP connection.

use super::connection_lifecycle::{keepalive_server_task, ConnectionLifecycleManager};
use super::handshake_reply_tests::{with_node, with_node_then};
use super::idle_inbound_tests::{closed_after, connect, PING, PONG};
use super::networking::{NodePeerManager, PeerManagerConfig};
use super::peer_connection::{PeerConnection, ServerProtocolOutcome, ServerProtocolTaskFn};
use crate::config::{AcceptedConnectionsLimit, NodeConfig};
use dugite_network::peer::governor::GovernorAction;
use dugite_network::peer::manager::PeerSource;
use dugite_network::MuxChannel;
use std::net::SocketAddr;
use std::time::Duration;

const MAGIC: u64 = 764_824_073;

/// Much shorter than the 2 s dead-connection sweep.
const AT_ONCE: Duration = Duration::from_millis(1_000);

struct Us {
    lc: ConnectionLifecycleManager,
    pm: NodePeerManager,
}

impl Us {
    fn new() -> Self {
        Self {
            lc: ConnectionLifecycleManager::new_for_test(),
            pm: NodePeerManager::new(PeerManagerConfig::default()),
        }
    }

    /// Dial a remote whose responders the test plays by hand.
    async fn dial(&mut self) -> (SocketAddr, PeerConnection) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        self.pm.inner.add_peer(addr, PeerSource::Ledger);
        let accept = async {
            let (stream, peer) = listener.accept().await.unwrap();
            PeerConnection::accept(stream, peer, MAGIC, false, true)
                .await
                .unwrap()
        };
        let dial = async {
            let conn = PeerConnection::connect(addr, MAGIC, false, true, None, None)
                .await
                .unwrap();
            self.lc
                .register_warm_connection(addr, conn, 1.0, &mut self.pm)
                .unwrap();
        };
        let ((), remote) = tokio::join!(dial, accept);
        (addr, remote)
    }

    /// The connection to `addr` ends within `limit` with one failure recorded
    /// against the peer, and the remote sees it close.
    async fn assert_torn_down(
        &mut self,
        addr: SocketAddr,
        remote: &PeerConnection,
        limit: Duration,
    ) {
        let died = self.lc.death_notice();
        tokio::time::timeout(limit, died.notified())
            .await
            .expect("the connection's end is reported at once");
        self.lc.cleanup_dead_connections(&mut self.pm).await;
        assert!(!self.lc.has_connection(&addr), "the connection is gone");
        assert_eq!(
            self.pm.inner.get_peer(&addr).map(|p| p.failure_count),
            Some(1),
            "one failure is recorded against the peer"
        );
        tokio::time::timeout(AT_ONCE, async {
            while remote.is_alive() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the remote sees the connection close");
    }
}

async fn recv(ch: &mut MuxChannel) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(5), ch.recv())
        .await
        .expect("a message from our client")
        .unwrap()
        .to_vec()
}

/// A TxSubmission2 request over `StIdle`'s 65 535 byte limit
/// (`byteLimitsTxSubmission2`) ends the connection.
#[tokio::test(flavor = "multi_thread")]
async fn an_oversize_tx_request_ends_the_connection() {
    let mut us = Us::new();
    let (addr, mut remote) = us.dial().await;
    let mut tx = remote.txsubmission_server_channel.take().unwrap();
    us.lc.promote_to_hot(addr, &mut us.pm).await.unwrap();
    assert_eq!(recv(&mut tx).await, [0x81, 0x06], "MsgInit");

    // MsgRequestTxs with 2000 34-byte ids.
    let mut request = vec![0x82, 0x02, 0x9f];
    for _ in 0..2_000 {
        request.extend_from_slice(&[0x82, 0x06, 0x58, 0x20]);
        request.extend_from_slice(&[0xab; 32]);
    }
    request.push(0xff);
    assert!(request.len() > 65_535);
    tx.send(request).await.unwrap();

    us.assert_torn_down(addr, &remote, AT_ONCE).await;
}

/// An undecodable TxSubmission2 message ends the connection.
#[tokio::test(flavor = "multi_thread")]
async fn an_undecodable_tx_request_ends_the_connection() {
    let mut us = Us::new();
    let (addr, mut remote) = us.dial().await;
    let mut tx = remote.txsubmission_server_channel.take().unwrap();
    us.lc.promote_to_hot(addr, &mut us.pm).await.unwrap();
    recv(&mut tx).await;
    // A one-element array with an unknown message tag.
    tx.send(vec![0x81, 0x18, 0x63]).await.unwrap();
    us.assert_torn_down(addr, &remote, AT_ONCE).await;
}

/// ChainSync `MsgDone` is the client's to send: from the server it is an
/// agency violation, which the typed protocol cannot decode.
#[tokio::test(flavor = "multi_thread")]
async fn a_chainsync_server_sending_msg_done_ends_the_connection() {
    let mut us = Us::new();
    let (addr, mut remote) = us.dial().await;
    let mut cs = remote.chainsync_server_channel.take().unwrap();
    us.lc.promote_to_hot(addr, &mut us.pm).await.unwrap();
    // MsgFindIntersect, answered with MsgIntersectFound(origin, tip origin).
    recv(&mut cs).await;
    cs.send(vec![0x83, 0x05, 0x80, 0x82, 0x80, 0x00])
        .await
        .unwrap();
    // MsgRequestNext, answered with MsgDone.
    recv(&mut cs).await;
    cs.send(vec![0x81, 0x07]).await.unwrap();
    us.assert_torn_down(addr, &remote, AT_ONCE).await;
}

/// A wrong KeepAlive cookie (Haskell `KeepAliveCookieMissmatch`) ends the
/// connection.
#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_keepalive_cookie_ends_the_connection() {
    let mut us = Us::new();
    let (addr, mut remote) = us.dial().await;
    let mut ka = remote.keepalive_server_channel.take().unwrap();
    let ping = recv(&mut ka).await;
    assert_eq!(ping[..2], [0x82, 0x00], "MsgKeepAlive");
    let cookie: u16 = minicbor::decode(&ping[2..]).unwrap();
    let mut pong = vec![0x82, 0x01, 0x19];
    pong.extend_from_slice(&(cookie ^ 0x4000).to_be_bytes());
    ka.send(pong).await.unwrap();
    us.assert_torn_down(addr, &remote, AT_ONCE).await;
}

/// An undecodable PeerSharing reply ends the connection, and gives back the
/// node-wide request slot: after two such peers a third is still asked.
#[tokio::test(flavor = "multi_thread")]
async fn an_undecodable_peer_sharing_reply_ends_the_connection() {
    let mut us = Us::new();
    for _ in 0..3 {
        let (addr, mut remote) = us.dial().await;
        let mut ps = remote.peersharing_server_channel.take().unwrap();
        us.lc
            .handle_governor_action(GovernorAction::PeerShareRequest(addr), &mut us.pm)
            .await;
        assert_eq!(recv(&mut ps).await, [0x82, 0x00, 0x08], "MsgShareRequest 8");
        ps.send(vec![0x81, 0x18, 0x63]).await.unwrap();
        us.assert_torn_down(addr, &remote, AT_ONCE).await;
    }
}

/// A PeerSharing request has 60 s for its reply: `timeLimitsPeerSharing`'s
/// `SingBusy = longWait` (ouroboros-network 2.1.1.0 `PeerSharing/Codec.hs`,
/// `Protocol/Limits.hs` L114-115). The peer answers our pings meanwhile, so no
/// other limit ends the connection. The clock is paused, the sockets are real.
#[tokio::test]
async fn an_unanswered_peer_sharing_request_is_given_60_seconds() {
    let mut us = Us::new();
    let (addr, mut remote) = us.dial().await;
    let silent = || -> ServerProtocolTaskFn {
        std::sync::Arc::new(|_channel, cancel| {
            Box::pin(async move {
                cancel.cancelled().await;
                ServerProtocolOutcome::Cancelled
            })
        })
    };
    remote
        .start_server_protocols(
            silent(),
            silent(),
            silent(),
            keepalive_server_task(addr),
            silent(),
        )
        .unwrap();
    us.lc
        .handle_governor_action(GovernorAction::PeerShareRequest(addr), &mut us.pm)
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    tokio::time::pause();
    let closed = closed_after(&remote, 600).await;
    assert!(
        closed.is_some_and(|secs| (55..=75).contains(&secs)),
        "closed after {closed:?} s"
    );
}

/// `Node::run` accounts for a closed connection when it closes, not at its
/// next 2 s sweep: with one inbound slot, the next peer gets in at once. Each
/// round starts just after the slot was freed, so with the sweep alone a round
/// takes nearly 2 s.
#[test]
fn a_closed_connection_frees_its_slot_at_once() {
    const ROUNDS: u32 = 5;
    let one_slot = |config: &mut NodeConfig| {
        config.accepted_connections_limit = Some(AcceptedConnectionsLimit {
            hard_limit: 1,
            soft_limit: 1,
            delay: 0.0,
        });
        // The retries below are many connections from one address.
        config.per_ip_rate_limit_n2n = 1000;
    };
    with_node("slot_at_once", one_slot, |node| async move {
        let admitted = || async {
            loop {
                let mut conn = connect(node.n2n, node.magic, true).await;
                let mut keepalive = conn.keepalive_client_channel.take().unwrap();
                if keepalive.send(PING.to_vec()).await.is_ok()
                    && keepalive.recv().await.is_ok_and(|reply| reply == PONG)
                {
                    return conn;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let mut held = admitted().await;
        let start = std::time::Instant::now();
        for _ in 0..ROUNDS {
            held.shutdown().await;
            held = admitted().await;
        }
        let average = start.elapsed() / ROUNDS;
        assert!(average < Duration::from_secs(1), "{average:?} a round");
    });
}

/// `TimeWaitTimeout` in the config file is the lifecycle manager's.
#[test]
fn node_run_takes_the_time_wait_from_the_config() {
    with_node_then(
        "time_wait",
        |config| config.time_wait_timeout = 7.0,
        |node| async move {
            connect(node.n2n, node.magic, true).await;
        },
        |node| {
            let lifecycle = node.connection_lifecycle.as_ref().unwrap();
            assert_eq!(lifecycle.time_wait(), Duration::from_secs(7));
        },
    );
}

/// The remote closing the bearer is reported at once, not at the next sweep.
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_bearer_is_reported_at_once() {
    let mut us = Us::new();
    let (addr, mut remote) = us.dial().await;
    remote.shutdown().await;
    us.assert_torn_down(addr, &remote, AT_ONCE).await;
}

/// Our own teardown of a connection is not a failure of the peer's.
#[tokio::test(flavor = "multi_thread")]
async fn a_demotion_to_cold_records_no_failure() {
    let mut us = Us::new();
    let (addr, _remote) = us.dial().await;
    us.lc.promote_to_hot(addr, &mut us.pm).await.unwrap();
    us.lc.demote_to_cold(addr, &mut us.pm).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    us.lc.cleanup_dead_connections(&mut us.pm).await;
    assert_eq!(
        us.pm.inner.get_peer(&addr).map(|p| p.failure_count),
        Some(0)
    );
}
