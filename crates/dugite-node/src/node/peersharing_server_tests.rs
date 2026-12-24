//! What we answer to a peer that asks for addresses.
//!
//! cardano-node answers from its known peers, afresh for each request, with
//! those that satisfy `getPeerSharingResponsePeers` (ouroboros-network 2.1.1.0
//! `State/KnownPeers.hs` L580-593):
//!
//! ```haskell
//! KnownPeerInfo
//!   { knownPeerAdvertise        = SJust DoAdvertisePeer
//!   , knownSuccessfulConnection = True
//!   , knownPeerFailCount        = 0
//!   } -> True
//! ```
//!
//! The flag is `DoAdvertisePeer` for a local root that the operator advertises
//! and for a peer learned from another one. It is `DoNotAdvertisePeer` for
//! bootstrap and big ledger peers, and not set for the other ledger peers.
//!
//! These tests ask over a real connection. The peers we know have public
//! addresses, so their connections are not real.

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use dugite_network::peer::discovery::{DnsResolver, SrvRecord};
use dugite_network::protocol::peersharing::{decode_message, encode_message, PeerSharingMessage};
use dugite_network::MuxChannel;

use super::connection_lifecycle::tests::servers_peer_manager;
use super::connection_lifecycle::ConnectionLifecycleManager;
use super::networking::NodePeerManager;
use super::peer_connection::{PeerConnection, PeerConnectionDirection};
use super::topology_roots::TopologyRoots;
use crate::topology::Topology;

const MAGIC: u64 = 764_824_073;

fn addr(s: &str) -> SocketAddr {
    s.parse().unwrap()
}

fn addrs<const N: usize>(list: [&str; N]) -> BTreeSet<SocketAddr> {
    list.map(addr).into()
}

fn topology(roots: &[(&str, bool)]) -> Topology {
    let groups: Vec<_> = roots
        .iter()
        .map(|(peer, advertise)| {
            let (address, port) = peer.rsplit_once(':').unwrap();
            let address = address.trim_matches(['[', ']']);
            let port: u16 = port.parse().unwrap();
            serde_json::json!({
                "accessPoints": [{ "address": address, "port": port }],
                "advertise": advertise,
                "valency": 1,
            })
        })
        .collect();
    serde_json::from_value(serde_json::json!({ "localRoots": groups, "publicRoots": [] })).unwrap()
}

struct Net {
    lc: ConnectionLifecycleManager,
    /// The end of the peer that asks.
    remote: PeerConnection,
    client: MuxChannel,
    /// The topology in force.
    roots: TopologyRoots,
}

/// Each name with the address it has now.
struct Names(HashMap<&'static str, IpAddr>);

impl Names {
    fn new<const N: usize>(names: [(&'static str, &str); N]) -> Self {
        Self(names.map(|(name, ip)| (name, ip.parse().unwrap())).into())
    }
}

#[async_trait::async_trait]
impl DnsResolver for Names {
    async fn srv_lookup(&self, _host: &str) -> Result<Vec<SrvRecord>, String> {
        Ok(vec![])
    }

    async fn a_aaaa_lookup(&self, host: &str) -> Vec<IpAddr> {
        self.0.get(host).copied().into_iter().collect()
    }
}

/// A connection we opened (`outbound`) or the peer did, with peer sharing on or
/// off at each end.
async fn net(outbound: bool, ours: bool, theirs: bool) -> Net {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listens = listener.local_addr().unwrap();
    let (dials, accepts) = if outbound {
        (ours, theirs)
    } else {
        (theirs, ours)
    };
    let (dialled, (peer, accepted)) = tokio::join!(
        PeerConnection::connect(listens, MAGIC, false, dials, None, None),
        async {
            let (stream, peer) = listener.accept().await.unwrap();
            let conn = PeerConnection::accept(stream, peer, MAGIC, false, accepts).await;
            (peer, conn.unwrap())
        }
    );
    let dialled = dialled.unwrap();
    let mut lc = ConnectionLifecycleManager::new_for_test();
    let shared = servers_peer_manager(&lc);
    let mut pm = shared.write().await;
    let mut remote = if outbound {
        lc.register_warm_connection(listens, dialled, 1.0, &mut pm)
            .await
            .unwrap();
        accepted
    } else {
        lc.register_inbound_connection(peer, accepted, 1.0, &mut pm)
            .await
            .unwrap();
        dialled
    };
    drop(pm);
    let client = remote.peersharing_client_channel.take().unwrap();
    Net {
        lc,
        remote,
        client,
        roots: TopologyRoots::new(topology(&[])),
    }
}

/// A connection that this peer has opened, not taken by our governor yet.
fn opened_by(peer: SocketAddr) -> PeerConnection {
    let mut conn = PeerConnection::fake_with_hot_channels(peer);
    conn.direction = PeerConnectionDirection::Inbound;
    conn.release_from_use(Duration::ZERO);
    conn
}

impl Net {
    async fn pm<R>(&self, f: impl FnOnce(&mut NodePeerManager) -> R) -> R {
        let shared = servers_peer_manager(&self.lc);
        let mut pm = shared.write().await;
        f(&mut pm)
    }

    /// We dial this peer, and it accepts.
    async fn dial(&mut self, peer: &str) {
        let peer = addr(peer);
        let shared = servers_peer_manager(&self.lc);
        let mut pm = shared.write().await;
        let conn = PeerConnection::fake_with_hot_channels(peer);
        self.lc
            .register_warm_connection(peer, conn, 1.0, &mut pm)
            .await
            .unwrap();
    }

    /// This peer dials us.
    async fn dialled_by(&mut self, peer: &str) {
        let peer = addr(peer);
        let shared = servers_peer_manager(&self.lc);
        let mut pm = shared.write().await;
        let conn = opened_by(peer);
        self.lc
            .register_inbound_connection(peer, conn, 1.0, &mut pm)
            .await
            .unwrap();
    }

    /// Another peer told us of this one, and we dialled it.
    async fn learn_and_dial(&mut self, peer: &str) {
        self.pm(|pm| pm.add_shared_peer(addr(peer))).await;
        self.dial(peer).await;
    }

    /// A group of local roots, in the topology since startup.
    async fn local_root(&mut self, advertise: bool, members: &[&str]) {
        let mut group = topology(&[(members[0], advertise)]).local_roots.remove(0);
        for member in &members[1..] {
            let other = topology(&[(*member, advertise)]).local_roots.remove(0);
            group.access_points.extend(other.access_points);
        }
        let mut topology = self.roots.topology();
        topology.local_roots.push(group);
        let shared = servers_peer_manager(&self.lc);
        self.roots.reconfigure(&shared, topology).await;
    }

    /// Startup's resolution of the local roots, and each later one.
    async fn resolve(&self, dns: &Names) {
        let shared = servers_peer_manager(&self.lc);
        self.roots.resolve(dns, &shared).await;
    }

    /// A SIGHUP reload of a topology with these local roots, each with its
    /// `advertise` flag. No name resolves during it.
    async fn reload(&self, roots: &[(&str, bool)]) {
        let topology = topology(roots);
        let shared = servers_peer_manager(&self.lc);
        super::add_reloaded_topology_peers(
            &shared,
            &Default::default(),
            &self.roots,
            &Names::new([]),
            topology,
        )
        .await;
    }

    /// The answer to `MsgShareRequest amount`, `None` if the connection ends.
    async fn ask_in_order(&mut self, amount: u8) -> Option<Vec<SocketAddr>> {
        let request = encode_message(&PeerSharingMessage::MsgShareRequest(amount));
        self.client.send(request).await.unwrap();
        // `recv` does not end with the connection.
        let remote = &self.remote;
        let ended = async {
            while remote.is_alive() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let answer = tokio::select! {
            biased;
            answer = self.client.recv() => answer.unwrap(),
            () = ended => return None,
            () = tokio::time::sleep(Duration::from_secs(20)) => {
                panic!("neither an answer nor the end of the connection")
            }
        };
        match decode_message(&answer).unwrap() {
            PeerSharingMessage::MsgSharePeers(peers) => Some(peers),
            other => panic!("{other:?}"),
        }
    }

    async fn ask(&mut self) -> BTreeSet<SocketAddr> {
        let peers = self.ask_in_order(255).await.expect("the connection ended");
        peers.into_iter().collect()
    }
}

/// `advertise: false` hides the host, not one of its ports: a block producer
/// that dials its relay comes from another one. Another node behind the same
/// address is hidden with it.
#[tokio::test]
async fn a_local_root_that_is_not_advertised_is_not_shared_from_any_port() {
    let mut net = net(false, true, true).await;
    net.local_root(false, &["1.2.3.4:3001", "[2a00:1450::4]:3001"])
        .await;
    net.dial("1.2.3.4:3001").await;
    net.dialled_by("1.2.3.4:50123").await;
    net.dialled_by("[2a00:1450::4]:50123").await;
    net.dialled_by("[::ffff:1.2.3.4]:50124").await;
    net.learn_and_dial("1.2.3.4:4000").await;
    net.learn_and_dial("[2a00:1450::4]:4000").await;
    net.learn_and_dial("[::ffff:1.2.3.4]:4001").await;
    net.learn_and_dial("5.6.7.8:3001").await;
    assert_eq!(net.ask().await, addrs(["5.6.7.8:3001"]));
}

/// The operator advertises one of two nodes behind an address, and not the
/// other.
#[tokio::test]
async fn an_advertised_local_root_is_shared_beside_a_hidden_one() {
    let mut net = net(false, true, true).await;
    net.local_root(false, &["1.2.3.4:3001", "1.2.3.5:3001"])
        .await;
    net.local_root(true, &["1.2.3.4:3002", "1.2.3.5:3001"])
        .await;
    for peer in ["1.2.3.4:3001", "1.2.3.4:3002", "1.2.3.5:3001"] {
        net.dial(peer).await;
    }
    assert_eq!(net.ask().await, addrs(["1.2.3.4:3002"]));
}

/// The port a peer dials from need not be the one it listens on. It is shared
/// at an address where we have reached it.
#[tokio::test]
async fn a_peer_that_dialled_us_is_shared_only_where_we_reached_it() {
    let mut net = net(false, true, true).await;
    net.dialled_by("5.6.7.8:50123").await;
    assert_eq!(net.ask().await, addrs([]));
    net.learn_and_dial("5.6.7.8:3001").await;
    assert_eq!(net.ask().await, addrs(["5.6.7.8:3001"]));
}

/// A local root is a peer that listens at its address, so one that dials us
/// from there and is ready to serve us needs no second connection
/// (`Governor/EstablishedPeers.hs` L607 of ouroboros-network 2.1.1.0 marks it
/// when it takes the peer's own connection for its promotion to warm).
#[tokio::test]
async fn an_advertised_local_root_that_dialled_us_is_shared() {
    let mut net = net(false, true, true).await;
    net.local_root(true, &["1.2.3.4:3001", "1.2.3.5:3001"])
        .await;
    net.dialled_by("1.2.3.4:3001").await;
    // This one would not serve us, and from here we have not reached it.
    let mut conn = opened_by(addr("1.2.3.5:3001"));
    conn.negotiated_duplex = false;
    let shared = servers_peer_manager(&net.lc);
    let mut pm = shared.write().await;
    net.lc
        .register_inbound_connection(addr("1.2.3.5:3001"), conn, 1.0, &mut pm)
        .await
        .unwrap();
    let serves = net.lc.promote_to_warm(addr("1.2.3.4:3001"), &mut pm).await;
    serves.expect("our governor takes its connection");
    let does_not = net.lc.promote_to_warm(addr("1.2.3.5:3001"), &mut pm).await;
    assert!(does_not.is_err());
    drop(pm);
    assert_eq!(net.ask().await, addrs(["1.2.3.4:3001"]));
}

/// The operator says that a private address may be shared. Nobody else can use
/// it, in whichever way it is written.
#[tokio::test]
async fn a_private_address_is_not_shared_even_if_advertised() {
    let mut net = net(false, true, true).await;
    let private = ["10.0.0.1:3001", "[::ffff:10.0.0.1]:3001"];
    net.local_root(true, &["1.2.3.4:3001", private[0], private[1]])
        .await;
    for peer in ["1.2.3.4:3001", private[0], private[1]] {
        net.dial(peer).await;
    }
    assert_eq!(net.ask().await, addrs(["1.2.3.4:3001"]));
}

/// cardano-node gives every local root its current flag when the topology is
/// reloaded (ouroboros-network 2.1.1.0 `Governor/Monitor.hs` L365-377).
#[tokio::test]
async fn a_reload_changes_the_advertise_flag() {
    let mut net = net(false, true, true).await;
    net.local_root(true, &["1.2.3.4:3001"]).await;
    net.dial("1.2.3.4:3001").await;
    net.learn_and_dial("1.2.3.4:4000").await;
    net.learn_and_dial("5.6.7.8:3001").await;
    let with = ["1.2.3.4:3001", "1.2.3.4:4000", "5.6.7.8:3001"];
    let without = ["5.6.7.8:3001"];
    assert_eq!(net.ask().await, addrs(with));
    net.reload(&[("1.2.3.4:3001", false)]).await;
    assert_eq!(net.ask().await, addrs(without));
    net.reload(&[("1.2.3.4:3001", true)]).await;
    assert_eq!(net.ask().await, addrs(with));
}

/// A block producer that the operator adds to a running relay is hidden like
/// one that was there at startup, and stays hidden when it is taken out again.
#[tokio::test]
async fn a_local_root_hidden_by_a_reload_is_hidden_at_every_port() {
    let mut net = net(false, true, true).await;
    net.learn_and_dial("1.2.3.4:4000").await;
    net.learn_and_dial("5.6.7.8:3001").await;
    assert_eq!(net.ask().await.len(), 2);
    net.reload(&[("1.2.3.4:3001", false)]).await;
    assert_eq!(net.ask().await, addrs(["5.6.7.8:3001"]));
    net.reload(&[]).await;
    assert_eq!(net.ask().await, addrs(["5.6.7.8:3001"]));
}

/// After a reload, the periodic resolution goes on with the names of the new
/// topology and does not bring back the flags of the old one.
#[tokio::test]
async fn a_reloaded_topology_stays_in_force_when_names_resolve_again() {
    let mut net = net(false, true, true).await;
    net.local_root(true, &["localhost:3001"]).await;
    let names = Names::new([("localhost", "1.2.3.4"), ("localhost.", "5.6.7.8")]);
    net.resolve(&names).await;
    net.dial("1.2.3.4:3001").await;
    net.learn_and_dial("5.6.7.8:4000").await;
    net.learn_and_dial("5.6.7.9:3001").await;
    let all = ["1.2.3.4:3001", "5.6.7.8:4000", "5.6.7.9:3001"];
    assert_eq!(net.ask().await, addrs(all));

    net.reload(&[("localhost:3001", false), ("localhost.:3001", false)])
        .await;
    net.resolve(&names).await;
    assert_eq!(net.ask().await, addrs(["5.6.7.9:3001"]));

    net.reload(&[("localhost:3001", true)]).await;
    let shown = ["1.2.3.4:3001", "5.6.7.9:3001"];
    assert_eq!(
        net.ask().await,
        addrs(shown),
        "at once: its address is known"
    );
    net.resolve(&names).await;
    assert_eq!(net.ask().await, addrs(shown));
}

/// While the name of a hidden local root has not resolved, any peer could be
/// that root. A lookup that fails later leaves it where it was.
#[tokio::test]
async fn a_hidden_name_that_does_not_resolve_stays_hidden() {
    let mut net = net(false, true, true).await;
    net.local_root(true, &["9.9.9.9:3001"]).await;
    net.local_root(false, &["a.example:3001", "b.example:3001"])
        .await;
    net.dial("9.9.9.9:3001").await;
    for peer in ["1.2.3.4:4000", "1.2.3.5:4000", "5.6.7.8:3001"] {
        net.learn_and_dial(peer).await;
    }
    assert_eq!(net.ask().await, addrs(["9.9.9.9:3001"]));

    let a = ("a.example", "1.2.3.4");
    net.resolve(&Names::new([a])).await;
    assert_eq!(net.ask().await, addrs(["9.9.9.9:3001"]), "b is unknown");

    let both = Names::new([a, ("b.example", "1.2.3.5")]);
    let rest = ["9.9.9.9:3001", "5.6.7.8:3001"];
    net.resolve(&both).await;
    assert_eq!(net.ask().await, addrs(rest));

    // Now only one of them resolves.
    net.resolve(&Names::new([a])).await;
    assert_eq!(net.ask().await, addrs(rest));
    let members = net.pm(|pm| pm.local_root_groups()[1].addrs.clone()).await;
    assert_eq!(members, ["1.2.3.4:3001", "1.2.3.5:3001"].map(addr));
}

/// What a hidden name resolved to before may still be the same host.
#[tokio::test]
async fn a_hidden_name_hides_its_former_address_too() {
    let mut net = net(false, true, true).await;
    net.local_root(false, &["a.example:3001"]).await;
    for ip in ["1.2.3.4", "1.2.3.5"] {
        net.resolve(&Names::new([("a.example", ip)])).await;
    }
    for peer in ["1.2.3.4:4000", "1.2.3.5:4000", "5.6.7.8:3001"] {
        net.learn_and_dial(peer).await;
    }
    assert_eq!(net.ask().await, addrs(["5.6.7.8:3001"]));
}

/// One connection, one run of the protocol, and a new list for each request.
#[tokio::test]
async fn the_list_is_made_for_each_request() {
    let mut net = net(false, true, true).await;
    assert_eq!(net.ask().await, addrs([]));
    net.learn_and_dial("5.6.7.8:3001").await;
    net.learn_and_dial("5.6.7.9:3001").await;
    assert_eq!(net.ask().await, addrs(["5.6.7.8:3001", "5.6.7.9:3001"]));
    net.pm(|pm| pm.peer_failed(&addr("5.6.7.8:3001"))).await;
    assert_eq!(net.ask().await, addrs(["5.6.7.9:3001"]));
    // The operator hides it.
    net.local_root(false, &["5.6.7.9:3001"]).await;
    assert_eq!(net.ask().await, addrs([]));
}

/// The advertise flag by the origin of a peer. We reached all of them but one.
#[tokio::test]
async fn only_advertised_peers_that_we_reached_are_shared() {
    let mut net = net(false, true, true).await;
    net.local_root(true, &["1.1.1.1:3001"]).await;
    net.pm(|pm| {
        pm.add_shared_peer(addr("1.1.1.2:3001"));
        pm.add_shared_peer(addr("1.1.1.3:3001"));
        pm.add_ledger_peer(addr("1.1.1.4:3001"));
        pm.add_ledger_peer(addr("1.1.1.5:3001"));
        pm.add_big_ledger_peer(addr("1.1.1.5:3001"));
        pm.add_shared_peer(addr("1.1.1.6:3001"));
        pm.add_big_ledger_peer(addr("1.1.1.6:3001"));
        pm.add_config_peer(addr("1.1.1.7:3001"));
        pm.add_shared_peer(addr("1.1.1.8:3001"));
        pm.add_bootstrap_peer(addr("1.1.1.8:3001"));
    })
    .await;
    for n in [1, 2, 4, 5, 6, 7, 8] {
        net.dial(&format!("1.1.1.{n}:3001")).await;
    }
    assert_eq!(net.ask().await, addrs(["1.1.1.1:3001", "1.1.1.2:3001"]));
}

/// At most 10 at a time (`ps_POLICY_PEER_SHARE_MAX_PEERS`), and the same ones
/// to whoever asks again, so that asking often does not list all we know
/// (`ps_POLICY_PEER_SHARE_STICKY_TIME`, ouroboros-network 2.1.1.0
/// `PeerSharing.hs` L164-174).
#[tokio::test]
async fn asking_again_does_not_give_more_than_ten() {
    let mut net = net(false, true, true).await;
    for n in 1..=30 {
        net.learn_and_dial(&format!("1.1.1.{n}:3001")).await;
    }
    let first = net.ask_in_order(255).await.unwrap();
    assert_eq!(first.len(), 10);
    for _ in 0..5 {
        assert_eq!(net.ask_in_order(255).await.unwrap(), first);
    }
    assert_eq!(net.ask_in_order(3).await.unwrap(), first[..3]);
    assert!(net.ask_in_order(0).await.unwrap().is_empty());
}

/// Unless both sides agreed on peer sharing, the connection does not have it,
/// as in cardano-node (cardano-diffusion 1.4.1.0 `NodeToNode.hs` L324-333),
/// whose mux ends a connection on which bytes of an unknown mini-protocol
/// arrive.
#[tokio::test]
async fn a_request_is_answered_only_if_both_sides_share() {
    for outbound in [true, false] {
        for (ours, theirs) in [(true, true), (true, false), (false, true), (false, false)] {
            let mut net = net(outbound, ours, theirs).await;
            let answered = net.ask_in_order(8).await.is_some();
            let agreed = ours && theirs;
            assert_eq!(
                answered, agreed,
                "outbound {outbound}, ours {ours}, theirs {theirs}"
            );
        }
    }
}

/// The other way in which the node dials.
#[tokio::test]
async fn a_peer_that_promote_to_warm_dialled_is_one_we_reached() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer = listener.local_addr().unwrap();
    let mut lc = ConnectionLifecycleManager::new_for_test();
    let shared = servers_peer_manager(&lc);
    let mut pm = shared.write().await;
    let (dialled, _accepted) = tokio::join!(lc.promote_to_warm(peer, &mut pm), async {
        let (stream, from) = listener.accept().await.unwrap();
        PeerConnection::accept(stream, from, MAGIC, false, false).await
    });
    dialled.unwrap();
    assert!(pm.inner.get_peer(&peer).unwrap().reached);
}
