//! What our governor makes of the peers that dial us.
//!
//! cardano-node's governor counts and chooses among the peers it knows. A connection that a
//! peer opened adds nothing to them, and is used only when the governor promotes a peer it
//! knows (ouroboros-network 2.1.1.0 `Governor/EstablishedPeers.hs` L241-333,
//! `ConnectionManager/Core.hs` L1267-1372).

use super::connection_lifecycle::ConnectionLifecycleManager;
use super::idle_inbound_tests::connection;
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
    assert_eq!(net.known_as(), Some((PeerState::Cold, 0)));
    for _ in 0..2 {
        net.act(GovernorAction::PromoteToWarm).await;
        assert_eq!(net.known_as(), Some((PeerState::Warm, 0)));
        assert_eq!(net.connections(), (1, 1), "not dialled");
        assert_eq!(net.pm.outbound_peer_count(), 1);

        net.act(GovernorAction::DemoteToCold).await;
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
