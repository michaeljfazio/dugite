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

use dugite_network::peer::discovery::{resolve_with_srv, DnsResolver};
use tokio::sync::RwLock;
use tracing::{info, warn};

use super::networking::{LocalRootGroupInfo, NodePeerManager};
use super::{local_root_group_info, registers_as_bootstrap_peer};
use crate::topology::Topology;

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
}

impl State {
    fn addrs(&self, address: &str, port: u16) -> Vec<SocketAddr> {
        match address.parse::<IpAddr>() {
            Ok(ip) => vec![SocketAddr::new(ip, port)],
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
                if !addrs.is_empty() {
                    state.resolved.insert((address, port), addrs);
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
        let state = self.read();
        for peer in state.topology.detailed_peers() {
            for addr in state.addrs(&peer.address, peer.port) {
                pm.add_config_peer(addr);
                // After `add_config_peer`, so that the peer table has it.
                if registers_as_bootstrap_peer(&peer) {
                    pm.add_bootstrap_peer(addr);
                }
            }
        }
        pm.set_local_root_flags(&state.topology.local_roots);
        for ((host, port), addrs) in &state.resolved {
            if !addrs.is_empty() {
                pm.local_root_resolved(host, *port, addrs);
            }
        }
        if pm.set_local_root_groups(state.groups()) {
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
