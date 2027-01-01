//! Where a parameter lives in the file.
//!
//! The editor knows each parameter by the name dugite's flat configuration
//! gives it (the schema's `key`). The configs cardano-node publishes, and
//! the ones shipped in `config/<network>/`, are a `cardano-config` envelope:
//!
//! ```json
//! { "Version": 5, "MinNodeVersion": "12.0.0",
//!   "Configuration": { "Protocol": {…}, "Network": {…}, "MetricsPort": 12800 } }
//! ```
//!
//! There a parameter sits in the section that owns it, some under another name.
//! This is the editor's side of `dugite-node`'s `config_envelope`, which is what
//! reads the file; `the_node_reads_every_parameter_where_the_editor_writes_it`
//! (in `config.rs`) holds the two together.

use anyhow::{bail, Result};
use serde_json::{Map, Value};

use dugite_node::config_envelope::CURRENT_FORMAT_VERSION;

use crate::document::Document;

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
            "DijkstraGenesisFile",
            "DijkstraGenesisHash",
            "CheckpointsFile",
            "CheckpointsFileHash",
            "RequiresNetworkMagic",
        ],
    ),
    (
        "Consensus",
        &["ConsensusMode", "LowLevelGenesisOptions", "PreparedForging"],
    ),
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
    ("Testing", &["ExperimentalHardForksEnabled"]),
    ("LocalConnections", &[]),
];

/// Protocol parameters that formats 2 to 4 have under `Testing`. The node reads them
/// there too, unless `Protocol` states one of them (`move_dijkstra_genesis`).
const ONCE_IN_TESTING: &[&str] = &["DijkstraGenesisFile", "DijkstraGenesisHash"];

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

/// The places a section can have, the one to add to first: inside
/// `Configuration` or beside it, under its current or its old name.
///
/// The node merges what sits beside `Configuration` into it, and drops an old
/// name whose current name is there too, at either level (`config_envelope.rs`
/// `reshape`). So a file with both has values the node ignores, and is refused.
/// `Protocol` with a string is the flat parameter, which the node drops first.
fn section_places(doc: &Document, section: &str) -> Result<Vec<Vec<String>>> {
    let old = format!("{section}Config");
    let mut found: Vec<Vec<String>> = Vec::new();
    for name in [section, &old] {
        for place in [path(&["Configuration", name]), path(&[name])] {
            let there = match doc.get(&place) {
                Some(Value::Object(_)) => true,
                Some(_) => section != "Protocol" || name == old,
                None => false,
            };
            if there {
                found.push(place);
            }
        }
    }
    let named = |name: &str| found.iter().find(|p| p.last().is_some_and(|k| k == name));
    if let (Some(current), Some(old)) = (named(section), named(&old)) {
        bail!(
            "the section '{section}' is given twice, at {} and under its old name at {}, which \
             dugite-node ignores; move what it should read to the first and remove the second",
            current.join("."),
            old.join(".")
        );
    }
    Ok(found)
}

impl Layout {
    /// The node's own test for an envelope: a top-level `Configuration` key.
    pub fn of(doc: &Document) -> Result<Self> {
        if !doc.keys(&[]).iter().any(|k| k == "Configuration") {
            return Ok(Self::Flat);
        }
        let version = doc.get(&path(&["Version"]));
        if let Some(v) =
            version.filter(|v| v.as_f64().is_none_or(|v| v > CURRENT_FORMAT_VERSION as f64))
        {
            bail!(
                "unsupported configuration version {v}: this editor and dugite-node read \
                 cardano-config format versions up to {CURRENT_FORMAT_VERSION}"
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
        for (name, _) in SECTIONS {
            section_places(doc, name)?;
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
                        let older = *name == "Testing" && ONCE_IN_TESTING.contains(&flat);
                        let name = if older || owned.contains(&flat) {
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
        // Beside its partner, or the node would drop the one under `Testing`.
        if ONCE_IN_TESTING.contains(&key) {
            for mut place in section_places(doc, "Testing")? {
                let members = doc.keys(&place);
                if members
                    .iter()
                    .any(|m| ONCE_IN_TESTING.contains(&m.as_str()))
                {
                    place.push(key.to_string());
                    return Ok(place);
                }
            }
        }
        let mut places = section_places(doc, section)?.into_iter();
        let mut place = places
            .next()
            .unwrap_or_else(|| path(&["Configuration", section]));
        let renamed = format!("Deadline{key}");
        let name = if key.starts_with("TargetNumberOf") {
            &renamed
        } else {
            key
        };
        place.push(name.to_string());
        Ok(place)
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

#[cfg(test)]
mod tests {
    use super::SECTIONS;
    use crate::schema::KNOWN_PARAMS;

    /// The editor shows the consensus parameters under the name of their section in the file.
    #[test]
    fn the_consensus_parameters_have_one_section() {
        let (name, keys) = SECTIONS.iter().find(|(s, _)| *s == "Consensus").unwrap();
        for key in *keys {
            let def = KNOWN_PARAMS.iter().find(|def| def.key == *key);
            assert_eq!(def.expect(key).section, *name, "{key}");
        }
        let shown = KNOWN_PARAMS.iter().filter(|def| def.section == *name);
        assert_eq!(shown.count(), keys.len());
    }
}
