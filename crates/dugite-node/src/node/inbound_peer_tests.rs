//! What our governor makes of the peers that dial us.
//!
//! cardano-node's governor counts and chooses among the peers it knows. A connection that a
//! peer opened adds nothing to them, and is used only when the governor promotes a peer it
//! knows (ouroboros-network 2.1.1.0 `Governor/EstablishedPeers.hs` L241-333,
//! `ConnectionManager/Core.hs` L1267-1372).

use super::connection_lifecycle::{ConnectionLifecycleManager, PeerFailureKind};
use super::idle_inbound_tests::{answer_pings, connection, given_up};
use super::networking::{ConnectionDirection, NodePeerManager, PeerManagerConfig};
use dugite_network::peer::governor::{Governor, GovernorAction, GovernorConfig};
use dugite_network::peer::manager::{PeerSource, PeerState};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

const STRANGERS: usize = 40;

fn stranger(i: usize) -> SocketAddr {
    format!("203.0.113.{i}:3001").parse().unwrap()
}

/// 150 ledger peers, and `strangers` duplex peers that have dialled us.
fn peers(strangers: usize) -> NodePeerManager {
    let mut pm = NodePeerManager::new(PeerManagerConfig::default());
    for i in 0..150 {
        assert!(pm.add_ledger_peer(format!("8.8.4.{i}:3001").parse().unwrap()));
    }
    for i in 0..strangers {
        pm.peer_connected(&stranger(i), ConnectionDirection::Inbound);
    }
    pm
}

fn decide(governor: &mut Governor, pm: &NodePeerManager, now: Instant) -> Vec<GovernorAction> {
    let none = Default::default();
    let fresh = pm.fresh_inbound_set(now);
    governor.compute_actions_with_blp_at(now, &pm.inner, &[], &none, &fresh, None, &none)
}

/// More strangers than the target for established peers: as many are dialled as without
/// them, and none of them is in the counts of the governor.
#[test]
fn strangers_that_dial_us_do_not_keep_us_from_dialling() {
    let targets = GovernorConfig::default().targets;
    assert!(STRANGERS > targets.target_warm);
    for strangers in [0, STRANGERS] {
        let pm = peers(strangers);
        assert_eq!(pm.connected_peer_count(), strangers);
        assert_eq!((pm.warm_peer_count(), pm.hot_peer_count()), (0, 0));
        assert_eq!(pm.cold_peer_count(), 150);
        let mut governor = Governor::new(GovernorConfig::default());
        let dialled = decide(&mut governor, &pm, Instant::now())
            .iter()
            .filter(|a| matches!(a, GovernorAction::PromoteToWarm(_)))
            .count();
        assert_eq!(dialled, targets.target_warm, "{strangers} strangers");
    }
}

/// Over hours of churn the governor changes only peers that it knows: it neither gives a
/// stranger a hot place nor closes its connection.
#[test]
fn churn_does_not_touch_strangers() {
    let start = Instant::now();
    let mut pm = peers(STRANGERS);
    let mut governor = Governor::new(GovernorConfig::default());
    let strangers: Vec<_> = (0..STRANGERS).map(stranger).collect();
    let (mut hot, mut demoted) = (0, 0);
    for minute in 0..6 * 60 {
        let now = start + Duration::from_secs(60 * minute);
        for action in decide(&mut governor, &pm, now) {
            let addr = match action {
                GovernorAction::PromoteToWarm(a) => {
                    pm.peer_connected(&a, ConnectionDirection::Outbound);
                    governor.promotion_cold_completed(&a);
                    a
                }
                GovernorAction::PromoteToHot(a) => {
                    pm.inner.promote_to_hot(&a);
                    governor.promotion_warm_completed(&a);
                    hot += 1;
                    a
                }
                GovernorAction::DemoteToWarm(a) => {
                    pm.inner.demote_to_warm(&a);
                    demoted += 1;
                    a
                }
                GovernorAction::DemoteToCold(a) => {
                    pm.peer_disconnected(&a);
                    demoted += 1;
                    a
                }
                GovernorAction::ForgetPeer(a) => {
                    pm.inner.remove_peer(&a);
                    a
                }
                GovernorAction::PeerShareRequest(a) => a,
                GovernorAction::DiscoverMore => continue,
            };
            assert!(!strangers.contains(&addr), "minute {minute}: {addr}");
        }
    }
    assert!(hot > 0 && demoted > 0, "{hot} promoted, {demoted} demoted");
    let established = pm.warm_peer_count() + pm.hot_peer_count();
    assert_eq!(pm.connected_peer_count(), established + STRANGERS);
}

struct Dialled {
    lc: ConnectionLifecycleManager,
    pm: NodePeerManager,
    peer: SocketAddr,
    remote: super::peer_connection::PeerConnection,
}

impl Dialled {
    /// A ledger peer has dialled us.
    async fn by_known_peer(initiator_only: bool) -> Self {
        let (remote, peer, conn) = connection(initiator_only).await;
        let mut lc = ConnectionLifecycleManager::new_for_test();
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        pm.inner.add_peer(peer, PeerSource::Ledger);
        lc.register_inbound_connection(peer, conn, 1.0, &mut pm)
            .await
            .unwrap();
        Self {
            lc,
            pm,
            peer,
            remote,
        }
    }

    async fn act(&mut self, action: fn(SocketAddr) -> GovernorAction) {
        let action = action(self.peer);
        self.lc.handle_governor_action(action, &mut self.pm).await;
    }

    /// The peer closes its connection, and we notice.
    async fn hang_up(&mut self) {
        self.remote.shutdown().await;
        self.wait_for_connections(0).await;
    }

    async fn wait_for_connections(&mut self, left: usize) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.lc.connection_count() != left {
                tokio::time::sleep(Duration::from_millis(5)).await;
                self.lc.cleanup_dead_connections(&mut self.pm).await;
            }
        })
        .await
        .unwrap();
    }

    /// The peer's state and failures.
    fn known_as(&self) -> Option<(PeerState, u32)> {
        let peer = self.pm.inner.get_peer(&self.peer)?;
        Some((peer.state, peer.failure_count))
    }

    /// Our connections with it, and the peers connected.
    fn connections(&self) -> (usize, usize) {
        (self.lc.connection_count(), self.pm.connected_peer_count())
    }
}

/// A peer that we know and that has dialled us is promoted over its own connection, not
/// dialled, and keeps that connection when we give it up or forget it.
#[tokio::test(flavor = "multi_thread")]
async fn a_known_peer_that_dialled_us_is_promoted_over_its_connection() {
    let mut net = Dialled::by_known_peer(false).await;
    answer_pings(&mut net.remote);
    assert_eq!(net.known_as(), Some((PeerState::Cold, 0)));
    for _ in 0..2 {
        net.act(GovernorAction::PromoteToWarm).await;
        assert_eq!(net.known_as(), Some((PeerState::Warm, 0)));
        assert_eq!(net.connections(), (1, 1), "not dialled");
        assert_eq!(net.pm.outbound_peer_count(), 1);

        net.act(GovernorAction::DemoteToCold).await;
        given_up(&mut net.lc, &mut net.pm, net.peer).await;
        assert_eq!(net.known_as(), Some((PeerState::Cold, 0)));
        assert_eq!(net.connections(), (1, 1), "it is the peer's");
        assert_eq!(net.pm.outbound_peer_count(), 0);
    }
    net.act(GovernorAction::ForgetPeer).await;
    assert_eq!(net.known_as(), None);
    assert_eq!(net.connections(), (1, 1));
    assert!(net.remote.is_alive());
}

/// Once promoted, it can be made hot like a peer that we dialled.
#[tokio::test(flavor = "multi_thread")]
async fn a_known_peer_that_dialled_us_becomes_hot_only_after_its_promotion_to_warm() {
    let mut net = Dialled::by_known_peer(false).await;
    let hot = net.lc.promote_to_hot(net.peer, &mut net.pm).await;
    assert!(hot.is_err(), "our governor does not have it");
    net.act(GovernorAction::PromoteToWarm).await;
    net.act(GovernorAction::PromoteToHot).await;
    assert_eq!(net.known_as(), Some((PeerState::Hot, 0)));
    assert_eq!(net.connections(), (1, 1));
}

/// A peer that dialled us as initiator only cannot serve us over that connection. The
/// promotion fails (`ForbiddenConnection`), and the connection stays.
#[tokio::test(flavor = "multi_thread")]
async fn the_promotion_of_an_initiator_only_peer_fails() {
    let mut net = Dialled::by_known_peer(true).await;
    net.act(GovernorAction::PromoteToWarm).await;
    assert_eq!(net.known_as(), Some((PeerState::Cold, 1)));
    assert_eq!(net.connections(), (1, 1));
    assert_eq!(net.pm.inbound_peer_count(), 1);
    assert!(net.remote.is_alive());
}

/// A connection that has died and is still in the table is not taken: its end would then be
/// charged to a peer that our governor never had.
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_connection_is_not_taken() {
    let mut net = Dialled::by_known_peer(false).await;
    net.remote.shutdown().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(net.lc.connection_count(), 1, "not swept yet");
    net.act(GovernorAction::PromoteToWarm).await;
    assert_eq!(net.known_as(), Some((PeerState::Cold, 0)));
}

/// The end of a connection that our governor had not taken is no failure of the peer; the
/// end of one that it had taken is.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_inbound_connection_is_a_failure_only_if_we_had_taken_it() {
    for taken in [false, true] {
        let mut net = Dialled::by_known_peer(false).await;
        if taken {
            net.act(GovernorAction::PromoteToWarm).await;
        }
        net.hang_up().await;
        assert_eq!(net.known_as(), Some((PeerState::Cold, u32::from(taken))));
        assert_eq!(net.connections(), (0, 0));
    }
}

/// A protocol fault closes the connection whoever has it, and is a failure only of a peer
/// that our governor has: `Governor/Monitor.hs` L146-201 looks at the established peers.
/// The fault is a message that our responder cannot read, or one that the node reports
/// about the connection.
#[tokio::test(flavor = "multi_thread")]
async fn a_protocol_fault_is_a_failure_only_if_we_had_taken_the_connection() {
    for (taken, reported) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("taken: {taken}, reported: {reported}");
        let mut net = Dialled::by_known_peer(false).await;
        if taken {
            net.act(GovernorAction::PromoteToWarm).await;
        }
        assert_eq!(net.connections(), (1, 1), "{case}");
        if reported {
            let number = net.lc.connection_numbers(net.peer)[0];
            let fault = PeerFailureKind::ProtocolFault(number);
            net.lc.peer_reported(net.peer, fault, &mut net.pm).await;
        } else {
            // BlockFetch has no message 99. Nothing else ends the connection: idle ones are
            // closed by the loop of the node (`close_idle_connections`), which does not run here.
            let blockfetch = net.remote.blockfetch_client_channel.take().unwrap();
            blockfetch.send(vec![0x81, 0x18, 0x63]).await.unwrap();
            net.wait_for_connections(0).await;
        }
        assert_eq!(net.connections(), (0, 0), "{case}");
        let expected = Some((PeerState::Cold, u32::from(taken)));
        assert_eq!(net.known_as(), expected, "{case}");
        tokio::time::timeout(Duration::from_secs(10), async {
            while net.remote.is_alive() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the peer sees the connection close");
    }
}

/// So a relay that dials us from the port it listens on, and hangs up in its own churn,
/// stays a big ledger peer that we may dial at once and share. One more failure would have
/// it forgotten here.
#[tokio::test(flavor = "multi_thread")]
async fn a_big_ledger_peer_that_dials_us_and_hangs_up_is_not_charged() {
    let mut net = Dialled::by_known_peer(false).await;
    net.pm.add_big_ledger_peer(net.peer);
    let peer = net.pm.inner.get_peer_mut(&net.peer).unwrap();
    peer.failure_count = 5;
    net.hang_up().await;
    assert_eq!(net.known_as(), Some((PeerState::Cold, 5)));
    assert!(net.pm.big_ledger_peers().contains(&net.peer));
    let peer = net.pm.inner.get_peer(&net.peer).unwrap();
    assert!(peer.next_connect_after.is_none());
}

/// A peer cannot drop us without a failure by keeping a second connection open: the loss of
/// the one that our governor had is the failure, and the end of the other one is none. It
/// makes no difference whether the other one could serve us.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_connection_does_not_hide_the_loss_of_the_one_we_use() {
    for initiator_only in [true, false] {
        let mut net = Dialled::by_known_peer(false).await;
        net.act(GovernorAction::PromoteToWarm).await;
        let (mut second, _, conn) = connection(initiator_only).await;
        net.lc
            .register_inbound_connection(net.peer, conn, 1.0, &mut net.pm)
            .await
            .unwrap();
        assert_eq!(net.connections(), (2, 1));

        net.remote.shutdown().await;
        net.wait_for_connections(1).await;
        assert!(second.is_alive());
        assert_eq!(net.known_as(), Some((PeerState::Cold, 1)));
        assert_eq!(net.connections(), (1, 1), "the other one stays");
        assert_eq!(net.pm.outbound_peer_count(), 0);
        let delayed_until = |net: &Dialled| {
            let peer = net.pm.inner.get_peer(&net.peer).unwrap();
            peer.next_connect_after.expect("a delay")
        };
        let until = delayed_until(&net);
        assert!(until > Instant::now() + Duration::from_secs(5));

        // Past the time in which two reports count as one failure.
        tokio::time::sleep(super::networking::PEER_FAILURE_COLLAPSE_WINDOW).await;
        second.shutdown().await;
        net.wait_for_connections(0).await;
        assert_eq!(net.known_as(), Some((PeerState::Cold, 1)), "exactly one");
        assert_eq!(delayed_until(&net), until);
    }
}

/// A peer that has an initiator-only and a duplex connection with us, and that we promote
/// over the second, is ours like any other: the rules that count or give up our peers
/// see it.
#[tokio::test(flavor = "multi_thread")]
async fn a_duplex_connection_beside_an_initiator_only_one_makes_the_peer_ours() {
    let mut net = Dialled::by_known_peer(true).await;
    let (_second, _, conn) = connection(false).await;
    net.lc
        .register_inbound_connection(net.peer, conn, 1.0, &mut net.pm)
        .await
        .unwrap();
    net.act(GovernorAction::PromoteToWarm).await;
    assert_eq!(net.known_as(), Some((PeerState::Warm, 0)));
    assert_eq!(net.pm.untrusted_established_outbound(), [net.peer]);
}

/// A node whose chain has become too old gives up its peers before it goes on with its
/// bootstrap peers only. One that we promoted over its own connection, and that is no
/// local root, is among them, and the node waits for it. The connection stays the peer's.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_dialled_us_is_given_up_before_only_bootstrap_peers_are_used() {
    use super::bootstrap_peers::{BootstrapPeersOnly, Change};
    let mut net = Dialled::by_known_peer(false).await;
    answer_pings(&mut net.remote);
    let mut rule = BootstrapPeersOnly::default();
    let quiet = |net: &Dialled| net.pm.established_but_bootstrap_peers().is_empty();
    assert!(quiet(&net), "only connected");
    net.act(GovernorAction::PromoteToWarm).await;

    let now = Instant::now();
    let change = rule.step(true, quiet(&net), now);
    assert_eq!(change, Change::Required { clean: false });
    assert_eq!(rule.given_up(&net.pm), [net.peer].into_iter().collect());
    assert_eq!(rule.step(true, quiet(&net), now), Change::None, "it waits");

    net.act(GovernorAction::DemoteToCold).await;
    given_up(&mut net.lc, &mut net.pm, net.peer).await;
    assert_eq!(net.known_as(), Some((PeerState::Cold, 0)));
    assert_eq!(net.connections(), (1, 1));
    assert_eq!(rule.step(true, quiet(&net), now), Change::Clean);
}
