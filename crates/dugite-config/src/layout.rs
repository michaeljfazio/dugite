//! Where a parameter lives in the file.
//!
//! The editor knows each parameter by the name dugite's flat configuration
//! gives it (the schema's `key`). The configs cardano-node 11.2 publishes, and
//! the ones shipped in `config/<network>/`, are a `cardano-config` envelope:
//!
//! ```json
//! { "Version": 2, "MinNodeVersion": "11.2.0",
//!   "Configuration": { "Protocol": {…}, "Network": {…}, "MetricsPort": 12800 } }
//! ```
//!
//! There a parameter sits in the section that owns it, some under another name.
//! This is the editor's side of `dugite-node`'s `config_envelope`, which is what
//! reads the file; `the_node_reads_every_parameter_where_the_editor_writes_it`
//! (in `config.rs`) holds the two together.

use anyhow::{bail, Result};
use serde_json::{Map, Value};

use crate::document::Document;

/// The newest envelope version the node reads (`config_envelope.rs`
/// `CURRENT_FORMAT_VERSION`).
const NEWEST_VERSION: f64 = 2.0;

/// The envelope's own keys, which are not parameters.
const ANNOTATIONS: &[&str] = &["$schema", "Version", "MinNodeVersion", "Configuration"];

/// The sections, each with the parameters dugite reads from it. `Storage` is
/// not split up: the schema has it as one parameter with sub-fields.
const SECTIONS: &[(&str, &[&str])] = &[
    (
        "Protocol",
        &[
            "ByronGenesisFile",
            "ByronGenesisHash",
            "ShelleyGenesisFile",
            "ShelleyGenesisHash",
            "AlonzoGenesisFile",
            "AlonzoGenesisHash",
            "ConwayGenesisFile",
            "ConwayGenesisHash",
            "CheckpointsFile",
            "CheckpointsFileHash",
            "RequiresNetworkMagic",
        ],
    ),
    ("Consensus", &["ConsensusMode", "LowLevelGenesisOptions"]),
    (
        "Network",
        &[
            "TargetNumberOfActivePeers",
            "TargetNumberOfEstablishedPeers",
            "TargetNumberOfKnownPeers",
            "TargetNumberOfRootPeers",
            "TargetNumberOfActiveBigLedgerPeers",
            "TargetNumberOfEstablishedBigLedgerPeers",
            "TargetNumberOfKnownBigLedgerPeers",
            "SyncTargetNumberOfActivePeers",
            "SyncTargetNumberOfEstablishedPeers",
            "SyncTargetNumberOfKnownPeers",
            "SyncTargetNumberOfRootPeers",
            "SyncTargetNumberOfActiveBigLedgerPeers",
            "SyncTargetNumberOfEstablishedBigLedgerPeers",
            "SyncTargetNumberOfKnownBigLedgerPeers",
            "MinBigLedgerPeersForTrustedState",
            "DiffusionMode",
            "PeerSharing",
            "ProtocolIdleTimeout",
            "TimeWaitTimeout",
            "EgressPollInterval",
            "ChainSyncIdleTimeout",
            "AcceptedConnectionsLimit",
        ],
    ),
    (
        "Mempool",
        &[
            "MempoolTimeoutSoft",
            "MempoolTimeoutHard",
            "MempoolTimeoutCapacity",
        ],
    ),
    (
        "Testing",
        &[
            "ExperimentalHardForksEnabled",
            "DijkstraGenesisFile",
            "DijkstraGenesisHash",
        ],
    ),
    ("LocalConnections", &[]),
];

/// Parameters an envelope has no place for: the node takes the network from the
/// genesis files, and `Protocol` and `Network` are sections.
const FLAT_ONLY: &[&str] = &["Network", "NetworkMagic", "Protocol"];

/// `AcceptedConnectionsLimit`'s sub-keys, flat and enveloped.
const ACCEPTED_CONNECTIONS_LIMIT: &[(&str, &str)] = &[
    ("hardLimit", "HardLimit"),
    ("softLimit", "SoftLimit"),
    ("delay", "Delay"),
];

/// The two forms the node reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Every parameter at the top level.
    Flat,
    /// A `cardano-config` envelope.
    Envelope,
}

fn path(steps: &[&str]) -> Vec<String> {
    steps.iter().map(|s| s.to_string()).collect()
}

/// The section `key` names, under its current or its old (`…Config`) name.
fn section(key: &str) -> Option<&'static (&'static str, &'static [&'static str])> {
    let name = key.strip_suffix("Config").unwrap_or(key);
    SECTIONS.iter().find(|(s, _)| *s == name)
}

fn owner(key: &str) -> Option<&'static str> {
    SECTIONS
        .iter()
        .find(|(_, keys)| keys.contains(&key))
        .map(|(s, _)| *s)
}

impl Layout {
    /// The node's own test for an envelope: a top-level `Configuration` key.
    pub fn of(doc: &Document) -> Result<Self> {
        if !doc.keys(&[]).iter().any(|k| k == "Configuration") {
            return Ok(Self::Flat);
        }
        let version = doc.get(&path(&["Version"]));
        if let Some(v) = version.filter(|v| v.as_f64().is_none_or(|v| v > NEWEST_VERSION)) {
            bail!(
                "unsupported configuration version {v}: this editor and dugite-node read \
                 cardano-config format versions up to {NEWEST_VERSION}"
            );
        }
        Ok(Self::Envelope)
    }

    /// The editor's name for a parameter the file calls `key`.
    pub fn parameter(self, key: &str) -> &str {
        match key.strip_prefix("Deadline") {
            Some(flat) if self == Self::Envelope && owner(flat).is_some() => flat,
            _ => key,
        }
    }

    /// Whether a file of this form can state the parameter.
    pub fn has(self, key: &str) -> bool {
        self == Self::Flat || !FLAT_ONLY.contains(&key)
    }

    /// Every parameter in the file with its place, in file order. Of a section's
    /// members, those the node does not read there are named `Section.Member`.
    pub fn parameters(self, doc: &Document) -> Result<Vec<(String, Vec<String>)>> {
        if self == Self::Flat {
            let keys = doc.keys(&[]).into_iter();
            return Ok(keys.map(|k| (k.clone(), vec![k])).collect());
        }
        // cardano-config also takes what sits beside `Configuration`.
        let beside = doc.keys(&[]).into_iter().map(|k| vec![k]);
        let inside = doc.keys(&path(&["Configuration"])).into_iter();
        let mut found: Vec<(String, Vec<String>)> = Vec::new();
        for place in beside
            .filter(|p| !ANNOTATIONS.contains(&p[0].as_str()))
            .chain(inside.map(|k| vec!["Configuration".to_string(), k]))
        {
            let key = place.last().expect("not empty");
            match (section(key), doc.get(&place)) {
                (Some((name, owned)), Some(Value::Object(_))) => {
                    for member in doc.keys(&place) {
                        let flat = self.parameter(&member);
                        let name = if owned.contains(&flat) {
                            flat.to_string()
                        } else {
                            format!("{name}.{member}")
                        };
                        let mut at = place.clone();
                        at.push(member);
                        found.push((name, at));
                    }
                }
                _ if key == "StorageConfig" => found.push(("Storage".to_string(), place)),
                _ => found.push((self.parameter(key).to_string(), place)),
            }
        }
        for (i, (key, place)) in found.iter().enumerate() {
            if let Some((_, first)) = found[..i].iter().find(|(k, _)| k == key) {
                bail!(
                    "'{key}' is given twice, at {} and at {}; remove one of them",
                    first.join("."),
                    place.join(".")
                );
            }
        }
        Ok(found)
    }

    /// Where to add a parameter the file does not have.
    pub fn place(self, doc: &Document, key: &str) -> Result<Vec<String>> {
        if self == Self::Flat {
            return Ok(path(&[key]));
        }
        if !self.has(key) {
            bail!(
                "'{key}' has no place in a cardano-config envelope: the network is the one \
                 the genesis files describe"
            );
        }
        let Some(section) = owner(key) else {
            return Ok(path(&["Configuration", key]));
        };
        let old = format!("{section}Config");
        let present = doc.keys(&path(&["Configuration"]));
        let section = if present.contains(&old) {
            &old
        } else {
            section
        };
        let renamed = format!("Deadline{key}");
        let name = if key.starts_with("TargetNumberOf") {
            &renamed
        } else {
            key
        };
        Ok(path(&["Configuration", section, name]))
    }

    /// A value read from the file, under the editor's names.
    pub fn read(self, key: &str, value: Value) -> Value {
        self.rename(key, value, |k| {
            let mut names = ACCEPTED_CONNECTIONS_LIMIT.iter();
            names.find(|(_, new)| *new == k).map(|(flat, _)| *flat)
        })
    }

    /// A value to write, under the names the file uses (`current` is what it has).
    pub fn write(self, key: &str, value: Value, current: Option<&Value>) -> Value {
        self.rename(key, value, |k| {
            let mut names = ACCEPTED_CONNECTIONS_LIMIT.iter();
            names
                .find(|(flat, _)| *flat == k && current.is_none_or(|c| c.get(*flat).is_none()))
                .map(|(_, new)| *new)
        })
    }

    fn rename(self, key: &str, value: Value, name: impl Fn(&str) -> Option<&'static str>) -> Value {
        match value {
            Value::Object(o) if self == Self::Envelope && key == "AcceptedConnectionsLimit" => {
                let renamed = o.into_iter().map(|(k, v)| match name(&k) {
                    Some(new) => (new.to_string(), v),
                    None => (k, v),
                });
                Value::Object(renamed.collect::<Map<_, _>>())
            }
            other => other,
        }
    }
}
