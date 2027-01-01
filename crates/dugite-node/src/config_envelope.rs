//! The `cardano-config` versioned envelope (cardano-node 12.0.x).
//!
//! cardano-node reads its configuration through the `cardano-config`
//! library, whose published network configs are an **envelope**:
//!
//! ```json
//! { "$schema": "…", "Version": 5, "MinNodeVersion": "12.0.0",
//!   "Configuration": { "Consensus": {…}, "Protocol": {…}, "Storage": {…}, … } }
//! ```
//!
//! cardano-node 12.0.1 still reads the flat, pre-`cardano-config` form too. It
//! picks the dialect from the file itself: a top-level object with a
//! `Configuration` key is an envelope, read by `cardano-config` alone; anything
//! else is the legacy flat form, read by the node's own POM parser
//! (cardano-node 12.0.1 `cardano-node/src/Cardano/Node/Configuration/
//! CardanoConfigResolve.hs` L145-149 `classifyConfigurationFile`, L113-122
//! `buildNodeConfiguration`). [`is_envelope`] is that classifier.
//!
//! This module turns an envelope into the flat document
//! [`crate::config::NodeConfig`] deserialises, following the `cardano-config`
//! cardano-node 12.0.1 is built with. Files of format 1 to 4 are read as it reads
//! them, by migrating them in memory. Every refusal here is one `cardano-config`
//! makes while parsing the file; see each function.
//!
//! What it does NOT do:
//! - It reads no genesis file. `cardano-config` reads and hash-checks the
//!   era geneses while parsing (`File.hs` L340-354); dugite does the same in
//!   `NodeConfig::validate` (existence + hash) and `Node::new` (decode), both of
//!   which run before the node starts.
//! - Of the `HermodTracing` section it reads the root namespace of `TraceOptions`
//!   only, for the host of the `PrometheusSimple` backend.
//! - It does not read the `LocalConnections` section, nor
//!   `Storage.LedgerDB`: dugite has no equivalent of them, exactly as it ignores
//!   the same keys in the flat form. Of the `Mempool` section it reads the three
//!   timeouts only (`MempoolTimeoutSoft`, `MempoolTimeoutHard`,
//!   `MempoolTimeoutCapacity`); the capacity override is the command-line
//!   `--mempool-max-bytes`.

use anyhow::{bail, Result};
use serde_json::{json, Map, Value};

/// The newest configuration format version the `cardano-config` of cardano-node
/// 12.0.1 reads.
///
/// `cardano-config` `Schema.hs` L360-361 `currentFormatVersion = 5`; it reads
/// every version up to and including it (L356-359) by migrating older ones.
pub const CURRENT_FORMAT_VERSION: i64 = 5;

/// The keys of the envelope itself, not of the configuration body.
/// `cardano-config` `Migrate.hs` L625-626 `envelopeAnnotations`.
const ENVELOPE_ANNOTATIONS: &[&str] = &["$schema", "Version", "MinNodeVersion", "Configuration"];

/// Each component section and the property names it owns. `cardano-config`
/// generates these from its codecs (`Schema.hs` L80-92 `rawComponentSchemas`,
/// L344-346 `componentPropertyNames`); this is the `properties` of each section
/// of `schemas/config.schema.json` at the pinned revision. Migration uses it to
/// move a flat key into the section that owns it.
const SECTIONS: &[(&str, &[&str])] = &[
    ("Storage", &["DatabasePath", "LedgerDB"]),
    (
        "Consensus",
        &["ConsensusMode", "LowLevelGenesisOptions", "PreparedForging"],
    ),
    (
        "Protocol",
        &[
            "AlonzoGenesisFile",
            "AlonzoGenesisHash",
            "ByronGenesisFile",
            "ByronGenesisHash",
            "CheckpointsFile",
            "CheckpointsFileHash",
            "ConwayGenesisFile",
            "ConwayGenesisHash",
            "DijkstraGenesisFile",
            "DijkstraGenesisHash",
            "RequiresNetworkMagic",
            "ShelleyGenesisFile",
            "ShelleyGenesisHash",
            "StartAsNonProducingNode",
        ],
    ),
    (
        "Network",
        &[
            "AcceptedConnectionsLimit",
            "ChainSyncIdleTimeout",
            "DeadlineTargetNumberOfActiveBigLedgerPeers",
            "DeadlineTargetNumberOfActivePeers",
            "DeadlineTargetNumberOfEstablishedBigLedgerPeers",
            "DeadlineTargetNumberOfEstablishedPeers",
            "DeadlineTargetNumberOfKnownBigLedgerPeers",
            "DeadlineTargetNumberOfKnownPeers",
            "DeadlineTargetNumberOfRootPeers",
            "DiffusionMode",
            "EgressPollInterval",
            "ExperimentalProtocolsEnabled",
            "MaxConcurrencyBulkSync",
            "MaxConcurrencyDeadline",
            "MinBigLedgerPeersForTrustedState",
            "PeerSharing",
            "ProtocolIdleTimeout",
            "ResponderCoreAffinityPolicy",
            "SyncTargetNumberOfActiveBigLedgerPeers",
            "SyncTargetNumberOfActivePeers",
            "SyncTargetNumberOfEstablishedBigLedgerPeers",
            "SyncTargetNumberOfEstablishedPeers",
            "SyncTargetNumberOfKnownBigLedgerPeers",
            "SyncTargetNumberOfKnownPeers",
            "SyncTargetNumberOfRootPeers",
            "TimeWaitTimeout",
            "TxSubmissionInitDelay",
            "TxSubmissionLogic",
        ],
    ),
    (
        "LocalConnections",
        &[
            "EnableGrpc",
            "GrpcListenAddress",
            "GrpcListenPort",
            "GrpcSocketPath",
            "GrpcTlsCertificateFile",
            "GrpcTlsChainCertificateFiles",
            "GrpcTlsPrivateKeyFile",
            "SocketPath",
        ],
    ),
    (
        "Mempool",
        &[
            "CapacityBytesOverride",
            "MempoolTimeoutCapacity",
            "MempoolTimeoutHard",
            "MempoolTimeoutSoft",
        ],
    ),
    ("Peras", &["PerasEnabled"]),
    ("Leios", &["AnnouncementAgeLimits"]),
    (
        "Testing",
        &[
            "ExperimentalHardForksEnabled",
            "TestAllegraHardForkAtEpoch",
            "TestAllegraHardForkAtVersion",
            "TestAlonzoHardForkAtEpoch",
            "TestAlonzoHardForkAtVersion",
            "TestBabbageHardForkAtEpoch",
            "TestBabbageHardForkAtVersion",
            "TestConwayHardForkAtEpoch",
            "TestConwayHardForkAtVersion",
            "TestDijkstraHardForkAtEpoch",
            "TestDijkstraHardForkAtVersion",
            "TestMaryHardForkAtEpoch",
            "TestMaryHardForkAtVersion",
            "TestShelleyHardForkAtEpoch",
            "TestShelleyHardForkAtVersion",
        ],
    ),
];

/// The sections that lost their `Config` suffix, `(old, new)`.
/// `cardano-config` `Migrate.hs` L631-640 `sectionRenames`.
const SECTION_RENAMES: &[(&str, &str)] = &[
    ("ConsensusConfig", "Consensus"),
    ("LocalConnectionsConfig", "LocalConnections"),
    ("MempoolConfig", "Mempool"),
    ("NetworkConfig", "Network"),
    ("ProtocolConfig", "Protocol"),
    ("StorageConfig", "Storage"),
    ("TestingConfig", "Testing"),
];

/// Field renames, `(old, new)`, applied at any depth.
/// `cardano-config` `Migrate.hs` L138-168 `renamedFields`.
const RENAMED_FIELDS: &[(&str, &str)] = &[
    ("EnableRpc", "EnableGrpc"),
    ("RpcSocketPath", "GrpcSocketPath"),
    ("RpcListenAddress", "GrpcListenAddress"),
    ("RpcListenPort", "GrpcListenPort"),
    ("RpcTlsCertificateFile", "GrpcTlsCertificateFile"),
    ("RpcTlsPrivateKeyFile", "GrpcTlsPrivateKeyFile"),
    (
        "RpcTlsChainCertificateFiles",
        "GrpcTlsChainCertificateFiles",
    ),
    ("TargetNumberOfRootPeers", "DeadlineTargetNumberOfRootPeers"),
    (
        "TargetNumberOfKnownPeers",
        "DeadlineTargetNumberOfKnownPeers",
    ),
    (
        "TargetNumberOfEstablishedPeers",
        "DeadlineTargetNumberOfEstablishedPeers",
    ),
    (
        "TargetNumberOfActivePeers",
        "DeadlineTargetNumberOfActivePeers",
    ),
    (
        "TargetNumberOfKnownBigLedgerPeers",
        "DeadlineTargetNumberOfKnownBigLedgerPeers",
    ),
    (
        "TargetNumberOfEstablishedBigLedgerPeers",
        "DeadlineTargetNumberOfEstablishedBigLedgerPeers",
    ),
    (
        "TargetNumberOfActiveBigLedgerPeers",
        "DeadlineTargetNumberOfActiveBigLedgerPeers",
    ),
    ("MempoolCapacityBytesOverride", "CapacityBytesOverride"),
    ("LeiosAnnouncementAgeLimits", "AnnouncementAgeLimits"),
    // Its value changes too, see `tx_submission_logic_value`.
    ("TxSubmissionLogicVersion", "TxSubmissionLogic"),
];

/// The flat tx-submission settings, `(flat key, key inside the V2 logic)`: grouped
/// under `Network`, then folded into its `TxSubmissionLogic`. `Migrate.hs` L170-174.
const TX_SUBMISSION_SETTING_KEYS: &[(&str, &str)] = &[
    (
        "TxSubmissionMaxUnacknowledgedTxIds",
        "MaxUnacknowledgedTxIds",
    ),
    ("TxSubmissionMaxTxIdsToRequest", "MaxTxIdsToRequest"),
];

/// `Migrate.hs` L217-218 `dijkstraGenesisKeys`.
const DIJKSTRA_GENESIS_KEYS: &[&str] = &["DijkstraGenesisFile", "DijkstraGenesisHash"];

/// `Migrate.hs` L261-262: a `"NoOverride"` value under either name is dropped.
const MEMPOOL_CAPACITY_OVERRIDE_KEYS: &[&str] =
    &["MempoolCapacityBytesOverride", "CapacityBytesOverride"];

/// The lower-cased `AcceptedConnectionsLimit` sub-keys, `(old, new)`,
/// rewritten only inside that object. `Migrate.hs` L268-273. dugite's flat
/// form reads the old (lower-cased) names.
const ACCEPTED_CONNECTIONS_LIMIT_FIELDS: &[(&str, &str)] = &[
    ("hardLimit", "HardLimit"),
    ("softLimit", "SoftLimit"),
    ("delay", "Delay"),
];

/// Removed fields, dropped at any depth (`Protocol` only when it is not an
/// object, since it is also a section). `Migrate.hs` L291-301, `isRemoved`.
const REMOVED_FIELDS: &[&str] = &[
    "PBftSignatureThreshold",
    "LastKnownBlockVersion-Major",
    "LastKnownBlockVersion-Minor",
    "LastKnownBlockVersion-Alt",
    "ApplicationVersion",
    "EnableP2P",
    "Protocol",
    "MaxKnownMajorProtocolVersion",
];

/// The flat tracing keys that migration gathers into `HermodTracing`.
/// `Migrate.hs` L457-466 `tracingLegacyKeys`.
const TRACING_LEGACY_KEYS: &[&str] = &[
    "TraceOptions",
    "TraceOptionForwarder",
    "TraceOptionNodeName",
    "TraceOptionMetricsPrefix",
    "TraceOptionResourceFrequency",
    "TraceOptionLedgerMetricsFrequency",
    "TracePrometheusSimpleRun",
];

/// The obsolete iohk-monitoring keys migration drops at the top level.
/// `Migrate.hs` L474-485 `tracingObsoleteKeys`.
///
/// `TurnOnLogMetrics` is in that list, but dugite reads it as the master switch
/// of its own Prometheus endpoint (a dugite extension in an envelope, see
/// [`DUGITE_EXTENSION_KEYS`]), so it is kept rather than dropped. It changes no
/// ledger, consensus or network behaviour.
const TRACING_OBSOLETE_KEYS: &[&str] = &[
    "UseTraceDispatcher",
    "TurnOnLogging",
    "defaultBackends",
    "defaultScribes",
    "setupBackends",
    "setupScribes",
    "minSeverity",
    "options",
];

/// Configuration-level keys dugite reads from an envelope although
/// `cardano-config` does not know them. They configure only dugite itself
/// (logging, its metrics and RPC endpoints, local tuning); none of them is a
/// cardano-node concept. `cardano-config` reports them as unrecognised and
/// ignores them (`Lint.hs` L106-111), so a cardano-node given the same file
/// still accepts it.
///
/// `Network` and `NetworkMagic` are deliberately absent: in an envelope the
/// network identity comes from the genesis files alone, as it does for
/// cardano-node, and `Network` is a `cardano-config` section.
pub const DUGITE_EXTENSION_KEYS: &[&str] = &[
    "MinSeverity",
    "LogDirective",
    "MetricsHost",
    "MetricsPort",
    "TurnOnLogMetrics",
    "Rpc",
    "ChurnIntervalNormalSecs",
    "ChurnIntervalSyncSecs",
    "PerIpRateLimitN2n",
    "MaxInboundPerIp",
    "MaxN2cConnections",
    "BlockFetchMaxRange",
    "AllowNonPublicLedgerPeers",
];

/// The era geneses every configuration must name, with the hash key that pins
/// each. In an envelope both keys of every pair are required: `cardano-config`
/// `Protocol.hs` L53-59 `hashedGenesisObjectCodec` (two `requiredFieldWith`s) used
/// at L94 and L132-135. The Dijkstra genesis is one of them since format 5: a file
/// of an earlier version that names none is refused, as cardano-node 12.0.1 does.
pub const REQUIRED_GENESIS: &[(&str, &str)] = &[
    ("ByronGenesisFile", "ByronGenesisHash"),
    ("ShelleyGenesisFile", "ShelleyGenesisHash"),
    ("AlonzoGenesisFile", "AlonzoGenesisHash"),
    ("ConwayGenesisFile", "ConwayGenesisHash"),
    ("DijkstraGenesisFile", "DijkstraGenesisHash"),
];

/// An envelope, read.
#[derive(Debug, Clone)]
pub struct Envelope {
    /// The format version the document declared (1 when it declared none).
    pub version: i64,
    /// The `MinNodeVersion` annotation. cardano-node only checks that
    /// it is a string (`Merge.hs` L226-236); nothing compares it with the
    /// node's version (`File.hs` L134-143: "Purely informational here").
    pub min_node_version: Option<String>,
    /// The flat document `NodeConfig` deserialises.
    pub flat: Value,
    /// Non-fatal findings, as `cardano-config` reports them (`Lint.hs` L26-56).
    pub warnings: Vec<String>,
}

/// Whether `doc` is a `cardano-config` envelope: an object with a top-level
/// `Configuration` key. cardano-node 12.0.1 `CardanoConfigResolve.hs` L145-149.
pub fn is_envelope(doc: &Value) -> bool {
    doc.as_object()
        .is_some_and(|o| o.contains_key("Configuration"))
}

/// Read an envelope into the flat form.
///
/// Follows `cardano-config` `parseConfigurationFiles` (`File.hs` L222-233): the
/// declared version is checked first (`migrateConfiguration`, L257-269), the
/// document is migrated to the current shape (L272-280), the envelope is split
/// (L229, `Merge.hs` L215-236) and each section is read (L308-315).
pub fn read_envelope(doc: &Value) -> Result<Envelope> {
    let Some(top) = doc.as_object() else {
        bail!("expected the configuration to be a JSON object");
    };
    let version = declared_format_version(top)?;
    if version > CURRENT_FORMAT_VERSION {
        bail!(
            "unsupported configuration version: {version}. This node reads cardano-config \
             format versions up to {CURRENT_FORMAT_VERSION} (cardano-node 12.0), so it \
             cannot read this file"
        );
    }
    let min_node_version = match top.get("MinNodeVersion") {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => bail!("invalid MinNodeVersion: expected a string"),
    };

    let mut warnings = Vec::new();
    if version < CURRENT_FORMAT_VERSION {
        warnings.push(format!(
            "the configuration is format version {version}, and this node reads version \
             {CURRENT_FORMAT_VERSION}. It was migrated in memory (run `cardano-config migrate` \
             to update the file)"
        ));
    }
    let renamed = rename_legacy(doc, &mut warnings);
    let Value::Object(renamed) = renamed else {
        unreachable!("rename_legacy keeps an object an object");
    };
    let configuration = reshape(&renamed, &mut warnings)?;

    let unknown: Vec<&str> = sorted_keys(&configuration)
        .into_iter()
        .filter(|k| {
            !SECTIONS.iter().any(|(s, _)| s == k)
                && *k != "HermodTracing"
                && !DUGITE_EXTENSION_KEYS.contains(k)
        })
        .collect();
    if !unknown.is_empty() {
        warnings.push(format!(
            "unrecognised configuration key(s): {} (ignored)",
            unknown.join(", ")
        ));
    }

    let mut flat = Map::new();
    read_protocol(&configuration, &mut flat)?;
    read_consensus(&configuration, &mut flat)?;
    read_network(&configuration, &mut flat)?;
    read_mempool(&configuration, &mut flat);
    read_peras(&configuration, &mut warnings)?;
    read_leios(&configuration)?;
    read_testing(&configuration, &mut flat)?;
    if let Some(storage) = configuration.get("Storage") {
        // dugite's own storage overrides (`profile`, `utxoBackend`, …) may sit
        // beside cardano-config's `DatabasePath`/`LedgerDB`, which dugite does
        // not read; each side ignores the other's keys.
        flat.insert("Storage".to_string(), storage.clone());
    }
    let root = configuration
        .get("HermodTracing")
        .and_then(|tracing| tracing.get("TraceOptions")?.get(""));
    if let Some(root) = root {
        flat.insert("TraceOptions".to_string(), json!({ "": root }));
    }
    for key in DUGITE_EXTENSION_KEYS {
        if let Some(v) = configuration.get(*key) {
            flat.insert((*key).to_string(), v.clone());
        }
    }

    Ok(Envelope {
        version,
        min_node_version,
        flat: Value::Object(flat),
        warnings,
    })
}

/// The declared format version. `cardano-config` `Merge.hs` L250-260
/// `declaredFormatVersion`: absent is version 1; a present one must be an
/// integer of at least 1.
fn declared_format_version(top: &Map<String, Value>) -> Result<i64> {
    match top.get("Version") {
        None => Ok(1),
        Some(Value::Number(n)) => {
            // aeson reads a Scientific, and `toBoundedInteger` takes `2.0` as 2
            // but refuses a fraction or a value outside `Int`.
            let as_int = n.as_i64().or_else(|| {
                n.as_f64().and_then(|f| {
                    (f.is_finite()
                        && f.fract() == 0.0
                        && f >= i64::MIN as f64
                        && f < i64::MAX as f64)
                        .then_some(f as i64)
                })
            });
            match as_int {
                Some(v) if v >= 1 => Ok(v),
                Some(v) => bail!("invalid Version: expected a positive integer, got {v}"),
                None => bail!("invalid Version: expected an integer, got {n}"),
            }
        }
        Some(_) => bail!("invalid Version: expected an integer"),
    }
}

/// Object keys in aeson's `KeyMap` order (lexicographic), whatever order the
/// `serde_json` map keeps. Migration's outcome depends on it.
fn sorted_keys(o: &Map<String, Value>) -> Vec<&str> {
    let mut keys: Vec<&str> = o.keys().map(String::as_str).collect();
    keys.sort_unstable();
    keys
}

fn lookup<'a>(table: &'a [(&'a str, &'a str)], key: &str) -> Option<&'a str> {
    table
        .iter()
        .find(|(old, _)| *old == key)
        .map(|(_, new)| *new)
}

/// `cardano-config` `Merge.hs` L86-88 `mergeValues`: a deep, right-biased merge.
fn merge_values(earlier: Value, later: Value) -> Value {
    match (earlier, later) {
        (Value::Object(mut a), Value::Object(b)) => {
            for (k, bv) in b {
                let merged = match a.remove(&k) {
                    Some(av) => merge_values(av, bv),
                    None => bv,
                };
                a.insert(k, merged);
            }
            Value::Object(a)
        }
        (_, later) => later,
    }
}

/// `KM.insertWith mergeValues k new m`: on a clash the value already in `m` is
/// the later, winning one.
fn insert_with_merge(m: &mut Map<String, Value>, key: String, new: Value) {
    let merged = match m.remove(&key) {
        Some(old) => merge_values(new, old),
        None => new,
    };
    m.insert(key, merged);
}

/// `cardano-config` `Migrate.hs` L311 `renameLegacy`: rewrite renamed keys
/// and drop removed ones at every depth.
///
/// The `LedgerDB` snapshot-option reshaping (L241-242) is not ported: dugite
/// does not read `LedgerDB`.
fn rename_legacy(v: &Value, warnings: &mut Vec<String>) -> Value {
    match v {
        Value::Object(o0) => {
            let o: Map<String, Value> = o0
                .iter()
                .filter(|(k, v)| {
                    !(MEMPOOL_CAPACITY_OVERRIDE_KEYS.contains(&k.as_str())
                        && v.as_str() == Some("NoOverride"))
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let colliding_old: Vec<&str> = RENAMED_FIELDS
                .iter()
                .filter(|(old, new)| o.contains_key(*old) && o.contains_key(*new))
                .map(|(old, new)| {
                    warnings.push(renamed_key_collision(old, new));
                    *old
                })
                .collect();
            let mut out = Map::new();
            for k in sorted_keys(&o) {
                let v = &o[k];
                let removed = REMOVED_FIELDS.contains(&k) && !(k == "Protocol" && v.is_object());
                if removed || colliding_old.contains(&k) {
                    continue;
                }
                let mut v = rename_legacy(v, warnings);
                if k == "AcceptedConnectionsLimit" {
                    v = rename_top_keys(ACCEPTED_CONNECTIONS_LIMIT_FIELDS, v);
                } else if k == "TxSubmissionLogicVersion" {
                    v = tx_submission_logic_value(v);
                }
                let k = lookup(RENAMED_FIELDS, k).unwrap_or(k);
                out.insert(k.to_string(), v);
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| rename_legacy(x, warnings)).collect()),
        other => other.clone(),
    }
}

/// `Migrate.hs` `renameTopKeys`: `KM.fromList` over the keys in
/// order, so when both spellings are present the one sorting LAST wins.
fn rename_top_keys(table: &[(&str, &str)], v: Value) -> Value {
    match v {
        Value::Object(o) => {
            let mut out = Map::new();
            for k in sorted_keys(&o) {
                let new = lookup(table, k).unwrap_or(k);
                out.insert(new.to_string(), o[k].clone());
            }
            Value::Object(out)
        }
        other => other,
    }
}

/// `Migrate.hs` L252-256 `txSubmissionLogicValue`.
fn tx_submission_logic_value(v: Value) -> Value {
    match v.as_str() {
        Some("TxSubmissionLogicV1") => json!("V1"),
        Some("TxSubmissionLogicV2") => json!({ "V2": {} }),
        _ => v,
    }
}

/// `Migrate.hs` L186-215 `foldTxSubmissionSettings`: the flat settings move into the
/// V2 logic beside them, whose own values win. V1, and no stated logic, read none.
fn fold_tx_submission_settings(configuration: &mut Map<String, Value>, warnings: &mut Vec<String>) {
    let Some(network) = configuration
        .get_mut("Network")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let logic = network.get("TxSubmissionLogic");
    let is_v2 = logic
        .and_then(|l| l.get("V2"))
        .is_some_and(Value::is_object);
    if !is_v2 && logic.is_some_and(|l| l != "V1") {
        // Neither form: left for `read_network` to refuse.
        return;
    }
    for (old, new) in TX_SUBMISSION_SETTING_KEYS {
        let Some(setting) = network.remove(*old) else {
            continue;
        };
        let v2 = network
            .get_mut("TxSubmissionLogic")
            .and_then(|l| l.get_mut("V2"))
            .and_then(Value::as_object_mut);
        if let Some(v2) = v2 {
            if v2.contains_key(*new) {
                warnings.push(renamed_key_collision(old, new));
            } else {
                v2.insert((*new).to_string(), setting);
            }
        }
    }
}

/// `Migrate.hs` L224-248 `moveDijkstraGenesis`: up to format 4 the Dijkstra genesis
/// was a `Testing` key. A `Protocol` that states either key keeps what it has, and
/// the ones under `Testing` are dropped.
fn move_dijkstra_genesis(configuration: &mut Map<String, Value>, warnings: &mut Vec<String>) {
    let Some(testing) = configuration
        .get_mut("Testing")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let moved: Vec<(&str, Value)> = DIJKSTRA_GENESIS_KEYS
        .iter()
        .filter_map(|k| testing.remove(*k).map(|v| (*k, v)))
        .collect();
    if moved.is_empty() {
        return;
    }
    if testing.is_empty() {
        configuration.remove("Testing");
    }
    let Some(protocol) = configuration
        .entry("Protocol")
        .or_insert_with(|| json!({}))
        .as_object_mut()
    else {
        return;
    };
    let stated = DIJKSTRA_GENESIS_KEYS
        .iter()
        .any(|k| protocol.contains_key(*k));
    for (k, v) in moved {
        if stated {
            warnings.push(renamed_key_collision(
                &format!("Testing.{k}"),
                &format!("Protocol.{k}"),
            ));
        } else {
            protocol.insert(k.to_string(), v);
        }
    }
}

fn renamed_key_collision(old: &str, new: &str) -> String {
    format!(
        "both the old key \"{old}\" and its current name \"{new}\" are present; keeping \
         \"{new}\" and dropping \"{old}\""
    )
}

fn section_of(property: &str) -> Option<&'static str> {
    SECTIONS
        .iter()
        .find(|(_, props)| props.contains(&property))
        .map(|(s, _)| *s)
}

fn is_section(key: &str) -> bool {
    SECTIONS.iter().any(|(s, _)| *s == key)
}

/// `cardano-config` `Migrate.hs` L489 `reshape`, returning the
/// `Configuration` object.
fn reshape(top: &Map<String, Value>, warnings: &mut Vec<String>) -> Result<Map<String, Value>> {
    // L416-424: the body is the top-level siblings merged with the enveloped
    // object; on a clash the value inside `Configuration` wins.
    let envelope_body = match top.get("Configuration") {
        Some(Value::Object(c)) => c.clone(),
        _ => Map::new(),
    };
    let mut body = Map::new();
    for k in sorted_keys(top) {
        if !ENVELOPE_ANNOTATIONS.contains(&k) {
            body.insert(k.to_string(), top[k].clone());
        }
    }
    for k in sorted_keys(&envelope_body) {
        let inner = envelope_body[k].clone();
        let merged = match body.remove(k) {
            Some(sibling) => {
                warnings.push(format!(
                    "the key \"{k}\" appears both at the top level and inside Configuration; \
                     keeping the value inside Configuration"
                ));
                merge_values(sibling, inner)
            }
            None => inner,
        };
        body.insert(k.to_string(), merged);
    }

    // L444-452 and L380: a section must hold its configuration object, not
    // name a separate file. `Migrate.hs` `renderMigrationError`.
    let not_inline: Vec<String> = sorted_keys(&body)
        .into_iter()
        .filter(|k| {
            (is_section(k) || lookup(SECTION_RENAMES, k).is_some()) && !body[*k].is_object()
        })
        .map(|k| match &body[k] {
            Value::String(path) => format!("{k} names the file {path:?}"),
            _ => format!("{k} is not an object"),
        })
        .collect();
    if !not_inline.is_empty() {
        bail!(
            "the configuration is not held in one file: {}. A section holds its configuration \
             object directly",
            not_inline.join(", ")
        );
    }

    // L427-442: sections renamed from their old `…Config` names; the current
    // name wins a clash.
    let mut renamed_body = Map::new();
    for k in sorted_keys(&body) {
        match lookup(SECTION_RENAMES, k) {
            Some(new) if body.contains_key(new) => warnings.push(renamed_key_collision(k, new)),
            Some(new) => {
                renamed_body.insert(new.to_string(), body[k].clone());
            }
            None => {
                renamed_body.insert(k.to_string(), body[k].clone());
            }
        }
    }

    // L454-477: group each body key under the section that owns it.
    // `foldrWithKey` visits the keys from the last to the first, and
    // `insertWith mergeValues` keeps the value already placed on a clash, so
    // iterate in reverse key order.
    let mut configuration = Map::new();
    for k in sorted_keys(&renamed_body).into_iter().rev() {
        let v = renamed_body[k].clone();
        if TRACING_OBSOLETE_KEYS.contains(&k) {
            continue;
        }
        let (owner, target) = if TRACING_LEGACY_KEYS.contains(&k) {
            (Some("HermodTracing"), k)
        } else if k == "ApplicationName" {
            (Some("HermodTracing"), "TraceOptionNodeName")
        } else if lookup(TX_SUBMISSION_SETTING_KEYS, k).is_some() {
            (Some("Network"), k)
        } else {
            (section_of(k), k)
        };
        // A flat key its own section already states is a leftover: the section's value
        // is kept, whatever the two are (`Migrate.hs` `statedInSection`).
        if let Some(owner) = owner {
            let stated = renamed_body
                .get(owner)
                .and_then(Value::as_object)
                .is_some_and(|s| s.contains_key(target));
            if stated {
                warnings.push(format!(
                    "the key \"{target}\" appears both on its own and inside the {owner} \
                     section; keeping the value inside {owner}"
                ));
                continue;
            }
        }
        match owner {
            Some(owner) => {
                let mut nested = Map::new();
                nested.insert(target.to_string(), v);
                insert_with_merge(&mut configuration, owner.to_string(), Value::Object(nested));
            }
            None => insert_with_merge(&mut configuration, k.to_string(), v),
        }
    }
    fold_tx_submission_settings(&mut configuration, warnings);
    move_dijkstra_genesis(&mut configuration, warnings);
    Ok(configuration)
}

fn section<'a>(
    configuration: &'a Map<String, Value>,
    name: &str,
) -> Option<&'a Map<String, Value>> {
    // Every section present is an object: `reshape` refused anything else.
    configuration.get(name).and_then(Value::as_object)
}

fn copy_keys(from: &Map<String, Value>, keys: &[&str], to: &mut Map<String, Value>) {
    for key in keys {
        if let Some(v) = from.get(*key) {
            to.insert((*key).to_string(), v.clone());
        }
    }
}

/// The `Protocol` section. `cardano-config` `Protocol.hs` L124-163.
///
/// The era geneses are REQUIRED, each with its hash ([`REQUIRED_GENESIS`]).
/// This is the refusal at the heart of this module: without them the node has
/// no genesis and no network identity, and cardano-node will not start.
fn read_protocol(configuration: &Map<String, Value>, flat: &mut Map<String, Value>) -> Result<()> {
    let empty = Map::new();
    let protocol = section(configuration, "Protocol").unwrap_or(&empty);
    let mut missing = Vec::new();
    for (file_key, hash_key) in REQUIRED_GENESIS {
        for key in [file_key, hash_key] {
            match protocol.get(*key) {
                None => missing.push(*key),
                Some(Value::String(_)) => {}
                Some(_) => bail!("Protocol.{key}: expected a string"),
            }
        }
    }
    if !missing.is_empty() {
        bail!(
            "Configuration.Protocol does not give {}. An enveloped configuration must name \
             each of the Byron, Shelley, Alonzo, Conway and Dijkstra genesis files together \
             with the hash pinning it; without them the node has no genesis and no network \
             identity",
            missing.join(", ")
        );
    }
    if let Some(rnm) = protocol.get("RequiresNetworkMagic") {
        // `Protocol.hs` L97-104: an enumeration, so a typo is refused.
        if !matches!(rnm.as_str(), Some("RequiresNoMagic" | "RequiresMagic")) {
            bail!(
                "Protocol.RequiresNetworkMagic: expected \"RequiresNoMagic\" or \
                 \"RequiresMagic\", got {rnm}"
            );
        }
    }
    let mut keys: Vec<&str> = REQUIRED_GENESIS
        .iter()
        .flat_map(|(f, h)| [*f, *h])
        .collect();
    // L156-162: `StartAsNonProducingNode` lives in the Protocol section.
    keys.extend(["RequiresNetworkMagic", "StartAsNonProducingNode"]);
    // L81-93, L120-122: the checkpoints file is optional and so is its hash; a
    // hash without a file is ignored.
    if protocol.contains_key("CheckpointsFile") {
        keys.extend(["CheckpointsFile", "CheckpointsFileHash"]);
    }
    copy_keys(protocol, &keys, flat);
    Ok(())
}

/// The `Consensus` section. `cardano-config` `Consensus.hs` L44-80: the mode
/// is `PraosMode` or `GenesisMode`, and `LowLevelGenesisOptions` is refused
/// unless the mode is `GenesisMode`.
fn read_consensus(configuration: &Map<String, Value>, flat: &mut Map<String, Value>) -> Result<()> {
    let Some(consensus) = section(configuration, "Consensus") else {
        return Ok(());
    };
    let mode = match consensus.get("ConsensusMode") {
        None => None,
        Some(Value::String(m)) if m == "PraosMode" || m == "GenesisMode" => Some(m.as_str()),
        Some(other) => {
            bail!("Consensus.ConsensusMode: expected \"PraosMode\" or \"GenesisMode\", got {other}")
        }
    };
    if consensus.contains_key("LowLevelGenesisOptions") && mode != Some("GenesisMode") {
        bail!("LowLevelGenesisOptions is only valid when ConsensusMode is GenesisMode");
    }
    // A `null` is refused here, and is as good as no key in the flat form (`.:?`).
    if let Some(other) = consensus.get("PreparedForging").filter(|v| !v.is_boolean()) {
        bail!("Consensus.PreparedForging: expected a boolean, got {other}");
    }
    copy_keys(
        consensus,
        &["ConsensusMode", "LowLevelGenesisOptions", "PreparedForging"],
        flat,
    );
    Ok(())
}

/// The `Network` section, under the flat names dugite reads. The deadline
/// targets gained a `Deadline` prefix in the envelope ([`RENAMED_FIELDS`]),
/// and the `AcceptedConnectionsLimit` sub-keys were capitalised (L158-163).
fn read_network(configuration: &Map<String, Value>, flat: &mut Map<String, Value>) -> Result<()> {
    let Some(network) = section(configuration, "Network") else {
        return Ok(());
    };
    if let Some(logic) = network.get("TxSubmissionLogic") {
        check_tx_submission_logic(logic)?;
    }
    for (flat_name, current) in RENAMED_FIELDS
        .iter()
        .filter(|(_, new)| new.starts_with("DeadlineTargetNumberOf"))
    {
        if let Some(v) = network.get(*current) {
            flat.insert((*flat_name).to_string(), v.clone());
        }
    }
    copy_keys(
        network,
        &[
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
            "TxSubmissionInitDelay",
            "EgressPollInterval",
            "ChainSyncIdleTimeout",
        ],
        flat,
    );
    match network.get("AcceptedConnectionsLimit") {
        Some(Value::Object(acl)) => {
            let mut out = Map::new();
            for (dugite_name, current) in ACCEPTED_CONNECTIONS_LIMIT_FIELDS {
                if let Some(v) = acl.get(*current) {
                    out.insert((*dugite_name).to_string(), v.clone());
                }
            }
            flat.insert("AcceptedConnectionsLimit".to_string(), Value::Object(out));
        }
        // Let `NodeConfig` report the type error against the key.
        Some(other) => {
            flat.insert("AcceptedConnectionsLimit".to_string(), other.clone());
        }
        None => {}
    }
    Ok(())
}

/// `"V1"`, or `{ "V2": { … } }` whose two settings are 1 to 65535. `cardano-config`
/// `Network.hs` L136-175. dugite runs one inbound logic, so the value is checked as
/// cardano-node checks it and otherwise unused, as in the flat form.
fn check_tx_submission_logic(logic: &Value) -> Result<()> {
    if logic == "V1" {
        return Ok(());
    }
    let Some(v2) = logic.get("V2").and_then(Value::as_object) else {
        bail!("Network.TxSubmissionLogic: expected \"V1\" or {{ \"V2\": {{ … }} }}, got {logic}");
    };
    for (_, key) in TX_SUBMISSION_SETTING_KEYS {
        if let Some(v) = v2.get(*key) {
            let whole = v.as_f64().filter(|f| f.fract() == 0.0);
            if !whole.is_some_and(|f| (1.0..=65535.0).contains(&f)) {
                bail!(
                    "Network.TxSubmissionLogic.V2.{key}: expected a whole number from 1 to 65535, \
                     got {v}"
                );
            }
        }
    }
    Ok(())
}

/// The `Peras` section: `PerasEnabled`, a boolean (`cardano-config` `Peras.hs`).
/// This node diffuses no Peras votes, and says so when the file asks for them.
fn read_peras(configuration: &Map<String, Value>, warnings: &mut Vec<String>) -> Result<()> {
    match section(configuration, "Peras").and_then(|p| p.get("PerasEnabled")) {
        None | Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) => warnings.push(
            "Peras.PerasEnabled is true, but this node does not diffuse Peras votes and \
             certificates; it runs without them"
                .to_string(),
        ),
        Some(other) => bail!("Peras.PerasEnabled: expected a boolean, got {other}"),
    }
    Ok(())
}

/// The `Leios` section: `AnnouncementAgeLimits`, two ages in seconds, the one a peer
/// is dropped for above the one the node relays at (`cardano-config` `Leios.hs`
/// `receiveAboveSend`). This node relays no announcements, so nothing is kept.
fn read_leios(configuration: &Map<String, Value>) -> Result<()> {
    let limits = section(configuration, "Leios").and_then(|l| l.get("AnnouncementAgeLimits"));
    let Some(limits) = limits else {
        return Ok(());
    };
    let age = |key: &str| match limits.get(key).and_then(Value::as_f64) {
        Some(age) if age >= 0.0 => Ok(age),
        _ => bail!(
            "Leios.AnnouncementAgeLimits.{key}: expected a number of seconds, not negative, \
             got {}",
            limits.get(key).unwrap_or(&Value::Null)
        ),
    };
    let (send, receive) = (age("Send")?, age("Receive")?);
    if receive <= send {
        bail!("Leios.AnnouncementAgeLimits: Receive ({receive}) must exceed Send ({send})");
    }
    Ok(())
}

/// The `Mempool` section's timeouts, under the flat names cardano-node's own flat file uses
/// (`POM.hs` L402-404). Whether they are all set or all unset is `NodeConfig`'s to refuse.
fn read_mempool(configuration: &Map<String, Value>, flat: &mut Map<String, Value>) {
    let Some(mempool) = section(configuration, "Mempool") else {
        return;
    };
    copy_keys(
        mempool,
        &[
            "MempoolTimeoutSoft",
            "MempoolTimeoutHard",
            "MempoolTimeoutCapacity",
        ],
        flat,
    );
}

/// The `Testing` section. `cardano-config` `Testing.hs` L53-109. Since format 5 the
/// Dijkstra genesis is not part of it, and `ExperimentalHardForksEnabled` does not
/// decide whether that genesis is read.
fn read_testing(configuration: &Map<String, Value>, flat: &mut Map<String, Value>) -> Result<()> {
    let Some(testing) = section(configuration, "Testing") else {
        return Ok(());
    };
    copy_keys(
        testing,
        &[
            "ExperimentalHardForksEnabled",
            "TestShelleyHardForkAtEpoch",
            "TestAllegraHardForkAtEpoch",
            "TestMaryHardForkAtEpoch",
            "TestAlonzoHardForkAtEpoch",
            "TestBabbageHardForkAtEpoch",
            "TestConwayHardForkAtEpoch",
            "TestDijkstraHardForkAtEpoch",
        ],
        flat,
    );
    if let Some(other) = testing
        .get("ExperimentalHardForksEnabled")
        .filter(|v| !v.is_boolean())
    {
        bail!("Testing.ExperimentalHardForksEnabled: expected a boolean, got {other}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn protocol() -> Value {
        json!({
            "ByronGenesisFile": "byron.json", "ByronGenesisHash": "aa",
            "ShelleyGenesisFile": "shelley.json", "ShelleyGenesisHash": "bb",
            "AlonzoGenesisFile": "alonzo.json", "AlonzoGenesisHash": "cc",
            "ConwayGenesisFile": "conway.json", "ConwayGenesisHash": "dd",
            "DijkstraGenesisFile": "dijkstra.json", "DijkstraGenesisHash": "ee",
        })
    }

    fn envelope(configuration: Value) -> Value {
        json!({ "Version": 5, "Configuration": configuration })
    }

    fn err(doc: Value) -> String {
        format!("{:#}", read_envelope(&doc).unwrap_err())
    }

    #[test]
    fn the_dialect_is_the_configuration_key() {
        assert!(is_envelope(&json!({ "Configuration": {} })));
        // The key alone decides, as in `classifyConfigurationFile`.
        assert!(is_envelope(&json!({ "Configuration": "x" })));
        assert!(!is_envelope(&json!({ "ShelleyGenesisFile": "x" })));
        assert!(!is_envelope(&json!([1])));
    }

    #[test]
    fn version_rules_follow_declared_format_version() {
        let body = json!({ "Protocol": protocol() });
        // Absent is version 1, which is migrated (with a warning).
        let v1 = read_envelope(&json!({ "Configuration": body })).unwrap();
        assert_eq!(v1.version, 1);
        assert!(v1.warnings.iter().any(|w| w.contains("format version 1")));
        // 2.0 is the integer 2, as `toBoundedInteger` reads it.
        let v2 = read_envelope(&json!({ "Version": 2.0, "Configuration": body })).unwrap();
        assert_eq!(v2.version, 2);
        assert!(v2.warnings.iter().any(|w| w.contains("format version 2")));
        let v5 = read_envelope(&json!({ "Version": 5, "Configuration": body })).unwrap();
        assert_eq!(v5.version, 5);
        assert!(v5.warnings.is_empty(), "{:?}", v5.warnings);

        for (version, needle) in [
            (json!(6), "unsupported configuration version: 6"),
            (json!(0), "expected a positive integer, got 0"),
            (json!(-1), "expected a positive integer, got -1"),
            (json!(2.5), "expected an integer, got 2.5"),
            (json!("2"), "invalid Version: expected an integer"),
        ] {
            let e = err(json!({ "Version": version, "Configuration": body }));
            assert!(e.contains(needle), "Version {version}: {e}");
        }
    }

    #[test]
    fn min_node_version_must_be_a_string_and_is_not_compared() {
        let body = json!({ "Protocol": protocol() });
        let e = err(json!({ "Version": 2, "MinNodeVersion": 11, "Configuration": body }));
        assert!(e.contains("invalid MinNodeVersion"), "{e}");
        // Any string is accepted: cardano-node records it and compares nothing.
        let ok = read_envelope(&json!({
            "Version": 2, "MinNodeVersion": "99.0.0", "Configuration": body
        }))
        .unwrap();
        assert_eq!(ok.min_node_version.as_deref(), Some("99.0.0"));
    }

    #[test]
    fn every_genesis_file_and_hash_is_required() {
        for (file, hash) in REQUIRED_GENESIS {
            for key in [file, hash] {
                let mut p = protocol();
                p.as_object_mut().unwrap().remove(*key);
                let e = err(envelope(json!({ "Protocol": p })));
                assert!(
                    e.contains(key) && e.contains("no network identity"),
                    "{key}: {e}"
                );
            }
        }
        // An envelope with no Protocol section at all.
        let e = err(envelope(
            json!({ "Consensus": { "ConsensusMode": "PraosMode" } }),
        ));
        assert!(e.contains("ByronGenesisFile"), "{e}");
        // A Configuration that is not an object reads as an empty one.
        let e = err(json!({ "Version": 2, "Configuration": "config.json" }));
        assert!(e.contains("ShelleyGenesisFile"), "{e}");
        // A non-string path.
        let mut p = protocol();
        p["ShelleyGenesisFile"] = json!(1);
        let e = err(envelope(json!({ "Protocol": p })));
        assert!(
            e.contains("Protocol.ShelleyGenesisFile: expected a string"),
            "{e}"
        );
    }

    #[test]
    fn a_section_naming_a_file_is_refused() {
        let e = err(envelope(
            json!({ "Protocol": protocol(), "Storage": "storage.json" }),
        ));
        assert!(e.contains("Storage names the file \"storage.json\""), "{e}");
        // A string `Protocol` is the removed protocol selector (`Migrate.hs`
        // L226-228), dropped before the shape is checked, so what is refused is
        // the missing genesis.
        let e = err(envelope(json!({ "Protocol": "protocol.json" })));
        assert!(e.contains("does not give ByronGenesisFile"), "{e}");
        let e = err(envelope(
            json!({ "Protocol": protocol(), "Network": "Testnet" }),
        ));
        assert!(e.contains("Network names the file"), "{e}");
        let e = err(envelope(
            json!({ "Protocol": protocol(), "StorageConfig": 1 }),
        ));
        assert!(e.contains("StorageConfig is not an object"), "{e}");
    }

    #[test]
    fn sections_map_to_the_flat_names() {
        let doc = envelope(json!({
            "Protocol": protocol(),
            "Consensus": { "ConsensusMode": "GenesisMode",
                           "LowLevelGenesisOptions": { "EnableCSJ": false } },
            "Network": {
                "DeadlineTargetNumberOfActivePeers": 7,
                "SyncTargetNumberOfKnownPeers": 9,
                "DiffusionMode": "InitiatorOnly",
                "PeerSharing": false,
                "AcceptedConnectionsLimit": { "HardLimit": 3, "SoftLimit": 2, "Delay": 1 }
            },
            "Testing": { "TestShelleyHardForkAtEpoch": 0, "ExperimentalHardForksEnabled": false },
            "Storage": { "LedgerDB": { "Backend": "V2InMemory" }, "profile": "low-memory" },
            "MetricsPort": 1234,
            "NetworkMagic": 42,
        }));
        let r = read_envelope(&doc).unwrap();
        let f = r.flat.as_object().unwrap();
        assert_eq!(f["ShelleyGenesisFile"], "shelley.json");
        assert_eq!(f["ConwayGenesisHash"], "dd");
        assert_eq!(f["ConsensusMode"], "GenesisMode");
        assert_eq!(f["LowLevelGenesisOptions"]["EnableCSJ"], false);
        assert_eq!(f["TargetNumberOfActivePeers"], 7);
        assert_eq!(f["SyncTargetNumberOfKnownPeers"], 9);
        assert_eq!(f["DiffusionMode"], "InitiatorOnly");
        assert_eq!(f["PeerSharing"], false);
        assert_eq!(
            f["AcceptedConnectionsLimit"],
            json!({ "hardLimit": 3, "softLimit": 2, "delay": 1 })
        );
        assert_eq!(f["TestShelleyHardForkAtEpoch"], 0);
        assert_eq!(f["Storage"]["profile"], "low-memory");
        assert_eq!(f["MetricsPort"], 1234);
        // The network identity of an envelope is its genesis alone.
        assert!(!f.contains_key("NetworkMagic"));
        assert!(
            r.warnings
                .iter()
                .any(|w| w.contains("NetworkMagic") && w.contains("ignored")),
            "{:?}",
            r.warnings
        );
    }

    /// `migrate` brings a version-1 envelope forward: old section names, old
    /// field names, flat keys under `Configuration`, top-level siblings.
    #[test]
    fn older_shapes_are_migrated_as_cardano_config_does() {
        let mut p = protocol();
        let shelley = p
            .as_object_mut()
            .unwrap()
            .remove("ShelleyGenesisFile")
            .unwrap();
        let doc = json!({
            "Version": 1,
            "ShelleyGenesisFile": shelley,
            "Configuration": {
                "ProtocolConfig": p,
                "TargetNumberOfRootPeers": 11,
                "NetworkConfig": { "AcceptedConnectionsLimit": { "hardLimit": 5 } },
                "ConsensusMode": "PraosMode",
                "Protocol": "Cardano",
                "LastKnownBlockVersion-Major": 3,
            }
        });
        let r = read_envelope(&doc).unwrap();
        let f = r.flat.as_object().unwrap();
        assert_eq!(f["ShelleyGenesisFile"], "shelley.json");
        assert_eq!(f["ByronGenesisFile"], "byron.json");
        assert_eq!(f["TargetNumberOfRootPeers"], 11);
        assert_eq!(f["AcceptedConnectionsLimit"], json!({ "hardLimit": 5 }));
        assert_eq!(f["ConsensusMode"], "PraosMode");
    }

    #[test]
    fn consensus_rules() {
        let e = err(envelope(json!({
            "Protocol": protocol(), "Consensus": { "ConsensusMode": "Praos" }
        })));
        assert!(
            e.contains("expected \"PraosMode\" or \"GenesisMode\""),
            "{e}"
        );
        let e = err(envelope(json!({
            "Protocol": protocol(),
            "Consensus": { "ConsensusMode": "PraosMode", "LowLevelGenesisOptions": {} }
        })));
        assert!(
            e.contains("only valid when ConsensusMode is GenesisMode"),
            "{e}"
        );
    }

    #[test]
    fn prepared_forging_is_a_boolean_in_its_section() {
        for body in [
            json!({ "Protocol": protocol(), "Consensus": { "PreparedForging": false } }),
            // Flat under `Configuration`, as in an older file.
            json!({ "Protocol": protocol(), "PreparedForging": false }),
        ] {
            let read = read_envelope(&envelope(body)).unwrap();
            assert_eq!(read.flat["PreparedForging"], false);
        }
        for other in [json!(1), json!("false"), Value::Null] {
            let e = err(envelope(json!({
                "Protocol": protocol(), "Consensus": { "PreparedForging": other }
            })));
            assert!(e.contains("PreparedForging: expected a boolean"), "{e}");
        }
    }

    /// `Migrate.hs` `moveDijkstraGenesis`: formats 2 to 4 have the Dijkstra genesis under
    /// `Testing`. It is read from there whatever `ExperimentalHardForksEnabled` says, and
    /// a file that names none is refused.
    #[test]
    fn the_dijkstra_genesis_of_an_older_format_moves_to_the_protocol_section() {
        let with = |stated: &[&str], testing: Value| {
            let mut p = protocol();
            p.as_object_mut()
                .unwrap()
                .retain(|k, _| !k.starts_with("Dijkstra") || stated.contains(&k.as_str()));
            json!({ "Version": 2, "Configuration": { "Protocol": p, "Testing": testing } })
        };
        for experimental in [None, Some(false), Some(true)] {
            let mut testing = json!({
                "DijkstraGenesisFile": "old.json", "DijkstraGenesisHash": "ff"
            });
            if let Some(on) = experimental {
                testing["ExperimentalHardForksEnabled"] = on.into();
            }
            let r = read_envelope(&with(&[], testing)).unwrap();
            assert_eq!(r.flat["DijkstraGenesisFile"], "old.json");
            assert_eq!(r.flat["DijkstraGenesisHash"], "ff");
        }
        // Named nowhere, or by half.
        for testing in [json!({}), json!({ "ExperimentalHardForksEnabled": true })] {
            let e = err(with(&[], testing));
            assert!(
                e.contains("does not give DijkstraGenesisFile, DijkstraGenesisHash."),
                "{e}"
            );
        }
        let e = err(with(&[], json!({ "DijkstraGenesisFile": "old.json" })));
        assert!(e.contains("does not give DijkstraGenesisHash."), "{e}");

        // Protocol's own is kept, with a warning for each one dropped. Either key there
        // is enough to drop both.
        let testing = json!({ "DijkstraGenesisFile": "old.json", "DijkstraGenesisHash": "ff" });
        let r = read_envelope(&with(
            &["DijkstraGenesisFile", "DijkstraGenesisHash"],
            testing.clone(),
        ))
        .unwrap();
        assert_eq!(r.flat["DijkstraGenesisFile"], "dijkstra.json");
        assert_eq!(r.flat["DijkstraGenesisHash"], "ee");
        for key in DIJKSTRA_GENESIS_KEYS {
            assert!(
                r.warnings
                    .iter()
                    .any(|w| w.contains(&format!("dropping \"Testing.{key}\""))),
                "{:?}",
                r.warnings
            );
        }
        let e = err(with(&["DijkstraGenesisFile"], testing));
        assert!(e.contains("does not give DijkstraGenesisHash."), "{e}");
    }

    /// A flat key beside the section that states it is a leftover, and dropped whole.
    #[test]
    fn a_key_stated_by_its_section_wins_over_a_flat_one() {
        let r = read_envelope(&envelope(json!({
            "Protocol": protocol(),
            "ShelleyGenesisFile": "flat.json",
            "Network": { "AcceptedConnectionsLimit": { "HardLimit": 3 } },
            "AcceptedConnectionsLimit": { "HardLimit": 9, "SoftLimit": 8 },
        })))
        .unwrap();
        assert_eq!(r.flat["ShelleyGenesisFile"], "shelley.json");
        assert_eq!(
            r.flat["AcceptedConnectionsLimit"],
            json!({ "hardLimit": 3 }),
            "not merged"
        );
        for key in ["ShelleyGenesisFile", "AcceptedConnectionsLimit"] {
            assert!(
                r.warnings
                    .iter()
                    .any(|w| w.contains(key) && w.contains("both on its own and inside")),
                "{:?}",
                r.warnings
            );
        }
    }

    /// The configuration after migration, without reading it.
    fn migrated(configuration: Value) -> (Map<String, Value>, Vec<String>) {
        let mut warnings = Vec::new();
        let doc = rename_legacy(&envelope(configuration), &mut warnings);
        let c = reshape(doc.as_object().unwrap(), &mut warnings).unwrap();
        (c, warnings)
    }

    /// `Migrate.hs` `txSubmissionLogicValue` and `foldTxSubmissionSettings`.
    #[test]
    fn the_flat_tx_submission_settings_fold_into_the_v2_logic() {
        let (c, w) = migrated(json!({
            "TxSubmissionLogicVersion": "TxSubmissionLogicV2",
            "TxSubmissionMaxTxIdsToRequest": 6,
            "TxSubmissionMaxUnacknowledgedTxIds": 12,
        }));
        assert_eq!(
            c["Network"],
            json!({ "TxSubmissionLogic": {
                "V2": { "MaxTxIdsToRequest": 6, "MaxUnacknowledgedTxIds": 12 }
            } })
        );
        assert!(w.is_empty(), "{w:?}");
        // The logic's own value wins.
        let (c, w) = migrated(json!({
            "Network": { "TxSubmissionLogic": { "V2": { "MaxTxIdsToRequest": 3 } } },
            "TxSubmissionMaxTxIdsToRequest": 6,
        }));
        assert_eq!(
            c["Network"],
            json!({ "TxSubmissionLogic": { "V2": { "MaxTxIdsToRequest": 3 } } })
        );
        assert_eq!(w.len(), 1, "{w:?}");
        // V1, or no logic, reads none of them.
        let (c, _) = migrated(json!({
            "TxSubmissionLogicVersion": "TxSubmissionLogicV1",
            "TxSubmissionMaxTxIdsToRequest": 6,
        }));
        assert_eq!(c["Network"], json!({ "TxSubmissionLogic": "V1" }));
        let (c, _) = migrated(json!({ "TxSubmissionMaxTxIdsToRequest": 6 }));
        assert_eq!(c["Network"], json!({}));
    }

    #[test]
    fn the_sections_of_format_5_are_checked_as_cardano_config_does() {
        let with = |section: &str, value: Value| {
            let mut c = json!({ "Protocol": protocol() });
            c[section] = value;
            envelope(c)
        };
        for logic in [
            json!("V1"),
            json!({ "V2": {} }),
            json!({ "V2": { "MaxTxIdsToRequest": 1, "MaxUnacknowledgedTxIds": 65535 } }),
        ] {
            let r = read_envelope(&with("Network", json!({ "TxSubmissionLogic": logic })));
            assert!(r.unwrap().warnings.is_empty(), "{logic}");
        }
        for logic in [
            json!("V2"),
            json!({ "V1": {} }),
            json!({ "V2": 1 }),
            json!({ "V2": { "MaxTxIdsToRequest": 0 } }),
            json!({ "V2": { "MaxTxIdsToRequest": 1.5 } }),
            json!({ "V2": { "MaxUnacknowledgedTxIds": 65536 } }),
        ] {
            let e = err(with("Network", json!({ "TxSubmissionLogic": logic })));
            assert!(e.contains("TxSubmissionLogic"), "{logic}: {e}");
        }

        let r = read_envelope(&with("Peras", json!({ "PerasEnabled": false }))).unwrap();
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        let r = read_envelope(&with("Peras", json!({ "PerasEnabled": true }))).unwrap();
        assert!(r.warnings[0].contains("does not diffuse Peras"));
        let e = err(with("Peras", json!({ "PerasEnabled": "yes" })));
        assert!(e.contains("PerasEnabled: expected a boolean"), "{e}");

        let ages = |limits: Value| with("Leios", json!({ "AnnouncementAgeLimits": limits }));
        let r = read_envelope(&ages(json!({ "Send": 300, "Receive": 600.5 }))).unwrap();
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        for (limits, needle) in [
            (json!({ "Send": 300, "Receive": 300 }), "must exceed Send"),
            (json!({ "Send": -1, "Receive": 300 }), "Send: expected"),
            (json!({ "Send": 300 }), "Receive: expected"),
            (json!([300, 600]), "Send: expected"),
        ] {
            let e = err(ages(limits.clone()));
            assert!(e.contains(needle), "{limits}: {e}");
        }
        // The node's flat spelling.
        let e = err(envelope(json!({
            "Protocol": protocol(),
            "LeiosAnnouncementAgeLimits": { "Send": 2, "Receive": 1 }
        })));
        assert!(e.contains("must exceed Send"), "{e}");
    }

    #[test]
    fn requires_network_magic_is_an_enumeration() {
        let mut p = protocol();
        p["RequiresNetworkMagic"] = json!("RequiresMagic");
        assert!(read_envelope(&envelope(json!({ "Protocol": p.clone() }))).is_ok());
        p["RequiresNetworkMagic"] = json!("Magic");
        let e = err(envelope(json!({ "Protocol": p })));
        assert!(e.contains("RequiresNetworkMagic"), "{e}");
    }

    /// Every extension key is a real `NodeConfig` key, so none is silently dead.
    #[test]
    fn extension_keys_are_node_config_keys() {
        let serialised = serde_json::to_value(crate::config::NodeConfig::default()).unwrap();
        for key in DUGITE_EXTENSION_KEYS {
            assert!(
                serialised.get(*key).is_some(),
                "{key} is not a NodeConfig key"
            );
        }
    }

    #[test]
    fn the_mempool_sections_timeouts_reach_the_flat_form() {
        let env = read_envelope(&envelope(json!({
            "Protocol": protocol(),
            "Mempool": {
                "MempoolTimeoutSoft": 1.0,
                "MempoolTimeoutHard": 1.5,
                "MempoolTimeoutCapacity": 5.0,
                "CapacityBytesOverride": 1000
            },
        })))
        .unwrap();
        let flat = env.flat.as_object().unwrap();
        assert_eq!(flat["MempoolTimeoutSoft"], json!(1.0));
        assert_eq!(flat["MempoolTimeoutHard"], json!(1.5));
        assert_eq!(flat["MempoolTimeoutCapacity"], json!(5.0));
        assert!(
            !flat.contains_key("CapacityBytesOverride"),
            "the capacity override is the command line's"
        );
    }
}
