use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use tracing::{info, warn};

/// Haskell `UseBootstrapPeers`: the topology `bootstrapPeers` field as
/// CONFIGURED (null or absent = `DontUseBootstrapPeers`; any list, the empty
/// list included, = `UseBootstrapPeers`), not the set of addresses it
/// resolved to (cardano-diffusion 1.4.1.0
/// `orphan-instances/Cardano/Network/OrphanInstances.hs` L38-40, L106).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UseBootstrapPeers {
    DontUseBootstrapPeers,
    /// `access_points` is the length of the configured list; only its
    /// emptiness matters (`readAssociationMode`'s `null config`).
    UseBootstrapPeers {
        access_points: usize,
    },
}

/// cardano-node's warning when Genesis mode discards `bootstrapPeers`
/// (cardano-node 11.2.4 `Configuration/TopologyP2P.hs` L124-130
/// `genesisIncompatible`, with its `createMsg` prefix).
pub const GENESIS_INCOMPATIBLE_BOOTSTRAP_PEERS: &str =
    "Cardano.Node.Configuration.Topology.readTopologyFile: Bootstrap peers (field \
     'bootstrapPeers') are not compatible with Genesis syncing mode, \
     reverting to 'DontUseBootstrapPeers'. Big ledger peers will be leveraged for \
     decentralized syncing - it is recommended to provide an up-to-date big ledger peer \
     snapshot file (field 'peerSnapshotFile' in topology configuration) to facilitate this \
     process.";

/// Network topology configuration: cardano-node's P2P format, the only one
/// cardano-node 11.2.4 reads.
///
/// `localRoots` and `publicRoots` are required, though either may be empty
/// (`networkTopologyFromJSON`, ouroboros-network 2.1.1.0
/// `orphan-instances/Ouroboros/Network/OrphanInstances.hs` L206-217). Unknown
/// keys are ignored, so the pre-P2P `Producers` list is not read, and a file
/// that has only that list is refused for its missing `localRoots`.
///
/// - Bootstrap peers (trusted peers for initial sync)
/// - Local root peer groups (with hotValency, warmValency, trustable, behindFirewall)
/// - Public roots (fallback peers before ledger-based discovery)
/// - useLedgerAfterSlot (transition from public roots to ledger peers)
/// - peerSnapshotFile (big ledger peer snapshot for Genesis bootstrap)
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Topology {
    /// Bootstrap peers for initial network discovery (cardano-node 10.x+).
    /// These are trusted peers from founding organizations used only during sync.
    /// Set to null/empty to disable bootstrap peers.
    #[serde(default)]
    pub bootstrap_peers: Option<Vec<AccessPoint>>,

    /// P2P topology format: local root peer groups.
    /// Peers the node should always keep as hot or warm (e.g., your block producer,
    /// peer arrangements with other stake pool operators).
    pub local_roots: Vec<LocalRootGroup>,

    /// Public roots for P2P discovery.
    /// Publicly known nodes (e.g., IOG relays) serving as fallback peers
    /// before the node syncs to the configured slot.
    pub public_roots: Vec<PublicRoot>,

    /// Enable use of ledger for peer discovery after this slot.
    /// Negative values or omission disables ledger peers entirely.
    #[serde(default)]
    pub use_ledger_after_slot: Option<i64>,

    /// Path to big ledger peer snapshot file for Genesis bootstrap.
    #[serde(default)]
    pub peer_snapshot_file: Option<String>,
}

/// A local root peer group with full P2P configuration.
///
/// Each group has access points and controls for how many peers should
/// be kept hot (actively syncing) and warm (connected but not syncing).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalRootGroup {
    /// Peer addresses in this group
    pub access_points: Vec<AccessPoint>,

    /// Whether these peers can be shared via the peer sharing protocol
    #[serde(default, deserialize_with = "null_is_false")]
    pub advertise: bool,

    /// Target number of active (hot) connections in this group.
    /// Deprecated in favor of `hot_valency`.
    #[serde(default = "default_valency")]
    pub valency: u16,

    /// Target number of hot (actively syncing) peers in this group.
    /// Takes precedence over `valency` if both are set.
    #[serde(default)]
    pub hot_valency: Option<u16>,

    /// Target number of warm (connected, not syncing) peers in this group.
    /// Recommended: hotValency + 1 for backup redundancy.
    #[serde(default)]
    pub warm_valency: Option<u16>,

    /// Whether these peers are trusted for sync.
    /// Trustable peers are preferred during initial sync and the node
    /// will disconnect from non-trusted peers when syncing from outdated state.
    #[serde(default, alias = "trust_able", deserialize_with = "null_is_false")]
    pub trustable: bool,

    /// Whether these peers are behind a firewall.
    /// When true, the node will not initiate outbound connections to these
    /// peers and instead wait for inbound connections from them.
    #[serde(default)]
    pub behind_firewall: Option<bool>,

    /// Per-group diffusion mode override.
    /// "InitiatorAndResponder" (default) or "InitiatorOnly".
    #[serde(default)]
    pub diffusion_mode: Option<String>,
}

/// A single peer access point (address + port)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessPoint {
    pub address: String,
    pub port: u16,
}

/// Public root peer configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicRoot {
    pub access_points: Vec<AccessPoint>,
    #[serde(default, deserialize_with = "null_is_false")]
    pub advertise: bool,
}

fn default_valency() -> u16 {
    1
}

/// aeson's `.:? key .!= False`: an absent key (`serde(default)`) and `null` are
/// both `false` (`OrphanInstances.hs` L121, L151 for `advertise`;
/// cardano-diffusion 1.4.1.0 `Cardano/Network/OrphanInstances.hs` L105 for
/// `trustable`).
fn null_is_false<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(d)?.unwrap_or(false))
}

impl LocalRootGroup {
    /// Whether peers in this group are behind a firewall
    pub fn is_behind_firewall(&self) -> bool {
        self.behind_firewall.unwrap_or(false)
    }

    /// Get effective hot valency (prefers hotValency over deprecated valency)
    pub fn effective_hot_valency(&self) -> u16 {
        self.hot_valency.unwrap_or(self.valency)
    }

    /// Get effective warm valency (defaults to hot_valency + 1 if not set)
    pub fn effective_warm_valency(&self) -> u16 {
        self.warm_valency
            .unwrap_or_else(|| self.effective_hot_valency() + 1)
    }
}

/// Detailed peer info extracted from topology for the peer manager
#[derive(Debug, Clone)]
pub struct TopologyPeer {
    pub address: String,
    pub port: u16,
    /// Topology source category for this peer
    pub source: TopologyPeerSource,
    /// Exercised by the `test_detailed_peers` unit test; no production reader.
    /// The HAA reads local-root trust from `LocalRootGroupInfo::trustable`
    /// and the bootstrap set from `source == Bootstrap`.
    #[allow(dead_code)]
    pub trustable: bool,
    /// Whether PeerSharing may give this peer to others. Read for the public
    /// roots; those of the local roots reach the peer manager by
    /// `NodePeerManager::set_local_root_flags`.
    pub advertise: bool,
    /// Whether this peer is behind a firewall (inbound-only)
    pub _behind_firewall: bool,
}

/// Source category for a topology peer
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopologyPeerSource {
    /// From bootstrapPeers — trusted sync-only peers
    Bootstrap,
    /// From localRoots — always-keep peers
    LocalRoot,
    /// From publicRoots — fallback peers
    PublicRoot,
}

/// How many peers a topology file still has in the pre-P2P list, which is not
/// read. dugite up to v2.8.0 dialled them, under either spelling: cardano-node's
/// `Producers` and the `producers` of dugite's own documentation. cardano-node
/// ignores the key without a word, so this only decides a warning.
fn ignored_producers(content: &str) -> usize {
    let topology: serde_json::Value = serde_json::from_str(content).unwrap_or_default();
    ["Producers", "producers"]
        .iter()
        .filter_map(|key| topology.get(key)?.as_array())
        .map(Vec::len)
        .sum()
}

impl Topology {
    /// Read a topology file as cardano-node 11.2.4 does (`readTopologyFile`,
    /// `Configuration/TopologyP2P.hs` L52-63): a file that cannot be read, does
    /// not parse, or has no trustable peer source is an error. At startup that is
    /// fatal (`readTopologyFileOrError`, L145-151); on SIGHUP the topology in
    /// force stays.
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read topology: {}", path.display()))?;
        let topology: Self = serde_json::from_str(&content).with_context(|| {
            format!(
                "Failed to parse topology (expecting the P2P topology format): {}",
                path.display()
            )
        })?;
        topology
            .validate_trusted_peer_configuration()
            .with_context(|| format!("Invalid topology: {}", path.display()))?;
        let ignored = ignored_producers(&content);
        if ignored > 0 {
            warn!(
                path = %path.display(),
                peers = ignored,
                "The topology has peers in the old `Producers` list, which is not read: \
                 the node does NOT connect to them. Move them to `localRoots`"
            );
        }
        Ok(topology)
    }

    /// cardano-node's `isValidTrustedPeerConfiguration` (cardano-diffusion
    /// 1.4.1.0, `Cardano.Network.Diffusion.Topology`), which `readTopologyFile`
    /// (cardano-node 11.2.4, `TopologyP2P.hs`) applies to every topology it reads:
    /// at startup a failure is fatal, on SIGHUP the reload does not take effect.
    ///
    /// `bootstrapPeers` absent or `null` is `DontUseBootstrapPeers` and valid; a
    /// non-empty list is valid; an EMPTY list (`UseBootstrapPeers []`) is valid
    /// only if some local-root group is `trustable` and has at least one access
    /// point. No other topology is rejected for being empty: empty `localRoots`
    /// and `publicRoots` with no bootstrap peers is a node that runs (and forges)
    /// on its own.
    pub fn validate_trusted_peer_configuration(&self) -> Result<()> {
        let valid = match &self.bootstrap_peers {
            None => true,
            Some(bps) if !bps.is_empty() => true,
            Some(_) => self.has_trustable_local_root(),
        };
        if valid {
            Ok(())
        } else {
            anyhow::bail!(
                "You seem to have not configured any trustable peers. This is important \
                 in order for the node to make progress in bootstrap mode. Make sure you \
                 provide at least one bootstrap peer source."
            )
        }
    }

    /// Get all peer addresses from the topology (flat list for backwards compatibility)
    pub fn all_peers(&self) -> Vec<(String, u16)> {
        let mut peers: Vec<(String, u16)> = Vec::new();

        // Bootstrap peers (cardano-node 10.x+ format)
        if let Some(ref bps) = self.bootstrap_peers {
            for bp in bps {
                peers.push((bp.address.clone(), bp.port));
            }
        }

        for group in &self.local_roots {
            for ap in &group.access_points {
                peers.push((ap.address.clone(), ap.port));
            }
        }

        for root in &self.public_roots {
            for ap in &root.access_points {
                peers.push((ap.address.clone(), ap.port));
            }
        }

        peers
    }

    /// Get detailed peer info with source, trust, and advertise metadata.
    /// This is used by the peer manager to properly categorize peers.
    pub fn detailed_peers(&self) -> Vec<TopologyPeer> {
        let mut peers = Vec::new();

        // Bootstrap peers — always trusted for sync
        if let Some(ref bps) = self.bootstrap_peers {
            for bp in bps {
                peers.push(TopologyPeer {
                    address: bp.address.clone(),
                    port: bp.port,
                    source: TopologyPeerSource::Bootstrap,
                    trustable: true,
                    advertise: false,
                    _behind_firewall: false,
                });
            }
        }

        // Local root groups
        for group in &self.local_roots {
            for ap in &group.access_points {
                peers.push(TopologyPeer {
                    address: ap.address.clone(),
                    port: ap.port,
                    source: TopologyPeerSource::LocalRoot,
                    trustable: group.trustable,
                    advertise: group.advertise,
                    _behind_firewall: group.is_behind_firewall(),
                });
            }
        }

        // Public roots
        for root in &self.public_roots {
            for ap in &root.access_points {
                peers.push(TopologyPeer {
                    address: ap.address.clone(),
                    port: ap.port,
                    source: TopologyPeerSource::PublicRoot,
                    trustable: false,
                    advertise: root.advertise,
                    _behind_firewall: false,
                });
            }
        }

        peers
    }

    /// Haskell `UseBootstrapPeers`: a null or absent `bootstrapPeers` is
    /// `DontUseBootstrapPeers`; any list, the empty list included, is
    /// `UseBootstrapPeers` (cardano-diffusion 1.4.1.0
    /// `orphan-instances/Cardano/Network/OrphanInstances.hs` L38-40, L106).
    pub fn use_bootstrap_peers(&self) -> UseBootstrapPeers {
        match &self.bootstrap_peers {
            None => UseBootstrapPeers::DontUseBootstrapPeers,
            Some(aps) => UseBootstrapPeers::UseBootstrapPeers {
                access_points: aps.len(),
            },
        }
    }

    /// What cardano-node 11.2.4 says about a topology it has read, at the start and at
    /// each SIGHUP (`Configuration/TopologyP2P.hs` `readTopologyFile`): settings that
    /// do not suit a block producer or a Genesis relay, and a `peerSnapshotFile` that
    /// is not used. The warning about `bootstrapPeers` comes after these, see
    /// [`Self::discard_bootstrap_peers_in_genesis`].
    pub(crate) fn log_notices(
        &self,
        genesis_mode: bool,
        block_producer: bool,
        diffusion_mode: crate::config::DiffusionMode,
    ) {
        const PREFIX: &str = "Cardano.Node.Configuration.Topology.readTopologyFile: ";
        let ledger_peers =
            crate::ledger_peers::UseLedgerPeers::from_topology(self.use_ledger_after_slot)
                .is_enabled();
        let snapshot = self.peer_snapshot_file.is_some();
        if block_producer && ledger_peers {
            warn!("{PREFIX}Use of ledger peers is not recommended for BP operation");
        }
        if snapshot && !ledger_peers && block_producer {
            info!(
                "{PREFIX}Ledger peers and peer snapshot, although specified in the \
                 topology file, are disabled in line with recommended BP operation"
            );
        }
        if !genesis_mode && snapshot && !ledger_peers {
            let fix = if block_producer {
                "To turn off this message remove peerSnapshotFile from the topology file."
            } else {
                "To turn off this message enable the use of ledger peers or remove \
                 peerSnapshotFile from the topology file."
            };
            warn!(
                "{PREFIX}Peer snapshot file specified but topology disables ledger \
                 peers - ignoring file. {fix}"
            );
        }
        if genesis_mode && !block_producer {
            if !ledger_peers {
                warn!(
                    "{PREFIX}It is recommended to use ledger peers and peer snapshot file \
                     for relay operations in Genesis mode"
                );
            } else if !snapshot {
                warn!(
                    "{PREFIX}It is recommended to specify an up-to-date ledger peer \
                     snapshot file for relay operations in Genesis mode when the use of \
                     ledger peers is enabled."
                );
            }
        }
        if block_producer {
            self.warn_of_relays_dropped_when_behind(genesis_mode);
            // With the global setting the node does not listen at all, and removing the
            // groups' setting would not help.
            if diffusion_mode == crate::config::DiffusionMode::InitiatorAndResponder {
                self.warn_of_one_way_relays();
            }
        }
    }

    /// The local roots that a node with `bootstrapPeers` does not connect to while its
    /// chain is too old: those of the groups that are not `trustable`, see
    /// `node/bootstrap_peers.rs`. In Genesis mode there are no bootstrap peers.
    fn local_roots_dropped_when_behind(&self, genesis_mode: bool) -> Vec<String> {
        if genesis_mode || self.bootstrap_peers.is_none() {
            return Vec::new();
        }
        self.local_roots
            .iter()
            .filter(|group| !group.trustable)
            .flat_map(|group| &group.access_points)
            .map(|a| format!("{}:{}", a.address, a.port))
            .collect()
    }

    /// Our own warning, cardano-node has none: a block producer can lose its relays by the
    /// rule of cardano-node that `node/bootstrap_peers.rs` follows, and be alone.
    fn warn_of_relays_dropped_when_behind(&self, genesis_mode: bool) {
        let relays = self.local_roots_dropped_when_behind(genesis_mode);
        if !relays.is_empty() {
            warn!(
                local_roots = ?relays,
                "This block producer will not connect to these local roots while its chain is too \
                 old (at a start that has to catch up, and whenever it falls behind): the \
                 topology has bootstrapPeers, and then only those and trustable local roots are \
                 used. If they are your relays, set \"trustable\": true on their group, and \
                 \"bootstrapPeers\": null if the producer is to connect to your relays only"
            );
        }
    }

    /// Whether no local root can fetch blocks over a connection that this node opens: every
    /// group that has peers is `InitiatorOnly`.
    fn all_local_roots_are_one_way(&self) -> bool {
        let mut groups = self
            .local_roots
            .iter()
            .filter(|group| !group.access_points.is_empty())
            .peekable();
        groups.peek().is_some()
            && groups.all(|group| group.diffusion_mode.as_deref() == Some("InitiatorOnly"))
    }

    /// Our own warning, cardano-node has none. The node still listens, and whether its
    /// relays can dial it we cannot know, so this says what it depends on.
    fn warn_of_one_way_relays(&self) {
        if self.all_local_roots_are_one_way() {
            warn!(
                "Every local root group of this block producer has \"diffusionMode\": \
                 \"InitiatorOnly\": relays get its blocks only if they can dial it. If they \
                 cannot, remove the setting"
            );
        }
    }

    /// cardano-node's Genesis-mode treatment of `bootstrapPeers` (cardano-node
    /// 11.2.4 `Configuration/TopologyP2P.hs` `readTopologyFile` L104-108,
    /// L139-140):
    ///
    /// ```text
    /// if isGenesisCompatible ncConsensusMode extraConfig
    ///    then pure topology
    ///    else do traceWith tracer (NetworkConfigUpdateWarning genesisIncompatible)
    ///            pure topology{extraConfig = DontUseBootstrapPeers}
    /// isGenesisCompatible GenesisMode UseBootstrapPeers{} = False
    /// isGenesisCompatible _ _ = True
    /// ```
    ///
    /// In Genesis mode any `bootstrapPeers` list, the empty list included, is
    /// replaced by `DontUseBootstrapPeers`: the bootstrap peers are not dialed,
    /// not trusted and not in the HAA. `readTopologyFile` does this AFTER
    /// `isValidTrustedPeerConfiguration` (L62-63), so an invalid
    /// `bootstrapPeers: []` is still rejected by [`Self::load`] first, and on
    /// the SIGHUP reload too (`Run.hs` L721 reads through the same function).
    ///
    /// Returns whether a `bootstrapPeers` setting was discarded, so the caller
    /// can log cardano-node's warning ([`GENESIS_INCOMPATIBLE_BOOTSTRAP_PEERS`]).
    pub fn discard_bootstrap_peers_in_genesis(&mut self, genesis_mode: bool) -> bool {
        if genesis_mode && self.bootstrap_peers.is_some() {
            self.bootstrap_peers = None;
            true
        } else {
            false
        }
    }

    /// Whether bootstrap peers are configured
    pub fn has_bootstrap_peers(&self) -> bool {
        self.bootstrap_peers
            .as_ref()
            .is_some_and(|bps| !bps.is_empty())
    }

    /// Whether any trustable peers are configured (bootstrap or trustable local roots)
    pub fn has_trustable_peers(&self) -> bool {
        self.has_bootstrap_peers() || self.has_trustable_local_root()
    }

    /// Whether some `trustable` local-root group has an access point:
    /// `anyTrustable` in cardano-node's `isValidTrustedPeerConfiguration`
    /// (cardano-diffusion 1.4.1.0 `Cardano/Network/Diffusion/Topology.hs`
    /// L29-40). A trustable group without access points does not count.
    fn has_trustable_local_root(&self) -> bool {
        self.local_roots
            .iter()
            .any(|g| g.trustable && !g.access_points.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_all_peers() {
        let topo = Topology {
            bootstrap_peers: Some(vec![AccessPoint {
                address: "bootstrap.example.com".to_string(),
                port: 3001,
            }]),
            local_roots: vec![LocalRootGroup {
                access_points: vec![AccessPoint {
                    address: "192.168.1.1".to_string(),
                    port: 3002,
                }],
                advertise: false,
                valency: 1,
                hot_valency: None,
                warm_valency: None,
                trustable: true,
                behind_firewall: None,
                diffusion_mode: None,
            }],
            public_roots: vec![],
            use_ledger_after_slot: None,
            peer_snapshot_file: None,
        };

        let peers = topo.all_peers();
        assert_eq!(peers.len(), 2);
    }

    #[test]
    fn test_detailed_peers() {
        let topo = Topology {
            bootstrap_peers: Some(vec![AccessPoint {
                address: "bootstrap.example.com".to_string(),
                port: 3001,
            }]),
            local_roots: vec![LocalRootGroup {
                access_points: vec![AccessPoint {
                    address: "192.168.1.1".to_string(),
                    port: 3002,
                }],
                advertise: true,
                valency: 1,
                hot_valency: Some(2),
                warm_valency: Some(3),
                trustable: true,
                behind_firewall: Some(true),
                diffusion_mode: Some("InitiatorOnly".to_string()),
            }],
            public_roots: vec![PublicRoot {
                access_points: vec![AccessPoint {
                    address: "public.example.com".to_string(),
                    port: 3001,
                }],
                advertise: false,
            }],
            use_ledger_after_slot: Some(100),
            peer_snapshot_file: None,
        };

        let detailed = topo.detailed_peers();
        assert_eq!(detailed.len(), 3);

        // Bootstrap peer is trusted
        assert_eq!(detailed[0].source, TopologyPeerSource::Bootstrap);
        assert!(detailed[0].trustable);

        // Local root peer
        assert_eq!(detailed[1].source, TopologyPeerSource::LocalRoot);
        assert!(detailed[1].trustable);
        assert!(detailed[1].advertise);
        assert!(detailed[1]._behind_firewall);

        // Public root
        assert_eq!(detailed[2].source, TopologyPeerSource::PublicRoot);
        assert!(!detailed[2].trustable);
    }

    #[test]
    fn test_parse_official_preview_topology() {
        let json = r#"{
            "bootstrapPeers": [
                { "address": "preview-node.play.dev.cardano.org", "port": 3001 }
            ],
            "localRoots": [{ "accessPoints": [], "advertise": false, "trustable": false, "valency": 1 }],
            "publicRoots": [{ "accessPoints": [], "advertise": false }],
            "useLedgerAfterSlot": 102729600
        }"#;
        let topo: Topology = serde_json::from_str(json).unwrap();
        let peers = topo.all_peers();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].0, "preview-node.play.dev.cardano.org");
        assert_eq!(peers[0].1, 3001);
        assert!(topo.has_trustable_peers()); // bootstrap peers are trustable
    }

    #[test]
    fn test_parse_official_mainnet_topology() {
        let json = r#"{
            "bootstrapPeers": [
                { "address": "backbone.cardano.iog.io", "port": 3001 },
                { "address": "backbone.mainnet.cardanofoundation.org", "port": 3001 },
                { "address": "backbone.mainnet.emurgornd.com", "port": 3001 }
            ],
            "localRoots": [{ "accessPoints": [], "advertise": false, "valency": 1 }],
            "publicRoots": [{ "accessPoints": [], "advertise": false }],
            "useLedgerAfterSlot": 177724800
        }"#;
        let topo: Topology = serde_json::from_str(json).unwrap();
        let peers = topo.all_peers();
        assert_eq!(peers.len(), 3);
    }

    #[test]
    fn test_hot_warm_valency() {
        let group = LocalRootGroup {
            access_points: vec![],
            advertise: false,
            valency: 2,
            hot_valency: Some(3),
            warm_valency: Some(5),
            trustable: false,
            behind_firewall: None,
            diffusion_mode: None,
        };
        assert_eq!(group.effective_hot_valency(), 3);
        assert_eq!(group.effective_warm_valency(), 5);

        // Without hot_valency, falls back to valency
        let group2 = LocalRootGroup {
            access_points: vec![],
            advertise: false,
            valency: 2,
            hot_valency: None,
            warm_valency: None,
            trustable: false,
            behind_firewall: None,
            diffusion_mode: None,
        };
        assert_eq!(group2.effective_hot_valency(), 2);
        assert_eq!(group2.effective_warm_valency(), 3); // hot + 1
    }

    #[test]
    fn test_null_bootstrap_peers() {
        let json = r#"{
            "bootstrapPeers": null,
            "localRoots": [],
            "publicRoots": [],
            "useLedgerAfterSlot": 0
        }"#;
        let topo: Topology = serde_json::from_str(json).unwrap();
        assert!(!topo.has_bootstrap_peers());
    }

    #[test]
    fn test_behind_firewall() {
        let group = LocalRootGroup {
            access_points: vec![],
            advertise: false,
            valency: 1,
            hot_valency: None,
            warm_valency: None,
            trustable: false,
            behind_firewall: Some(true),
            diffusion_mode: None,
        };
        assert!(group.is_behind_firewall());

        let group2 = LocalRootGroup {
            behind_firewall: None,
            ..group
        };
        assert!(!group2.is_behind_firewall());
    }

    #[test]
    fn test_peer_snapshot_file() {
        let json = r#"{
            "bootstrapPeers": [],
            "localRoots": [],
            "publicRoots": [],
            "useLedgerAfterSlot": 0,
            "peerSnapshotFile": "peer-snapshot.json"
        }"#;
        let topo: Topology = serde_json::from_str(json).unwrap();
        assert_eq!(
            topo.peer_snapshot_file.as_deref(),
            Some("peer-snapshot.json")
        );
    }

    /// Simulates the SIGHUP reload path (issue #322): write topology to disk,
    /// load it, mutate the on-disk file to add a new peer, reload, and verify
    /// the new peer appears in `all_peers()` / `detailed_peers()`.
    ///
    /// The actual SIGHUP signal hook lives in `node::Node::run` and re-invokes
    /// `Topology::load()` exactly like this test does.  Covering the reload
    /// here exercises the same code path without requiring a full node
    /// instance or a real Unix signal.
    #[test]
    fn test_sighup_reload_picks_up_new_peers() {
        let dir =
            std::env::temp_dir().join(format!("dugite-topology-reload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("topology.json");

        // Initial topology with one local-root peer.
        let v1 = r#"{
            "bootstrapPeers": [],
            "localRoots": [{
                "accessPoints": [{ "address": "10.0.0.1", "port": 3001 }],
                "advertise": false,
                "trustable": true,
                "valency": 1
            }],
            "publicRoots": [],
            "useLedgerAfterSlot": -1
        }"#;
        std::fs::write(&path, v1).unwrap();
        let topo1 = Topology::load(&path).unwrap();
        assert_eq!(topo1.all_peers().len(), 1);
        assert_eq!(topo1.all_peers()[0].0, "10.0.0.1");

        // Mutate file: add a second peer (mimicking an operator edit before SIGHUP).
        let v2 = r#"{
            "bootstrapPeers": [],
            "localRoots": [{
                "accessPoints": [
                    { "address": "10.0.0.1", "port": 3001 },
                    { "address": "10.0.0.2", "port": 3001 }
                ],
                "advertise": false,
                "trustable": true,
                "valency": 1
            }],
            "publicRoots": [],
            "useLedgerAfterSlot": -1
        }"#;
        std::fs::write(&path, v2).unwrap();

        // Reload — this is exactly what the SIGHUP handler in node/mod.rs does.
        let topo2 = Topology::load(&path).unwrap();
        let peers = topo2.all_peers();
        assert_eq!(peers.len(), 2, "reload should pick up the new peer");
        assert!(peers.iter().any(|(a, _)| a == "10.0.0.2"));

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn test_full_topology_with_all_fields() {
        let json = r#"{
            "bootstrapPeers": [
                { "address": "bootstrap.example.com", "port": 3001 }
            ],
            "localRoots": [{
                "accessPoints": [
                    { "address": "192.168.1.1", "port": 3002 }
                ],
                "advertise": true,
                "hotValency": 2,
                "warmValency": 3,
                "trustable": true,
                "behindFirewall": false,
                "diffusionMode": "InitiatorAndResponder"
            }],
            "publicRoots": [{
                "accessPoints": [
                    { "address": "public.example.com", "port": 3001 }
                ],
                "advertise": true
            }],
            "useLedgerAfterSlot": 177724800,
            "peerSnapshotFile": "snapshot.json"
        }"#;
        let topo: Topology = serde_json::from_str(json).unwrap();

        assert!(topo.has_bootstrap_peers());
        assert!(topo.has_trustable_peers());
        assert_eq!(topo.all_peers().len(), 3);

        let detailed = topo.detailed_peers();
        assert_eq!(detailed.len(), 3);

        let local = &topo.local_roots[0];
        assert_eq!(local.effective_hot_valency(), 2);
        assert_eq!(local.effective_warm_valency(), 3);
        assert!(!local.is_behind_firewall());
    }

    /// `Topology::load` of `json` from a file, as the node loads it at startup
    /// and on SIGHUP.
    fn load_json(json: &str) -> Result<Topology> {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("topology.json");
        std::fs::write(&path, json).expect("write");
        Topology::load(&path)
    }

    /// An empty topology is valid (cardano-node 11.2.4 parses it and starts):
    /// `bootstrapPeers` absent or `null` is `DontUseBootstrapPeers`, and
    /// `useLedgerAfterSlot` makes no difference.
    #[test]
    fn an_empty_topology_loads_with_no_peers() {
        for json in [
            r#"{ "localRoots": [], "publicRoots": [] }"#,
            r#"{ "bootstrapPeers": null, "localRoots": [], "publicRoots": [] }"#,
            r#"{ "localRoots": [], "publicRoots": [], "useLedgerAfterSlot": -1 }"#,
            r#"{ "bootstrapPeers": null, "localRoots": [], "publicRoots": [],
                 "useLedgerAfterSlot": 0 }"#,
        ] {
            let topo = load_json(json).unwrap_or_else(|e| panic!("{json}: {e:#}"));
            assert!(topo.detailed_peers().is_empty(), "{json}");
            assert!(topo.bootstrap_peers.is_none(), "{json}");
        }
    }

    /// cardano-node refuses to start without its topology file
    /// (`handleIOExceptionsLiftWith handler $ BS.readFile`, `TopologyP2P.hs` L58).
    /// dugite used to run on mainnet's bootstrap peers instead, whatever the
    /// network.
    #[test]
    fn a_missing_topology_file_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("topology.json");
        let err = Topology::load(&path).expect_err("no such file");
        assert!(
            format!("{err:#}").contains("Failed to read topology"),
            "{err:#}"
        );
    }

    /// `localRoots` and `publicRoots` are `.:` in `networkTopologyFromJSON`
    /// (`OrphanInstances.hs` L213-214): absent and `null` are both errors. So is
    /// a file in the pre-P2P format, which has neither; next to both keys a
    /// `Producers` list is an unknown key, and ignored.
    #[test]
    fn a_topology_without_both_root_lists_is_refused() {
        for (json, key) in [
            ("{}", "localRoots"),
            (r#"{ "publicRoots": [] }"#, "localRoots"),
            (r#"{ "localRoots": [] }"#, "publicRoots"),
            (r#"{ "localRoots": null, "publicRoots": [] }"#, "null"),
            (r#"{ "localRoots": [], "publicRoots": null }"#, "null"),
            (
                r#"{ "Producers": [{ "addr": "10.0.0.1", "port": 3001, "valency": 1 }] }"#,
                "localRoots",
            ),
            (
                r#"{ "producers": [{ "addr": "10.0.0.1", "port": 3001, "valency": 1 }] }"#,
                "localRoots",
            ),
        ] {
            let err = load_json(json).expect_err(json);
            assert!(format!("{err:#}").contains(key), "{json}: {err:#}");
        }
        let topo = load_json(
            r#"{ "Producers": [{ "addr": "10.0.0.1", "port": 3001, "valency": 1 }],
                 "localRoots": [], "publicRoots": [] }"#,
        )
        .expect("an unknown key is ignored");
        assert!(topo.all_peers().is_empty());
        assert!(topo.detailed_peers().is_empty());
    }

    /// The warning counts the peers that are not dialled, in both spellings, and
    /// stays silent without any. A value that is no list is still no error.
    #[test]
    fn peers_left_in_the_old_producers_list_are_counted() {
        let peer = r#"{ "addr": "10.0.0.1", "port": 3001, "valency": 1 }"#;
        for (extra, count) in [
            (String::new(), 0),
            (r#", "Producers": []"#.to_owned(), 0),
            (r#", "producers": null"#.to_owned(), 0),
            (r#", "producers": "none""#.to_owned(), 0),
            (format!(r#", "Producers": [{peer}]"#), 1),
            (format!(r#", "producers": [{peer}, {peer}]"#), 2),
            (
                format!(r#", "Producers": [{peer}], "producers": [{peer}]"#),
                2,
            ),
        ] {
            let json = format!(r#"{{ "localRoots": [], "publicRoots": []{extra} }}"#);
            assert_eq!(ignored_producers(&json), count, "{json}");
            let topo = load_json(&json).unwrap_or_else(|e| panic!("{json}: {e:#}"));
            assert!(topo.all_peers().is_empty(), "{json}");
        }
    }

    /// `.:? "advertise" .!= DoNotAdvertisePeer` and
    /// `.:? "trustable" .!= IsNotTrustable`: `null` reads as absent.
    #[test]
    fn a_null_advertise_or_trustable_is_false() {
        let topo = load_json(
            r#"{ "localRoots": [{ "accessPoints": [{ "address": "10.0.0.1", "port": 3001 }],
                                  "advertise": null, "trustable": null, "valency": 1 }],
                 "publicRoots": [{ "accessPoints": [], "advertise": null }] }"#,
        )
        .expect("null flags parse");
        assert!(!topo.local_roots[0].advertise);
        assert!(!topo.local_roots[0].trustable);
        assert!(!topo.public_roots[0].advertise);
    }

    /// A trustable group counts only with an access point, as in
    /// `isValidTrustedPeerConfiguration`.
    #[test]
    fn a_trustable_group_without_access_points_is_no_trustable_peer() {
        let with = |access_points: &str| {
            load_json(&format!(
                r#"{{ "publicRoots": [],
                     "localRoots": [{{ "accessPoints": {access_points}, "valency": 1,
                                      "trustable": true }}] }}"#
            ))
            .expect("valid")
            .has_trustable_peers()
        };
        assert!(!with("[]"));
        assert!(with(r#"[{ "address": "10.0.0.1", "port": 3001 }]"#));
    }

    /// `bootstrapPeers: []` (`UseBootstrapPeers []`) with no trustable local-root
    /// group that has an access point: cardano-node refuses the topology
    /// (`isValidTrustedPeerConfiguration`).
    #[test]
    fn empty_bootstrap_peers_without_a_trustable_local_root_is_rejected() {
        for json in [
            r#"{ "bootstrapPeers": [], "localRoots": [], "publicRoots": [] }"#,
            r#"{ "bootstrapPeers": [], "publicRoots": [],
                 "localRoots": [{ "accessPoints": [{ "address": "10.0.0.1", "port": 3001 }],
                                  "valency": 1 }] }"#,
            r#"{ "bootstrapPeers": [], "publicRoots": [],
                 "localRoots": [{ "accessPoints": [{ "address": "10.0.0.1", "port": 3001 }],
                                  "valency": 1, "trustable": false }] }"#,
            r#"{ "bootstrapPeers": [], "publicRoots": [],
                 "localRoots": [{ "accessPoints": [], "valency": 1, "trustable": true }] }"#,
            r#"{ "bootstrapPeers": [],
                 "publicRoots": [{ "accessPoints": [{ "address": "10.0.0.9", "port": 3001 }] }],
                 "localRoots": [] }"#,
        ] {
            let err = load_json(json).expect_err(json);
            assert!(
                format!("{err:#}").contains("You seem to have not configured any trustable peers"),
                "{json}: {err:#}"
            );
        }
    }

    /// `bootstrapPeers: []` with a trustable local root that has an access point,
    /// or a non-empty `bootstrapPeers`, is valid.
    #[test]
    fn empty_bootstrap_peers_with_a_trustable_local_root_is_accepted() {
        for json in [
            r#"{ "bootstrapPeers": [], "publicRoots": [],
                 "localRoots": [
                    { "accessPoints": [], "valency": 1, "trustable": true },
                    { "accessPoints": [{ "address": "10.0.0.1", "port": 3001 }],
                      "valency": 1, "trustable": true }] }"#,
            r#"{ "bootstrapPeers": [{ "address": "10.0.0.2", "port": 3001 }],
                 "localRoots": [], "publicRoots": [] }"#,
        ] {
            load_json(json).unwrap_or_else(|e| panic!("{json}: {e:#}"));
        }
    }

    /// cardano-node's `readTopologyFile` Genesis revert
    /// (`isGenesisCompatible GenesisMode UseBootstrapPeers{} = False`): in
    /// Genesis mode any `bootstrapPeers` list, the empty one included, becomes
    /// `DontUseBootstrapPeers` and is no longer a peer; in Praos mode, and with
    /// no list, nothing changes. Validation runs first: an invalid empty list
    /// is still rejected by `load`.
    #[test]
    fn genesis_mode_discards_any_bootstrap_peers_list() {
        let with = |list: &str| {
            load_json(&format!(
                r#"{{ "bootstrapPeers": {list}, "publicRoots": [],
                     "localRoots": [{{ "accessPoints": [{{ "address": "10.0.0.1", "port": 3001 }}],
                                      "valency": 1, "trustable": true }}] }}"#
            ))
            .unwrap()
        };
        for list in [r#"[{ "address": "10.0.0.2", "port": 3001 }]"#, "[]"] {
            let mut genesis = with(list);
            assert!(genesis.discard_bootstrap_peers_in_genesis(true), "{list}");
            assert_eq!(
                genesis.use_bootstrap_peers(),
                UseBootstrapPeers::DontUseBootstrapPeers
            );
            assert!(genesis
                .detailed_peers()
                .iter()
                .all(|p| p.source != TopologyPeerSource::Bootstrap));

            let mut praos = with(list);
            assert!(!praos.discard_bootstrap_peers_in_genesis(false), "{list}");
            assert_eq!(
                praos.use_bootstrap_peers(),
                with(list).use_bootstrap_peers()
            );
        }
        let mut none = with("null");
        assert!(!none.discard_bootstrap_peers_in_genesis(true));
        assert_eq!(
            none.use_bootstrap_peers(),
            UseBootstrapPeers::DontUseBootstrapPeers
        );

        // Validated before the revert: an empty list with no trustable local
        // root is rejected in either mode.
        assert!(
            load_json(r#"{ "bootstrapPeers": [], "localRoots": [], "publicRoots": [] }"#).is_err()
        );
    }

    /// `bootstrapPeers` → Haskell `UseBootstrapPeers`: null or absent is
    /// `DontUseBootstrapPeers`; a list, even an empty one, is
    /// `UseBootstrapPeers` with that many access points.
    #[test]
    fn use_bootstrap_peers_follows_haskell_parsing() {
        let parse = |field: &str| -> UseBootstrapPeers {
            let json = format!(r#"{{"localRoots": [], "publicRoots": []{field}}}"#);
            serde_json::from_str::<Topology>(&json)
                .unwrap()
                .use_bootstrap_peers()
        };
        assert_eq!(parse(""), UseBootstrapPeers::DontUseBootstrapPeers);
        assert_eq!(
            parse(r#", "bootstrapPeers": null"#),
            UseBootstrapPeers::DontUseBootstrapPeers
        );
        assert_eq!(
            parse(r#", "bootstrapPeers": []"#),
            UseBootstrapPeers::UseBootstrapPeers { access_points: 0 }
        );
        assert_eq!(
            parse(
                r#", "bootstrapPeers": [{"address": "backbone.cardano.iog.io", "port": 3001},
                                         {"address": "backbone.mainnet.emurgornd.com", "port": 3001}]"#
            ),
            UseBootstrapPeers::UseBootstrapPeers { access_points: 2 }
        );
    }
}
