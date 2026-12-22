//! A SIGHUP replaces the local-root groups, whole.
//!
//! cardano-node 11.2.4 `updateTopologyConfiguration` (cardano-node 206291115d
//! `Run.hs` L718-739) writes the reloaded topology's local roots to
//! `localRootsVar`, and the governor takes them as they are
//! (ouroboros-network 2.1.1.0 `Governor/Monitor.hs` `localRoots`). These tests
//! send the real signal to a running `Node::run`.

use super::empty_topology_tests::{counted_clock, only_sighup_test, with_hang_guard};
use super::era_tag_tests::Harness;
use super::networking::{ConnectionDirection, NodePeerManager};
use crate::topology::Topology;
use dugite_network::peer::manager::PeerState;
use dugite_primitives::era::Era;
use std::net::SocketAddr;
use std::time::Duration;

const PV: u64 = 10;
const RUN_SLOTS: u64 = 100;
const POLL: Duration = Duration::from_millis(5);
/// A reload applies at once; only one that never comes takes this long.
const LIMIT: Duration = Duration::from_secs(20);

/// A loopback address nothing listens on, so a dial to it fails at once.
fn closed_loopback_addr() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.local_addr().expect("local addr")
}

struct Group {
    addr: SocketAddr,
    trustable: bool,
    hot: u16,
    warm: u16,
}

fn group(addr: SocketAddr, trustable: bool, hot: u16, warm: u16) -> Group {
    Group {
        addr,
        trustable,
        hot,
        warm,
    }
}

/// A `LocalRootsOnly` node's topology: these groups, no other peer source.
fn topology(groups: &[Group]) -> String {
    let groups: Vec<String> = groups
        .iter()
        .map(|g| {
            format!(
                r#"{{ "accessPoints": [ {{ "address": "{}", "port": {} }} ], "advertise": false, "trustable": {}, "hotValency": {}, "warmValency": {} }}"#,
                g.addr.ip(),
                g.addr.port(),
                g.trustable,
                g.hot,
                g.warm
            )
        })
        .collect();
    format!(
        r#"{{ "bootstrapPeers": null, "localRoots": [ {} ], "publicRoots": [], "useLedgerAfterSlot": -1 }}"#,
        groups.join(", ")
    )
}

/// The peer manager's groups: `(address, trustable, hot, warm)`.
fn groups(pm: &NodePeerManager) -> Vec<(SocketAddr, bool, usize, usize)> {
    pm.local_root_groups()
        .iter()
        .map(|g| {
            assert_eq!(g.addrs.len(), 1);
            (g.addrs[0], g.trustable, g.hot_valency, g.warm_valency)
        })
        .collect()
}

/// Run a node on `before`; once it has registered it, do `prepare`, write
/// `after`, and signal until `done` holds. Panics if it never does.
async fn reload(
    before: &[Group],
    prepare: impl FnOnce(&mut NodePeerManager),
    after: &[Group],
    done: impl Fn(&NodePeerManager) -> bool,
) -> Harness {
    // Before anything else, so that the signal cannot end this process.
    let _guard = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).unwrap();
    let mut h = Harness::new(PV).await;
    let (tip, _) = h.bootstrap(Era::Conway, PV).await;
    let path = h.dir.path().join("topology.json");
    std::fs::write(&path, topology(before)).unwrap();
    h.node.topology = Topology::load(&path).expect("a valid topology");
    h.node.topology_path = path.clone();
    let (clock, _) = counted_clock(&h, tip + 1, RUN_SLOTS).await;
    h.node.slot_clock_now_for_test = Some(clock);

    let pm = h.node.peer_manager.clone();
    let observe = async {
        while pm.read().await.local_root_groups().len() < before.len() {
            tokio::time::sleep(POLL).await;
        }
        prepare(&mut *pm.write().await);
        std::fs::write(&path, topology(after)).unwrap();
        let mut polls = 0;
        while !done(&*pm.read().await) {
            // The node's handler may not be installed yet: signal again.
            if polls % 100 == 0 {
                // SAFETY: `raise` has no memory effects, and the signal has a
                // handler (`_guard`).
                assert_eq!(unsafe { libc::raise(libc::SIGHUP) }, 0);
            }
            polls += 1;
            tokio::time::sleep(POLL).await;
        }
    };
    let out = tokio::select! {
        biased;
        r = h.node.run() => panic!("Node::run returned: {r:?}"),
        r = tokio::time::timeout(LIMIT, observe) => r,
    };
    if out.is_err() {
        panic!(
            "the reload did not take effect: groups {:?}",
            groups(&*pm.read().await)
        );
    }
    h
}

/// A group the operator downgrades to `trustable: false` is trusted no more.
#[test]
fn a_sighup_downgrades_a_trustable_local_root() {
    let _one = only_sighup_test();
    with_hang_guard("sighup_downgrade", || async {
        let a = closed_loopback_addr();
        reload(
            &[group(a, true, 1, 1)],
            |pm| assert_eq!(groups(pm), [(a, true, 1, 1)]),
            &[group(a, false, 1, 1)],
            |pm| groups(pm) == [(a, false, 1, 1)],
        )
        .await;
    });
}

/// A local root added by a SIGHUP is one, with its valencies and trust, and
/// the groups that stay take their new valencies.
#[test]
fn a_sighup_adds_a_local_root_group_and_changes_valencies() {
    let _one = only_sighup_test();
    with_hang_guard("sighup_added", || async {
        let (a, b) = (closed_loopback_addr(), closed_loopback_addr());
        reload(
            &[group(a, false, 1, 1)],
            |_| {},
            &[group(a, false, 1, 2), group(b, true, 2, 3)],
            |pm| groups(pm) == [(a, false, 1, 2), (b, true, 2, 3)],
        )
        .await;
    });
}

/// A local root removed by a SIGHUP stays a known peer; hot, it is demoted.
#[test]
fn a_sighup_demotes_a_removed_hot_local_root() {
    let _one = only_sighup_test();
    with_hang_guard("sighup_removed", || async {
        let (a, b) = (closed_loopback_addr(), closed_loopback_addr());
        let h = reload(
            &[group(a, true, 1, 1)],
            |pm| {
                pm.peer_connected(&a, ConnectionDirection::Outbound);
                pm.inner.promote_to_hot(&a);
            },
            &[group(b, true, 1, 1)],
            |pm| {
                groups(pm) == [(b, true, 1, 1)]
                    && pm
                        .inner
                        .get_peer(&a)
                        .is_some_and(|p| p.state != PeerState::Hot)
            },
        )
        .await;
        let pm = h.node.peer_manager.read().await;
        assert!(pm.inner.get_peer(&a).is_some(), "still known");
    });
}
