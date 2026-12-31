//! An error in any initiator mini-protocol ends the whole connection at once.
//!
//! Every mini-protocol, initiator or responder, is a job of the connection's
//! mux, and `monitor` answers a job's exception by failing the mux
//! (network-mux 1.2.0.0 `Network/Mux.hs`, `EventJobResult (MiniProtocolException
//! ..)`: `writeTVar muxStatus (Failed e)`, `throwIO e`). The peer selection
//! governor's `peerMonitoringLoop` (`PeerStateActions.hs` L662-775) sees it at
//! once and records a failure. These tests run the node's own client tasks
//! against a remote over a real TCP connection.

use super::connection_lifecycle::{
    keepalive_server_task, ConnectionLifecycleManager, PeerFailureKind,
};
use super::handshake_reply_tests::{with_node, with_node_then};
use super::idle_inbound_tests::{closed_after, connect, PING, PONG};
use super::networking::{NodePeerManager, PeerManagerConfig};
use super::peer_connection::{
    ClientProtocolOutcome, PeerConnection, ServerProtocolOutcome, ServerProtocolTaskFn,
};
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
    reports: tokio::sync::mpsc::Receiver<(SocketAddr, PeerFailureKind)>,
    pm: NodePeerManager,
}

impl Us {
    fn new() -> Self {
        let (lc, reports) = ConnectionLifecycleManager::new_for_test_with_failure_rx();
        Self {
            lc,
            reports,
            pm: NodePeerManager::new(PeerManagerConfig::default()),
        }
    }

    /// Dial a remote whose responders the test plays by hand.
    async fn dial(&mut self) -> (SocketAddr, PeerConnection) {
        self.dial_and(|_| {}).await
    }

    /// As [`Self::dial`], with something done to our end first.
    async fn dial_and(
        &mut self,
        prepare: impl FnOnce(&mut PeerConnection),
    ) -> (SocketAddr, PeerConnection) {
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
            let mut conn = PeerConnection::connect(addr, MAGIC, false, true, None, None)
                .await
                .unwrap();
            prepare(&mut conn);
            self.lc
                .register_warm_connection(addr, conn, 1.0, &mut self.pm)
                .await
                .unwrap();
        };
        let ((), remote) = tokio::join!(dial, accept);
        (addr, remote)
    }

    /// The connection to `addr` ends within `limit` with one failure recorded
    /// against the peer, and the remote sees it close. The peer connects again
    /// before the reports of the clients are read, which come later than the
    /// connection's end: they do not close the new connection.
    async fn assert_torn_down(
        &mut self,
        addr: SocketAddr,
        remote: &PeerConnection,
        limit: Duration,
    ) {
        let died = self.lc.death_notice();
        // A notice can be about another connection that ended before. Nothing but a
        // notice has us look again.
        tokio::time::timeout(limit, async {
            while self.lc.has_connection(&addr) {
                died.notified().await;
                self.lc.cleanup_dead_connections(&mut self.pm).await;
            }
        })
        .await
        .expect("the connection's end is reported at once");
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

        let new = self.connect_again(addr).await;
        self.read_reports().await;
        assert!(self.lc.has_connection(&addr) && new.is_alive());
        assert_eq!(self.pm.inner.get_peer(&addr).unwrap().failure_count, 1);
    }

    /// The peer opens a new connection. Returns its end.
    async fn connect_again(&mut self, addr: SocketAddr) -> PeerConnection {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ours = listener.local_addr().unwrap();
        let accept = async {
            let (stream, peer) = listener.accept().await.unwrap();
            PeerConnection::accept(stream, peer, MAGIC, false, true).await
        };
        let (theirs, conn) = tokio::join!(
            PeerConnection::connect(ours, MAGIC, false, true, None, None),
            accept
        );
        self.lc
            .register_inbound_connection(addr, conn.unwrap(), 1.0, &mut self.pm)
            .await
            .unwrap();
        theirs.unwrap()
    }

    async fn read_reports(&mut self) {
        while let Ok((from, kind)) = self.reports.try_recv() {
            self.lc.peer_reported(from, kind, &mut self.pm).await;
        }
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

/// What this thread logs.
#[derive(Clone, Default)]
pub(super) struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn errors(&self) -> Vec<String> {
        self.lines_with("ERROR")
    }

    pub(super) fn lines_with(&self, part: &str) -> Vec<String> {
        let log = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        log.lines()
            .filter(|line| line.contains(part))
            .map(str::to_owned)
            .collect()
    }

    pub(super) fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let log = Self::default();
        let to = log.clone();
        crate::test_log::keep_callsites_live();
        let guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(move || to.clone())
                .with_ansi(false)
                .finish(),
        );
        tracing::callsite::rebuild_interest_cache();
        (log, guard)
    }
}

/// A panic in a client ends its connection, as any exception in a mini-protocol
/// does in cardano-node, and no other one. It counts as one failure, so that the
/// peer is dialled again only after the delay. The log names the protocol, the
/// panic, and whose error it is.
#[tokio::test]
async fn a_panic_in_a_client_ends_that_connection_only() {
    let (log, _guard) = Log::capture();
    let mut us = Us::new();
    let (other, other_remote) = us.dial().await;
    let panic_now = std::sync::Arc::new(tokio::sync::Notify::new());
    let when = std::sync::Arc::clone(&panic_now);
    let (addr, remote) = us
        .dial_and(|conn| {
            let channel = conn.txsubmission_client_channel.take().unwrap();
            conn.spawn_client(
                "txsubmission",
                Box::new(move |_channel, _cancel| {
                    Box::pin(async move {
                        when.notified().await;
                        let seven = 7;
                        assert_eq!(seven, 8, "a test");
                        ClientProtocolOutcome::Ended
                    })
                }),
                channel,
                Default::default(),
            );
        })
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(remote.is_alive(), "test setup");

    panic_now.notify_one();
    us.assert_torn_down(addr, &remote, AT_ONCE).await;
    let peer = us.pm.inner.get_peer(&addr).unwrap();
    assert!(peer
        .next_connect_after
        .is_some_and(|at| at > std::time::Instant::now() + Duration::from_secs(2)));
    assert!(us.lc.has_connection(&other) && other_remote.is_alive());

    let errors = log.errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    for part in ["txsubmission", "a test", "an error of this node"] {
        assert!(errors[0].contains(part), "{part}: {}", errors[0]);
    }
}

/// A panic in a responder ends the connection too, and the responder does not
/// count as running any more.
#[tokio::test]
async fn a_panic_in_a_responder_ends_the_connection() {
    let (log, _guard) = Log::capture();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept = async {
        let (stream, peer) = listener.accept().await.unwrap();
        PeerConnection::accept(stream, peer, MAGIC, false, true)
            .await
            .unwrap()
    };
    let (mut ours, theirs) = tokio::join!(
        accept,
        PeerConnection::connect(addr, MAGIC, false, true, None, None)
    );
    let mut theirs = theirs.unwrap();
    let panics = || -> ServerProtocolTaskFn {
        std::sync::Arc::new(|_channel, _cancel| Box::pin(async { panic!("a test") }))
    };
    ours.start_server_protocols(panics(), panics(), panics(), panics(), panics(), None)
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(ours.is_alive() && ours.responders() == (0, 0), "test setup");

    let blockfetch = theirs.blockfetch_client_channel.take().unwrap();
    blockfetch.send(vec![0x81, 0x01]).await.unwrap();
    tokio::time::timeout(AT_ONCE, async {
        while ours.is_alive() || theirs.is_alive() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both ends see the connection close");
    assert_eq!(ours.responders(), (0, 1), "running, started");
    let errors = log.errors();
    assert!(
        errors
            .iter()
            .any(|e| e.contains("blockfetch") && e.contains("a test")),
        "{errors:?}"
    );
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
            None,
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

/// A report that is read more than 2 s after the connection's end
/// (`PEER_FAILURE_COLLAPSE_WINDOW`) would count as a second failure and double the
/// backoff. A client that failed sends none, and one about a bad block names a
/// connection that is gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_report_read_late_counts_no_second_failure() {
    let mut us = Us::new();
    let (addr, mut remote) = us.dial().await;
    let number = us.lc.connection_numbers(addr)[0];
    let mut cs = remote.chainsync_server_channel.take().unwrap();
    us.lc.promote_to_hot(addr, &mut us.pm).await.unwrap();
    recv(&mut cs).await;
    cs.send(vec![0x81, 0x18, 0x63]).await.unwrap();
    us.assert_torn_down(addr, &remote, AT_ONCE).await;

    let new = us.lc.connection_numbers(addr);
    assert!(new.len() == 1 && new[0] != number, "{new:?}");
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    us.read_reports().await;
    us.lc
        .peer_reported(addr, PeerFailureKind::ProtocolFault(number), &mut us.pm)
        .await;
    assert_eq!(us.lc.connection_numbers(addr), new);
    assert_eq!(us.pm.inner.get_peer(&addr).unwrap().failure_count, 1);

    // The remote end of that connection is gone. One about a live connection counts, and
    // closes it, once our governor has taken it: it fetches over no other.
    us.lc.cleanup_dead_connections(&mut us.pm).await;
    let _remote = us.connect_again(addr).await;
    let number = us.lc.connection_numbers(addr)[0];
    us.lc.promote_to_warm(addr, &mut us.pm).await.unwrap();
    us.lc
        .peer_reported(addr, PeerFailureKind::ProtocolFault(number), &mut us.pm)
        .await;
    assert!(!us.lc.has_connection(&addr));
    assert_eq!(us.pm.inner.get_peer(&addr).unwrap().failure_count, 2);
}

// ── Which end of a local connection is this node's ──────────────────────────────

/// A query the node refuses (a by-address result above its entry limit reaches the
/// LocalStateQuery server as this error) is the node's own end of the connection;
/// a client that closed its socket is not.
#[test]
fn a_refused_query_is_our_end_and_a_closed_socket_is_not() {
    use dugite_network::error::{BearerError, MuxError, ProtocolError};
    let refused = ProtocolError::QueryRefused {
        reason: "GetUTxOByAddress: result too large".to_string(),
    };
    assert!(super::ended_by_this_node(&refused));
    assert!(super::ended_by_this_node(&ProtocolError::StateViolation {
        protocol: "LocalStateQuery",
        expected: "StAcquired".to_string(),
        actual: "StIdle (not acquired)".to_string(),
    }));
    // Our own limits and checks in the mux.
    for ours in [
        MuxError::IngressQueueOverrun {
            protocol_id: 7,
            bytes: 2,
            limit: 1,
        },
        MuxError::MalformedMessage {
            protocol_id: 7,
            reason: "a reserved head".to_string(),
        },
        MuxError::SduReadTimeout,
        MuxError::UnknownProtocol(99),
    ] {
        assert!(!super::transport_ended(&ours), "{ours}");
        assert!(super::ended_by_this_node(&ProtocolError::Mux(ours)));
    }
    // The transport went away.
    for gone in [
        MuxError::BearerClosed,
        MuxError::ChannelClosed,
        MuxError::Bearer(BearerError::EndOfStream),
        MuxError::Bearer(BearerError::ConnectionReset),
    ] {
        assert!(super::transport_ended(&gone), "{gone}");
        assert!(!super::ended_by_this_node(&ProtocolError::Mux(gone)));
    }
    // An I/O failure of our own bearer that is not a reset, and a timeout, are not the
    // client leaving.
    for ours in [
        MuxError::Bearer(BearerError::Timeout),
        MuxError::Bearer(BearerError::Io(std::io::Error::other("disk"))),
    ] {
        assert!(!super::transport_ended(&ours), "{ours}");
        assert!(super::ended_by_this_node(&ProtocolError::Mux(ours)));
    }
}

/// One warning a minute, and the next one says how many were not logged.
#[test]
fn the_local_close_warning_is_given_once_a_minute_with_a_count() {
    use std::time::{Duration, Instant};
    let mut gate = super::WarnGate::new();
    let start = Instant::now();
    assert_eq!(gate.admit(start), Some(0));
    assert_eq!(gate.admit(start + Duration::from_secs(1)), None);
    assert_eq!(gate.admit(start + Duration::from_secs(59)), None);
    assert_eq!(gate.admit(start + Duration::from_secs(60)), Some(2));
    assert_eq!(gate.admit(start + Duration::from_secs(61)), None);
    assert_eq!(gate.admit(start + Duration::from_secs(120)), Some(1));
    assert_eq!(gate.admit(start + Duration::from_secs(500)), Some(0));

    // Each reason has its own minute: a flood of one does not hide another.
    let mut gates = super::WarnGates::default();
    assert_eq!(
        gates.admit("LocalStateQuery", "state violation", start),
        Some(0)
    );
    assert_eq!(
        gates.admit("LocalStateQuery", "state violation", start),
        None
    );
    assert_eq!(
        gates.admit("LocalStateQuery", "invalid message", start),
        Some(0)
    );
    assert_eq!(
        gates.admit("LocalTxMonitor", "state violation", start),
        Some(0)
    );
    assert_eq!(
        gates.admit(
            "LocalStateQuery",
            "state violation",
            start + Duration::from_secs(60)
        ),
        Some(1)
    );
}

/// The kind of an error is its variant, whatever it carries: two refused queries with
/// different texts share one gate, and a refusal does not share one with a state
/// violation.
#[test]
fn the_kind_of_a_local_close_is_the_errors_variant() {
    use dugite_network::error::{MuxError, ProtocolError};
    let refused = |reason: &str| ProtocolError::QueryRefused {
        reason: reason.to_string(),
    };
    assert_eq!(
        super::protocol_error_kind(&refused("one")),
        super::protocol_error_kind(&refused("another"))
    );
    // A query that did not decode is another kind than one that was refused.
    assert_ne!(
        super::protocol_error_kind(&refused("one")),
        super::protocol_error_kind(&ProtocolError::CborDecode {
            protocol: "LocalStateQuery",
            reason: "one".to_string(),
        })
    );
    let violation = ProtocolError::StateViolation {
        protocol: "LocalStateQuery",
        expected: "StAcquired".to_string(),
        actual: "StIdle (not acquired)".to_string(),
    };
    assert_ne!(
        super::protocol_error_kind(&refused("one")),
        super::protocol_error_kind(&violation)
    );
    let overrun = |bytes| MuxError::IngressQueueOverrun {
        protocol_id: 7,
        bytes,
        limit: 1,
    };
    assert_eq!(
        super::mux_error_kind(&overrun(2)),
        super::mux_error_kind(&overrun(3))
    );
    assert_ne!(
        super::mux_error_kind(&overrun(2)),
        super::mux_error_kind(&MuxError::SduReadTimeout)
    );
    assert_eq!(
        super::protocol_error_kind(&ProtocolError::Mux(overrun(2))),
        super::mux_error_kind(&overrun(2))
    );
}

// ── A local query does not hold the shared handler's lock ───────────────────────

/// While a query of a local client runs (here: stuck in the UTxO provider), the shared
/// query handler can be locked for writing, which is what a new state for another client
/// (`LocalStates`) needs. Held under the read guard, the query made that wait until it was
/// done.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_local_query_does_not_hold_the_query_handlers_lock() {
    use crate::node::n2c_query::types::{NodeStateSnapshot, UtxoQueryProvider, UtxoSnapshot};
    use crate::node::n2c_query::QueryHandler;
    use dugite_network::UtxoViewPoint;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// Says that the whole-set walk has begun, then waits to be let go.
    struct Stuck {
        begun: Mutex<mpsc::Sender<()>>,
        release: Mutex<mpsc::Receiver<()>>,
    }
    impl UtxoQueryProvider for Stuck {
        fn utxos_at_address_bytes(
            &self,
            _addr_bytes: &[u8],
            _at: &UtxoViewPoint,
        ) -> Option<Vec<UtxoSnapshot>> {
            Some(vec![])
        }
        fn utxos_all(&self, _at: &UtxoViewPoint) -> Option<Vec<UtxoSnapshot>> {
            self.begun.lock().unwrap().send(()).unwrap();
            let _ = self
                .release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30));
            Some(vec![])
        }
    }

    let (begun_tx, begun_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let mut handler = QueryHandler::new(11);
    handler.set_utxo_provider(Arc::new(Stuck {
        begun: Mutex::new(begun_tx),
        release: Mutex::new(release_rx),
    }));
    let shared = Arc::new(tokio::sync::RwLock::new(handler));

    let per_query = super::PerQueryHandler::fixed(shared.clone());
    let query = tokio::task::spawn_blocking(move || {
        let acquired = Arc::new(NodeStateSnapshot::default()).into();
        // GetUTxOWhole is block query 7 and has no argument.
        dugite_network::QueryHandler::handle_block_query(&per_query, &acquired, 7, &[])
    });
    tokio::task::spawn_blocking(move || begun_rx.recv_timeout(Duration::from_secs(30)))
        .await
        .unwrap()
        .expect("the query reached the provider");

    // The query is in flight. The writer must not wait for it.
    let locked = tokio::time::timeout(Duration::from_secs(5), shared.write()).await;
    let in_time = locked.is_ok();
    drop(locked);
    release_tx.send(()).unwrap();
    let answered = query.await.unwrap();
    assert!(
        in_time,
        "the handler's write lock waited for a running query"
    );
    assert!(answered.is_ok(), "{answered:?}");
}
