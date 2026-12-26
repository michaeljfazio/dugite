//! The topology in force and its root peers, resolved.
//!
//! cardano-node 11.2.4 keeps the topology's local roots in `localRootsVar`,
//! which `updateTopologyConfiguration` (cardano-node 206291115d `Run.hs`
//! L718-739) overwrites on SIGHUP. ouroboros-network 2.1.1.0
//! `RootPeersDNS/LocalRootPeers.hs` `localRootPeersProvider` turns it into
//! groups of addresses, and the governor takes the whole new list
//! (`Governor/Monitor.hs` `localRoots`). [`TopologyRoots`] is both variables.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use dugite_network::address::canonical;
use dugite_network::peer::discovery::{resolve_with_srv, DnsResolver};
use tokio::sync::RwLock;
use tracing::{info, warn};

use super::networking::{LocalRootGroupInfo, NodePeerManager};
use super::{local_root_group_info, registers_as_bootstrap_peer};
use crate::topology::{Topology, TopologyPeerSource};

type AccessPoint = (String, u16);

/// The topology in force, and the addresses its names last resolved to.
pub(crate) struct TopologyRoots {
    state: std::sync::RwLock<State>,
}

struct State {
    topology: Topology,
    /// Names only: an IP address needs no resolution. An entry is replaced by
    /// a later answer and kept when a lookup fails. Empty if none succeeded yet.
    resolved: HashMap<AccessPoint, Vec<SocketAddr>>,
    /// The addresses that a name of the topology in force resolved to before, as long as
    /// one is a bootstrap peer. A name that leaves the topology takes them with it.
    former: HashMap<AccessPoint, std::collections::HashSet<SocketAddr>>,
}

impl State {
    fn addrs(&self, address: &str, port: u16) -> Vec<SocketAddr> {
        match address.parse::<IpAddr>() {
            Ok(ip) => vec![canonical(SocketAddr::new(ip, port))],
            Err(_) => self
                .resolved
                .get(&(address.to_string(), port))
                .cloned()
                .unwrap_or_default(),
        }
    }

    /// The local-root groups, less those with no address yet.
    fn groups(&self) -> Vec<LocalRootGroupInfo> {
        self.topology
            .local_roots
            .iter()
            .enumerate()
            .map(|(index, group)| {
                let addrs = group
                    .access_points
                    .iter()
                    .flat_map(|ap| self.addrs(&ap.address, ap.port))
                    .collect();
                local_root_group_info(index, group, addrs)
            })
            .filter(|group| !group.addrs.is_empty())
            .collect()
    }
}

impl TopologyRoots {
    pub(crate) fn new(topology: Topology) -> Self {
        Self {
            state: std::sync::RwLock::new(State {
                topology,
                resolved: HashMap::new(),
                former: HashMap::new(),
            }),
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, State> {
        self.state.write().unwrap_or_else(|e| e.into_inner())
    }

    /// The topology in force.
    pub(crate) fn topology(&self) -> Topology {
        self.read().topology.clone()
    }

    /// Put `topology` in force. Its roots given by address, and by a name that
    /// was resolved before, apply at once; [`Self::resolve`] adds the others.
    pub(crate) async fn reconfigure(&self, pm: &RwLock<NodePeerManager>, topology: Topology) {
        {
            let mut state = self.write();
            let names: std::collections::HashSet<AccessPoint> = topology
                .detailed_peers()
                .into_iter()
                .map(|p| (p.address, p.port))
                .collect();
            state.resolved.retain(|name, _| names.contains(name));
            state.former.retain(|name, _| names.contains(name));
            state.topology = topology;
        }
        self.publish(pm).await;
    }

    /// Look up every root given by name, and give the peer manager the roots
    /// as they now stand.
    pub(crate) async fn resolve(&self, resolver: &dyn DnsResolver, pm: &RwLock<NodePeerManager>) {
        let names: std::collections::BTreeSet<AccessPoint> = self
            .topology()
            .detailed_peers()
            .into_iter()
            .map(|p| (p.address, p.port))
            .filter(|(address, _)| address.parse::<IpAddr>().is_err())
            .collect();
        let answers =
            futures::future::join_all(names.into_iter().map(|(address, port)| async move {
                let addrs = resolve_with_srv(resolver, &address, port).await;
                ((address, port), addrs)
            }))
            .await;
        {
            let mut state = self.write();
            for ((address, port), addrs) in answers {
                let mut addrs: Vec<_> = addrs.into_iter().map(canonical).collect();
                // The servers of a name rotate its records: no change of a group.
                addrs.sort_unstable();
                if !addrs.is_empty() {
                    let name = (address, port);
                    if let Some(before) = state.resolved.insert(name.clone(), addrs) {
                        state.former.entry(name).or_default().extend(before);
                    }
                } else if !state.resolved.contains_key(&(address.clone(), port)) {
                    // Once only: the loop tries again every five minutes.
                    warn!(
                        %address,
                        port,
                        "Failed to resolve peer address (SRV + A/AAAA both failed)"
                    );
                    state.resolved.insert((address, port), Vec::new());
                }
            }
        }
        self.publish(pm).await;
    }

    /// Give the peer manager all it holds of the topology, as it now stands,
    /// under one lock: its peers, the flags of the local roots and their groups.
    pub(crate) async fn publish(&self, pm: &RwLock<NodePeerManager>) {
        let mut pm = pm.write().await;
        let mut state = self.write();
        let mut bootstrap_peers = std::collections::HashSet::new();
        let mut former_bootstrap_peers = std::collections::HashSet::new();
        let mut other_roots = std::collections::HashSet::new();
        let mut public_roots = HashMap::new();
        let bootstrap_peers_in_use = pm.bootstrap_peers_in_use();
        for peer in state.topology.detailed_peers() {
            let bootstrap = registers_as_bootstrap_peer(&peer);
            if bootstrap {
                let name = (peer.address.clone(), peer.port);
                former_bootstrap_peers.extend(state.former.get(&name).into_iter().flatten());
            }
            for addr in state.addrs(&peer.address, peer.port) {
                if bootstrap {
                    bootstrap_peers.insert(addr);
                    if !bootstrap_peers_in_use {
                        continue;
                    }
                } else {
                    other_roots.insert(addr);
                }
                pm.add_config_peer(addr);
                if peer.source == TopologyPeerSource::PublicRoot {
                    *public_roots.entry(addr).or_insert(true) &= peer.advertise;
                }
                // After `add_config_peer`, so that the peer table has it.
                if bootstrap {
                    pm.add_bootstrap_peer(addr);
                }
            }
        }
        pm.retain_bootstrap_peers(&bootstrap_peers, &former_bootstrap_peers, &other_roots);
        state.former.retain(|_, addrs| {
            addrs.retain(|addr| pm.is_bootstrap_peer(addr));
            !addrs.is_empty()
        });
        public_roots.retain(|_, advertise| *advertise);
        pm.set_advertised_public_roots(public_roots.into_keys().collect());
        pm.set_local_root_flags(&state.topology.local_roots);
        for ((host, port), addrs) in &state.resolved {
            if !addrs.is_empty() {
                pm.local_root_resolved(host, *port, addrs);
            }
        }
        // The current local roots are in here too, which changes nothing.
        other_roots.extend(bootstrap_peers);
        if pm.set_local_root_groups(state.groups(), &other_roots) {
            info!(groups = pm.local_root_groups().len(), "Local roots changed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::networking::PeerManagerConfig;
    use super::*;
    use dugite_network::peer::discovery::SrvRecord;

    /// Answers A/AAAA lookups from a table.
    #[derive(Default)]
    struct Table(HashMap<&'static str, IpAddr>);

    /// Has these records for every name, in this order.
    struct Records([&'static str; 2]);

    #[async_trait::async_trait]
    impl DnsResolver for Records {
        async fn srv_lookup(&self, _host: &str) -> Result<Vec<SrvRecord>, String> {
            Ok(vec![])
        }
        async fn a_aaaa_lookup(&self, _host: &str) -> Vec<IpAddr> {
            self.0.iter().map(|ip| ip.parse().unwrap()).collect()
        }
    }

    #[async_trait::async_trait]
    impl DnsResolver for Table {
        async fn srv_lookup(&self, _host: &str) -> Result<Vec<SrvRecord>, String> {
            Ok(vec![])
        }
        async fn a_aaaa_lookup(&self, host: &str) -> Vec<IpAddr> {
            self.0.get(host).copied().into_iter().collect()
        }
    }

    fn topology(hosts: &[&str]) -> Topology {
        let points: Vec<String> = hosts
            .iter()
            .map(|h| format!(r#"{{ "address": "{h}", "port": 3001 }}"#))
            .collect();
        serde_json::from_str(&format!(
            r#"{{ "localRoots": [ {{ "accessPoints": [ {} ], "advertise": false, "valency": 1 }} ],
                 "publicRoots": [], "useLedgerAfterSlot": -1 }}"#,
            points.join(", ")
        ))
        .unwrap()
    }

    async fn members(pm: &RwLock<NodePeerManager>) -> Vec<String> {
        pm.read()
            .await
            .local_root_groups()
            .iter()
            .flat_map(|g| g.addrs.iter().map(|a| a.ip().to_string()))
            .collect()
    }

    /// Records that come in another order change nothing, so that the log does not
    /// say every five minutes that the local roots changed.
    #[tokio::test]
    async fn rotated_records_are_the_same_group() {
        let pm = RwLock::new(NodePeerManager::new(PeerManagerConfig::default()));
        let roots = TopologyRoots::new(topology(&["a.example"]));
        roots.resolve(&Records(["10.0.0.1", "10.0.0.2"]), &pm).await;
        let first = pm.read().await.local_root_groups().to_vec();
        roots.resolve(&Records(["10.0.0.2", "10.0.0.1"]), &pm).await;
        assert_eq!(pm.read().await.local_root_groups(), first);
        assert_eq!(members(&pm).await.len(), 2);
    }

    /// A reload replaces the bootstrap peers, as cardano-node does: one that is
    /// gone from the topology, and not connected, is trusted no longer.
    #[tokio::test]
    async fn a_reload_replaces_the_bootstrap_peers() {
        let pm = RwLock::new(NodePeerManager::new(PeerManagerConfig::default()));
        let with = |ips: &[&str]| -> Topology {
            let peers: Vec<_> = ips
                .iter()
                .map(|ip| serde_json::json!({ "address": ip, "port": 3001 }))
                .collect();
            let mut json = serde_json::to_value(topology(&["10.0.0.9"])).unwrap();
            json["bootstrapPeers"] = peers.into();
            serde_json::from_value(json).unwrap()
        };
        let trusted = |pm: &NodePeerManager| {
            let mut ips: Vec<String> = pm
                .trusted_peer_addrs()
                .iter()
                .map(|a| a.ip().to_string())
                .collect();
            ips.sort();
            ips
        };
        let roots = TopologyRoots::new(with(&["10.0.0.1", "10.0.0.2"]));
        roots.publish(&pm).await;
        assert_eq!(trusted(&*pm.read().await), ["10.0.0.1", "10.0.0.2"]);
        roots
            .reconfigure(&pm, with(&["10.0.0.2", "10.0.0.3"]))
            .await;
        assert_eq!(trusted(&*pm.read().await), ["10.0.0.2", "10.0.0.3"]);
        roots.reconfigure(&pm, topology(&["10.0.0.9"])).await;
        assert!(trusted(&*pm.read().await).is_empty());
    }

    /// A bootstrap peer given by name is one as soon as the name resolves, and stays
    /// one through a reload that keeps the name and lookups that fail.
    #[tokio::test]
    async fn a_bootstrap_peer_given_by_name_outlives_a_failed_lookup() {
        let pm = RwLock::new(NodePeerManager::new(PeerManagerConfig::default()));
        let bootstrap = |names: &[&str]| -> Topology {
            let peers: Vec<_> = names
                .iter()
                .map(|name| serde_json::json!({ "address": name, "port": 3001 }))
                .collect();
            serde_json::from_value(serde_json::json!({
                "localRoots": [], "publicRoots": [], "bootstrapPeers": peers,
            }))
            .unwrap()
        };
        let a = std::collections::HashSet::from(["10.0.0.1:3001".parse().unwrap()]);
        let dns = Table(HashMap::from([("a.example", "10.0.0.1".parse().unwrap())]));

        let roots = TopologyRoots::new(bootstrap(&["a.example", "b.example"]));
        roots.publish(&pm).await;
        assert!(pm.read().await.trusted_peer_addrs().is_empty());
        roots.resolve(&dns, &pm).await;
        assert_eq!(pm.read().await.trusted_peer_addrs(), a);

        roots.reconfigure(&pm, bootstrap(&["a.example"])).await;
        assert_eq!(pm.read().await.trusted_peer_addrs(), a, "at once");
        roots.resolve(&Table::default(), &pm).await;
        assert_eq!(pm.read().await.trusted_peer_addrs(), a, "a failed lookup");

        roots.reconfigure(&pm, bootstrap(&["b.example"])).await;
        assert!(pm.read().await.trusted_peer_addrs().is_empty());
        roots.reconfigure(&pm, bootstrap(&["a.example"])).await;
        assert!(pm.read().await.trusted_peer_addrs().is_empty());
        roots.resolve(&dns, &pm).await;
        assert_eq!(pm.read().await.trusted_peer_addrs(), a, "resolved again");
    }

    /// A public root is shared as its entry says, once we have reached it, and as
    /// the last reload and lookup have it. A hidden local root and a bootstrap
    /// peer stay hidden if a public root names them too.
    #[tokio::test]
    async fn a_public_root_is_shared_as_its_entry_says() {
        let entry = |hosts: &[&str], advertise: bool| {
            let points: Vec<_> = hosts
                .iter()
                .map(|h| serde_json::json!({ "address": h, "port": 3001 }))
                .collect();
            serde_json::json!({ "accessPoints": points, "advertise": advertise, "valency": 1 })
        };
        let topology = |local, bootstrap: &[&str], public: serde_json::Value| -> Topology {
            serde_json::from_value(serde_json::json!({
                "localRoots": [local],
                "bootstrapPeers": entry(bootstrap, false)["accessPoints"],
                "publicRoots": public,
            }))
            .unwrap()
        };
        // Reach every peer, then ask for all that are shared.
        async fn shared(pm: &RwLock<NodePeerManager>) -> Vec<String> {
            let mut pm = pm.write().await;
            pm.reach_all_known_peers();
            let mut ips: Vec<String> = pm
                .peers_to_share(255, std::time::Instant::now())
                .iter()
                .map(|a| a.ip().to_string())
                .collect();
            ips.sort();
            ips
        }
        let dns = |ip: &str| Table(HashMap::from([("a.example", ip.parse().unwrap())]));
        let pm = RwLock::new(NodePeerManager::new(PeerManagerConfig::default()));
        let public = serde_json::json!([
            entry(
                &["1.1.1.1", "1.1.1.2", "1.1.1.3", "1.1.1.4", "a.example"],
                true
            ),
            entry(&["1.1.1.4", "1.1.1.5"], false),
        ]);
        let roots = TopologyRoots::new(topology(
            entry(&["1.1.1.2"], false),
            &["1.1.1.3"],
            public.clone(),
        ));
        roots.publish(&pm).await;
        assert!(
            pm.read()
                .await
                .peers_to_share(255, std::time::Instant::now())
                .is_empty(),
            "none is reached"
        );
        assert_eq!(shared(&pm).await, ["1.1.1.1"]);
        roots.resolve(&dns("1.1.2.1"), &pm).await;
        assert_eq!(shared(&pm).await, ["1.1.1.1", "1.1.2.1"], "resolved");
        roots.resolve(&dns("1.1.2.2"), &pm).await;
        assert_eq!(shared(&pm).await, ["1.1.1.1", "1.1.2.2"], "moved");

        let reload = serde_json::json!([entry(&["1.1.1.5"], true), entry(&["1.1.1.1"], false)]);
        roots
            .reconfigure(&pm, topology(entry(&["1.1.1.2"], false), &[], reload))
            .await;
        assert_eq!(shared(&pm).await, ["1.1.1.5"], "reloaded");
    }

    /// The peers that the churn closes, one at each turn, until it finds no more.
    async fn closed_by_the_churn(pm: &RwLock<NodePeerManager>) -> Vec<String> {
        use dugite_network::peer::governor::{
            Governor, GovernorAction, GovernorConfig, LocalRootGroupTarget, PeerTargets,
        };
        use std::time::Duration;
        let mut governor = Governor::new(GovernorConfig {
            targets: PeerTargets {
                target_warm: 0,
                target_hot: 0,
                max_cold: 0,
                target_warm_big_ledger: 0,
                target_hot_big_ledger: 0,
            },
            warm_churn_interval: Duration::ZERO,
            ..Default::default()
        });
        let mut closed = Vec::new();
        let mut pm = pm.write().await;
        for _ in 0..10 {
            let groups: Vec<_> = pm
                .local_root_groups()
                .iter()
                .map(|group| LocalRootGroupTarget {
                    members: group.addrs.iter().copied().collect(),
                    warm_valency: group.addrs.len(),
                    hot_valency: 0,
                })
                .collect();
            for action in governor.compute_actions(&pm.inner, &groups) {
                if let GovernorAction::DemoteToCold(addr) = action {
                    pm.inner.demote_to_cold(&addr);
                    closed.push(addr.ip().to_string());
                }
            }
        }
        closed.sort();
        closed
    }

    /// `aboveTargetOther`: a local root that a reload took out of the topology is a peer
    /// like any other, and is closed when there are more peers than wanted. The current
    /// local roots are not, nor, here, a public root or a bootstrap peer, also when it was
    /// taken out before.
    #[tokio::test]
    async fn the_churn_closes_a_local_root_that_a_reload_took_out() {
        let with = |local: &[&str], public: &[&str]| -> Topology {
            let mut json = serde_json::to_value(topology(local)).unwrap();
            let point = |ip: &str| serde_json::json!({ "address": ip, "port": 3001 });
            json["bootstrapPeers"] = serde_json::json!([point("10.0.0.4")]);
            let public: Vec<_> = public.iter().map(|ip| point(ip)).collect();
            json["publicRoots"] =
                serde_json::json!([{ "accessPoints": public, "advertise": false }]);
            serde_json::from_value(json).unwrap()
        };
        let all = ["10.0.0.1", "10.0.0.2", "10.0.0.3", "10.0.0.4", "10.0.0.5"];
        let pm = RwLock::new(NodePeerManager::new(PeerManagerConfig::default()));
        let roots = TopologyRoots::new(with(&all, &["10.0.0.5"]));
        roots.publish(&pm).await;
        let establish = || async {
            let mut pm = pm.write().await;
            for ip in all {
                let addr = format!("{ip}:3001").parse().unwrap();
                pm.inner.promote_to_warm(&addr);
            }
        };
        establish().await;
        let none: [&str; 0] = [];
        assert_eq!(closed_by_the_churn(&pm).await, none, "all are local roots");

        roots
            .reconfigure(&pm, with(&["10.0.0.1"], &["10.0.0.5"]))
            .await;
        let taken_out = ["10.0.0.2", "10.0.0.3"];
        assert_eq!(closed_by_the_churn(&pm).await, taken_out);
        // Also after the lookup that the node makes every five minutes.
        establish().await;
        roots.publish(&pm).await;
        assert_eq!(closed_by_the_churn(&pm).await, taken_out, "published again");

        establish().await;
        roots
            .reconfigure(
                &pm,
                with(&["10.0.0.1", "10.0.0.2"], &["10.0.0.3", "10.0.0.5"]),
            )
            .await;
        assert_eq!(closed_by_the_churn(&pm).await, none, "back in the topology");
    }

    /// `localRootPeersProvider`: an address applies at once, a name resolved
    /// before keeps its addresses until its next answer, a failed lookup keeps
    /// the last one, and an entry no longer configured goes.
    #[tokio::test]
    async fn a_reload_keeps_resolved_names_and_drops_removed_ones() {
        let pm = RwLock::new(NodePeerManager::new(PeerManagerConfig::default()));
        let dns = Table(HashMap::from([
            ("a.example", "10.0.0.1".parse().unwrap()),
            ("b.example", "10.0.0.2".parse().unwrap()),
        ]));
        let roots = TopologyRoots::new(topology(&["a.example"]));
        roots.resolve(&dns, &pm).await;
        assert_eq!(members(&pm).await, ["10.0.0.1"]);

        roots
            .reconfigure(&pm, topology(&["b.example", "a.example", "10.0.0.9"]))
            .await;
        assert_eq!(members(&pm).await, ["10.0.0.1", "10.0.0.9"]);
        roots.resolve(&dns, &pm).await;
        assert_eq!(members(&pm).await, ["10.0.0.2", "10.0.0.1", "10.0.0.9"]);
        roots.resolve(&Table::default(), &pm).await;
        assert_eq!(members(&pm).await, ["10.0.0.2", "10.0.0.1", "10.0.0.9"]);

        roots.reconfigure(&pm, topology(&["b.example"])).await;
        assert_eq!(members(&pm).await, ["10.0.0.2"]);
        roots.reconfigure(&pm, topology(&["a.example"])).await;
        assert!(members(&pm).await.is_empty(), "a.example starts unresolved");
    }
}
