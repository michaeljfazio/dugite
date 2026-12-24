//! Two PeerSharing requests may be in progress in the whole node
//! (`policyMaxInProgressPeerShareReqs`, ouroboros-network 2.1.1.0
//! `Diffusion/Policies.hs` L164), and a request is in progress until it is
//! answered, fails, or has taken 10 s (`policyPeerShareOverallTimeout`, L168):
//! `jobPeerShare` in `Governor/KnownPeers.hs` lowers the count in every
//! completion and in its exception handler. These tests run the node's own
//! client against remotes over real TCP connections.
//!
//! The same peer is not asked again at once either: 300 s after it became warm
//! (`policyPeerShareActivationDelay`), 900 s after a request
//! (`policyPeerShareRetryTime`) and 3600 s after one that failed
//! (`policyPeerShareFailureRetryTime`), L165-169. The governor is asked for its
//! decision at a time of the test's choice.
//!
//! Who is asked, and who is answered, is decided by the value both sides agreed
//! on in the handshake (`acceptableVersion`, cardano-diffusion 1.4.1.0
//! `NodeToNode/Version.hs`: enabled only if it is on both sides). No test sets
//! it by hand.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use dugite_network::peer::governor::{Governor, GovernorAction, GovernorConfig, PeerTargets};
use dugite_network::peer::manager::PeerSource;
use dugite_network::protocol::peersharing::{encode_message, PeerSharingMessage};
use dugite_network::MuxChannel;

use super::connection_lifecycle::ConnectionLifecycleManager;
use super::idle_inbound_tests::{connection, pass, recv};
use super::networking::ConnectionDirection;
use super::peer_connection::PeerConnection;

/// `MsgShareRequest` for the 8 peers we always ask for.
const SHARE_REQUEST: [u8; 3] = [0x82, 0x00, 0x08];

/// `count` public addresses.
fn answer(count: u8) -> Vec<u8> {
    let peers = (1..=count).map(shared).collect();
    encode_message(&PeerSharingMessage::MsgSharePeers(peers))
}

fn shared(n: u8) -> SocketAddr {
    SocketAddr::from(([1, 2, 3, n], 3001))
}

struct Remote {
    addr: SocketAddr,
    conn: PeerConnection,
    /// Where our requests arrive.
    requests: MuxChannel,
}

struct Net {
    lc: ConnectionLifecycleManager,
    remotes: Vec<Remote>,
}

/// A node with `count` warm peers.
async fn net(count: usize) -> Net {
    let mut lc = ConnectionLifecycleManager::new_for_test();
    let shared = lc.peer_manager_for_servers();
    let mut pm = shared.write().await;
    let mut remotes = Vec::new();
    for _ in 0..count {
        let (mut conn, addr, ours) = connection(false).await;
        lc.register_inbound_connection(addr, ours, 1.0, &mut pm)
            .await
            .unwrap();
        lc.promote_to_warm(addr, &mut pm).await.unwrap();
        let requests = conn.peersharing_server_channel.take().unwrap();
        remotes.push(Remote {
            addr,
            conn,
            requests,
        });
    }
    drop(pm);
    Net { lc, remotes }
}

impl Net {
    /// The governor picks this peer.
    async fn ask(&mut self, peer: usize) {
        self.ask_at(self.remotes[peer].addr).await;
    }

    async fn ask_at(&mut self, addr: SocketAddr) {
        let shared = self.lc.peer_manager_for_servers();
        let mut pm = shared.write().await;
        let action = GovernorAction::PeerShareRequest(addr);
        self.lc.handle_governor_action(action, &mut pm).await;
    }

    /// Would the governor pick this peer at `now`?
    async fn is_due(&self, peer: usize, now: Instant) -> bool {
        let shared = self.lc.peer_manager_for_servers();
        let pm = shared.read().await;
        let mut governor = Governor::new(GovernorConfig {
            targets: PeerTargets {
                target_warm: self.remotes.len(),
                target_hot: 0,
                max_cold: 100,
                ..Default::default()
            },
            ..Default::default()
        });
        // It picks one of those that are due at random.
        let none = Default::default();
        (0..50).any(|_| {
            governor
                .compute_actions_with_blp_at(now, &pm.inner, &[], &none, &none, None, &none)
                .contains(&GovernorAction::PeerShareRequest(self.remotes[peer].addr))
        })
    }

    /// The peer is not due `secs` seconds after `before`, and it is due as long
    /// after `after`: what starts the wait came between the two.
    #[track_caller]
    fn waits(
        &self,
        peer: usize,
        secs: u64,
        before: Instant,
        after: Instant,
    ) -> impl std::future::Future<Output = ()> + '_ {
        let at = std::panic::Location::caller();
        let wait = Duration::from_secs(secs);
        async move {
            let early = before + wait - Duration::from_millis(1);
            assert!(!self.is_due(peer, early).await, "{at}: before {secs} s");
            assert!(self.is_due(peer, after + wait).await, "{at}: at {secs} s");
        }
    }

    /// Wait until both slots are free: every request is over.
    async fn requests_are_over(&self) {
        let start = Instant::now();
        while self.lc.peersharing_slots_free() != 2 {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "a request goes on"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    async fn request_arrives(&mut self, peer: usize) {
        assert_eq!(recv(&mut self.remotes[peer].requests).await, SHARE_REQUEST);
    }

    async fn answers(&mut self, peer: usize, bytes: Vec<u8>) {
        self.remotes[peer].requests.send(bytes).await.unwrap();
    }

    /// Nothing more reaches this peer.
    async fn not_asked(&mut self, peer: usize) -> bool {
        let next = self.remotes[peer].requests.recv();
        tokio::time::timeout(Duration::from_millis(300), next)
            .await
            .is_err()
    }

    /// The governor picks this peer on every tick. Does a request reach it?
    async fn is_asked_in_time(&mut self, peer: usize) -> bool {
        for _ in 0..50 {
            self.ask(peer).await;
            let next = self.remotes[peer].requests.recv();
            if let Ok(request) = tokio::time::timeout(Duration::from_millis(100), next).await {
                assert_eq!(request.unwrap().to_vec(), SHARE_REQUEST);
                return true;
            }
        }
        false
    }

    async fn knows(&self, addr: SocketAddr) -> bool {
        let known = self.lc.peer_manager_for_servers();
        let known = known.read().await;
        known.inner.get_peer(&addr).is_some()
    }
}

/// Two requests fail, in each way in which one can. The third is sent.
#[tokio::test]
async fn a_failed_request_gives_its_slot_back() {
    for failure in [
        "undecodable answer",
        "more peers than asked for",
        "the peer closes the connection",
        "we close the connection",
    ] {
        let mut net = net(3).await;
        for peer in [0, 1] {
            net.ask(peer).await;
            net.request_arrives(peer).await;
        }
        for peer in [0, 1] {
            match failure {
                "undecodable answer" => net.answers(peer, vec![0x81, 0x18, 0x63]).await,
                "more peers than asked for" => net.answers(peer, answer(9)).await,
                "the peer closes the connection" => net.remotes[peer].conn.shutdown().await,
                _ => {
                    let addr = net.remotes[peer].addr;
                    let shared = net.lc.peer_manager_for_servers();
                    let mut pm = shared.write().await;
                    net.lc.demote_to_cold(addr, &mut pm).await.unwrap();
                }
            }
        }
        assert!(net.is_asked_in_time(2).await, "{failure}");
        assert!(!net.knows(shared(1)).await, "{failure}");
    }
}

/// A request that waits behind another one to the same peer is lost with it.
#[tokio::test]
async fn a_request_that_was_never_sent_gives_its_slot_back() {
    let mut net = net(2).await;
    net.ask(0).await;
    net.request_arrives(0).await;
    net.ask(0).await;
    net.remotes[0].conn.shutdown().await;
    assert!(net.is_asked_in_time(1).await);
}

/// No third request while two are in progress; an answer makes room.
#[tokio::test]
async fn two_requests_at_a_time() {
    let mut net = net(3).await;
    for peer in [0, 1] {
        net.ask(peer).await;
        net.request_arrives(peer).await;
    }
    net.ask(2).await;
    assert!(net.not_asked(2).await);

    net.answers(0, answer(8)).await;
    assert!(net.is_asked_in_time(2).await);
    assert!(net.knows(shared(1)).await);
    assert!(net.knows(shared(8)).await);

    // Peer 1 still holds the other slot, and peer 2 has the first one now.
    net.ask(0).await;
    assert!(net.not_asked(0).await);
}

/// A peer that does not answer holds its slot for 10 s. What it sends after
/// that is not used, a request that waited behind it is not sent any more, and
/// the peer may be asked again.
#[tokio::test]
async fn a_peer_that_does_not_answer_holds_its_slot_for_10_seconds() {
    let mut net = net(2).await;
    net.ask(0).await;
    net.request_arrives(0).await;
    net.ask(0).await;
    // Its time starts now too, not after the clock has moved.
    pass(Duration::ZERO).await;
    pass(Duration::from_secs(8)).await;
    net.ask(1).await;
    assert!(net.not_asked(1).await);
    pass(Duration::from_secs(2)).await;
    assert!(net.is_asked_in_time(1).await);

    net.answers(0, answer(8)).await;
    assert!(net.not_asked(0).await);
    assert!(!net.knows(shared(1)).await);
    assert!(net.is_asked_in_time(0).await);
}

/// A peer without a client is not asked, and takes no slot.
#[tokio::test]
async fn a_peer_without_a_client_takes_no_slot() {
    let mut net = net(1).await;
    for n in 1..=2 {
        net.ask_at(shared(n)).await;
    }
    assert!(net.is_asked_in_time(0).await);
}

#[tokio::test]
async fn a_new_peer_is_asked_after_300_seconds() {
    let before = Instant::now();
    let net = net(1).await;
    net.waits(0, 300, before, Instant::now()).await;
}

/// The wait counts from the request, not from the answer.
#[tokio::test]
async fn a_peer_is_asked_again_after_900_seconds() {
    let mut net = net(1).await;
    let before = Instant::now();
    net.ask(0).await;
    let after = Instant::now();
    net.request_arrives(0).await;
    net.waits(0, 900, before, after).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    net.answers(0, answer(8)).await;
    net.requests_are_over().await;
    net.waits(0, 900, before, after).await;
}

/// A peer that was not asked, because two requests were in progress, does not
/// wait for longer.
#[tokio::test]
async fn a_request_that_is_not_made_starts_no_wait() {
    let before = Instant::now();
    let mut net = net(3).await;
    let after = Instant::now();
    for peer in [0, 1, 2] {
        net.ask(peer).await;
    }
    net.waits(2, 300, before, after).await;
}

/// The wait counts from the failure, and lasts while the peer is connected. A
/// peer that comes back, forgotten in between or not, waits as a new one does.
#[tokio::test]
async fn a_peer_that_failed_is_asked_again_after_3600_seconds() {
    for silent in [false, true] {
        let mut net = net(1).await;
        net.ask(0).await;
        net.request_arrives(0).await;
        let before = Instant::now();
        if silent {
            pass(Duration::from_secs(10)).await;
        } else {
            net.answers(0, vec![0x81, 0x18, 0x63]).await;
        }
        net.requests_are_over().await;
        net.waits(0, 3600, before, Instant::now()).await;

        let addr = net.remotes[0].addr;
        for forgotten in [false, true] {
            let before = Instant::now();
            let known = net.lc.peer_manager_for_servers();
            let mut known = known.write().await;
            known.inner.demote_to_cold(&addr);
            if forgotten {
                known.inner.remove_peer(&addr);
                known.inner.add_peer(addr, PeerSource::PeerSharing);
            }
            assert!(known.inner.promote_to_warm(&addr));
            // Agreed on again, for the new connection.
            known.inner.get_peer_mut(&addr).unwrap().peer_sharing = true;
            drop(known);
            net.waits(0, 300, before, Instant::now()).await;
        }
    }
}

/// We dial a peer (`outbound`) or are dialled by it, and each side has peer
/// sharing on or not.
async fn net_with(outbound: bool, ours: bool, theirs: bool, initiator_only: bool) -> Net {
    let magic = 42;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (dials, accepts) = if outbound {
        (ours, theirs)
    } else {
        (theirs, ours)
    };
    let (dialled, (peer, accepted)) = tokio::join!(
        PeerConnection::connect(addr, magic, initiator_only, dials, None, None),
        async {
            let (stream, peer) = listener.accept().await.unwrap();
            let conn = PeerConnection::accept(stream, peer, magic, false, accepts).await;
            (peer, conn.unwrap())
        }
    );
    let dialled = dialled.unwrap();
    let mut lc = ConnectionLifecycleManager::new_for_test();
    let shared = lc.peer_manager_for_servers();
    let mut pm = shared.write().await;
    let (addr, mut conn) = if outbound {
        pm.inner.add_peer(addr, PeerSource::Dns);
        lc.register_warm_connection(addr, dialled, 1.0, &mut pm)
            .await
            .unwrap();
        (addr, accepted)
    } else {
        lc.register_inbound_connection(peer, accepted, 1.0, &mut pm)
            .await
            .unwrap();
        let warm = lc.promote_to_warm(peer, &mut pm).await;
        assert_eq!(warm.is_err(), initiator_only, "{warm:?}");
        (peer, dialled)
    };
    drop(pm);
    let requests = conn.peersharing_server_channel.take().unwrap();
    let remotes = vec![Remote {
        addr,
        conn,
        requests,
    }];
    Net { lc, remotes }
}

/// A peer is asked if peer sharing is on at both ends, whichever of them opened
/// the connection. If not, the governor does not pick it, and a request for it
/// would not be sent.
#[tokio::test]
async fn a_peer_is_asked_if_both_sides_share() {
    for outbound in [true, false] {
        for (ours, theirs) in [(true, true), (true, false), (false, true), (false, false)] {
            let case = format!("outbound {outbound}, ours {ours}, theirs {theirs}");
            let mut net = net_with(outbound, ours, theirs, false).await;
            let agreed = ours && theirs;
            let later = Instant::now() + Duration::from_secs(300);
            assert_eq!(net.is_due(0, later).await, agreed, "{case}");
            net.ask(0).await;
            if agreed {
                net.request_arrives(0).await;
            } else {
                assert!(net.not_asked(0).await, "{case}");
            }
        }
    }
}

/// A peer that only dials out runs no responders: it is not asked, although
/// both sides share.
#[tokio::test]
async fn a_peer_that_runs_no_responders_is_not_asked() {
    let mut net = net_with(false, true, true, true).await;
    let later = Instant::now() + Duration::from_secs(300);
    assert!(!net.is_due(0, later).await);
    net.ask(0).await;
    assert!(net.not_asked(0).await);
}

/// Only our governor's established peers are asked (`Governor/KnownPeers.hs` L161, L225):
/// not one that has only dialled us, however long ago, and not when we know it either.
#[tokio::test]
async fn a_peer_that_dialled_us_is_not_asked_until_our_governor_has_it() {
    let mut net = net(0).await;
    let (mut conn, addr, ours) = connection(false).await;
    let requests = conn.peersharing_server_channel.take().unwrap();
    net.remotes.push(Remote {
        addr,
        conn,
        requests,
    });
    let shared = net.lc.peer_manager_for_servers();
    let mut pm = shared.write().await;
    net.lc
        .register_inbound_connection(addr, ours, 1.0, &mut pm)
        .await
        .unwrap();
    drop(pm);
    let later = Instant::now() + Duration::from_secs(1000);
    assert!(!net.is_due(0, later).await, "not known");

    shared
        .write()
        .await
        .inner
        .add_peer(addr, PeerSource::Ledger);
    assert!(!net.is_due(0, later).await, "cold");

    let mut pm = shared.write().await;
    net.lc.promote_to_warm(addr, &mut pm).await.unwrap();
    drop(pm);
    assert!(net.is_due(0, later).await, "warm");
}

/// The agreement is one connection's. A peer that comes back with peer sharing
/// off is not asked any more.
#[tokio::test]
async fn a_peer_that_stopped_sharing_is_not_asked() {
    let mut net = net_with(false, true, true, false).await;
    let later = Instant::now() + Duration::from_secs(300);
    assert!(net.is_due(0, later).await);
    let addr = net.remotes[0].addr;
    let shared = net.lc.peer_manager_for_servers();
    let mut pm = shared.write().await;
    net.lc.demote_to_cold(addr, &mut pm).await.unwrap();
    pm.peer_disconnected(&addr);
    pm.peer_connected(&addr, ConnectionDirection::Outbound);
    drop(pm);
    let later = Instant::now() + Duration::from_secs(300);
    assert!(!net.is_due(0, later).await);
}

/// What a peer may make us dial: public addresses that we do not know, and not
/// more than we asked for. cardano-node drops the ones it knows
/// (`jobPeerShare`); it dials private addresses, which we do not.
#[tokio::test]
async fn an_answer_adds_only_public_addresses_that_are_new() {
    let mut net = net(1).await;
    let known: SocketAddr = "1.2.3.200:3001".parse().unwrap();
    let own: SocketAddr = "1.2.3.201:3001".parse().unwrap();
    let shared_pm = net.lc.peer_manager_for_servers();
    {
        let mut pm = shared_pm.write().await;
        pm.set_local_addr(own);
        pm.add_ledger_peer(known);
    }
    let refused: Vec<SocketAddr> = [
        "127.0.0.1:3001",
        "10.0.0.1:3001",
        "169.254.169.254:80",
        "[::1]:3001",
        "[::ffff:192.168.0.1]:3001",
        "1.2.3.4:0",
    ]
    .iter()
    .map(|a| a.parse().unwrap())
    .chain([own])
    .collect();

    net.ask(0).await;
    net.request_arrives(0).await;
    let mut peers = refused.clone();
    peers.push(known);
    net.answers(0, encode_message(&PeerSharingMessage::MsgSharePeers(peers)))
        .await;
    net.requests_are_over().await;
    for addr in refused {
        assert!(!net.knows(addr).await, "{addr}");
    }
    let source = |addr| {
        let pm = net.lc.peer_manager_for_servers();
        async move { pm.read().await.inner.get_peer(&addr).map(|p| p.source) }
    };
    assert_eq!(source(known).await, Some(PeerSource::Ledger));

    net.ask(0).await;
    net.request_arrives(0).await;
    net.answers(0, answer(8)).await;
    net.requests_are_over().await;
    for n in 1..=8 {
        assert!(net.knows(shared(n)).await, "{n}");
    }
}
