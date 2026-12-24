//! The `cardano-config` versioned envelope (cardano-node 11.2.x).
//!
//! cardano-node 11.2 reads its configuration through the `cardano-config`
//! library, whose published network configs are an **envelope**:
//!
//! ```json
//! { "$schema": "…", "Version": 2, "MinNodeVersion": "11.2.0",
//!   "Configuration": { "Consensus": {…}, "Protocol": {…}, "Storage": {…}, … } }
//! ```
//!
//! cardano-node 11.2.3 still reads the flat, pre-`cardano-config` form too. It
//! picks the dialect from the file itself: a top-level object with a
//! `Configuration` key is an envelope, read by `cardano-config` alone; anything
//! else is the legacy flat form, read by the node's own POM parser
//! (cardano-node 11.2.3 `cardano-node/src/Cardano/Node/Configuration/
//! CardanoConfigResolve.hs` L143-147 `classifyConfigurationFile`, L113-122
//! `buildNodeConfiguration`). [`is_envelope`] is that classifier.
//!
//! This module turns an envelope into the flat document
//! [`crate::config::NodeConfig`] deserialises, following `cardano-config`
//! 2.2.3.0, the version cardano-node 11.2.3 builds against
//! (`cardano-node.cabal` L130 `cardano-config ^>= 2.2.3`; source at
//! IntersectMBO/cardano-config 6ab54503e3ca). Every refusal here is one
//! `cardano-config` makes while parsing the file; see each function.
//!
//! What it does NOT do:
//! - It reads no genesis file. `cardano-config` reads and hash-checks the four
//!   era geneses while parsing (`File.hs` L326-343); dugite does the same in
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

/// The newest configuration format version `cardano-config` 2.2.3.0 reads.
///
/// `cardano-config` `Schema.hs` L372-373 `currentFormatVersion = 2`; it reads
/// every version up to and including it (L368-371) by migrating older ones.
pub const CURRENT_FORMAT_VERSION: i64 = 2;

/// The keys of the envelope itself, not of the configuration body.
/// `cardano-config` `Migrate.hs` L486-487 `envelopeAnnotations`.
const ENVELOPE_ANNOTATIONS: &[&str] = &["$schema", "Version", "MinNodeVersion", "Configuration"];

/// Each component section and the property names it owns. `cardano-config`
/// generates these from its codecs (`Schema.hs` L80-92 `rawComponentSchemas`,
/// L344-346 `componentPropertyNames`); this is the `properties` of each section
/// of `schemas/config.schema.json` at the pinned revision. Migration uses it to
/// move a flat key into the section that owns it.
const SECTIONS: &[(&str, &[&str])] = &[
    ("Storage", &["DatabasePath", "LedgerDB"]),
    ("Consensus", &["ConsensusMode", "LowLevelGenesisOptions"]),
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
            "TxSubmissionLogicVersion",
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
    (
        "Testing",
        &[
            "DijkstraGenesisFile",
            "DijkstraGenesisHash",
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
/// `cardano-config` `Migrate.hs` L492-501 `sectionRenames`.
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
/// `cardano-config` `Migrate.hs` L126-146 `renamedFields`.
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
];

/// `Migrate.hs` L151-152: a `"NoOverride"` value under either name is dropped.
const MEMPOOL_CAPACITY_OVERRIDE_KEYS: &[&str] =
    &["MempoolCapacityBytesOverride", "CapacityBytesOverride"];

/// The lower-cased `AcceptedConnectionsLimit` sub-keys, `(old, new)`,
/// rewritten only inside that object. `Migrate.hs` L158-163. dugite's flat
/// form reads the old (lower-cased) names.
const ACCEPTED_CONNECTIONS_LIMIT_FIELDS: &[(&str, &str)] = &[
    ("hardLimit", "HardLimit"),
    ("softLimit", "SoftLimit"),
    ("delay", "Delay"),
];

/// Removed fields, dropped at any depth (`Protocol` only when it is not an
/// object, since it is also a section). `Migrate.hs` L181-191, L226-228.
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
/// `Migrate.hs` L346-355 `tracingLegacyKeys`.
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
/// `Migrate.hs` L363-374 `tracingObsoleteKeys`.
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

/// The four era geneses every configuration must name, with the hash key that
/// pins each. In an envelope both keys of every pair are required:
/// `cardano-config` `Protocol.hs` L52-59 `hashedGenesisObjectCodec` (two
/// `requiredFieldWith`s) used at L152-155.
pub const REQUIRED_GENESIS: &[(&str, &str)] = &[
    ("ByronGenesisFile", "ByronGenesisHash"),
    ("ShelleyGenesisFile", "ShelleyGenesisHash"),
    ("AlonzoGenesisFile", "AlonzoGenesisHash"),
    ("ConwayGenesisFile", "ConwayGenesisHash"),
];

/// An envelope, read.
#[derive(Debug, Clone)]
pub struct Envelope {
    /// The format version the document declared (1 when it declared none).
    pub version: i64,
    /// The `MinNodeVersion` annotation. cardano-node 11.2.3 only checks that
    /// it is a string (`Merge.hs` L226-236); nothing compares it with the
    /// node's version (`File.hs` L134-143: "Purely informational here").
    pub min_node_version: Option<String>,
    /// The flat document `NodeConfig` deserialises.
    pub flat: Value,
    /// Non-fatal findings, as `cardano-config` reports them (`Lint.hs` L26-56).
    pub warnings: Vec<String>,
}

/// Whether `doc` is a `cardano-config` envelope: an object with a top-level
/// `Configuration` key. cardano-node 11.2.3 `CardanoConfigResolve.hs` L143-147.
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
             format versions up to {CURRENT_FORMAT_VERSION} (cardano-node 11.2), so it \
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
    read_network(&configuration, &mut flat);
    read_mempool(&configuration, &mut flat);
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

/// `cardano-config` `Migrate.hs` L201-247 `renameLegacy`: rewrite renamed keys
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

/// `Migrate.hs` L251-254 `renameTopKeys`: `KM.fromList` over the keys in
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

/// `cardano-config` `Migrate.hs` L378-478 `reshape`, returning the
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
    // name a separate file. `Migrate.hs` L108-116 `renderMigrationError`.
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
        } else {
            (section_of(k), k)
        };
        match owner {
            Some(owner) => {
                let mut nested = Map::new();
                nested.insert(target.to_string(), v);
                insert_with_merge(&mut configuration, owner.to_string(), Value::Object(nested));
            }
            None => insert_with_merge(&mut configuration, k.to_string(), v),
        }
    }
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
/// The four era geneses are REQUIRED, each with its hash (L52-59, L152-155).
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
             each of the Byron, Shelley, Alonzo and Conway genesis files together with the \
             hash pinning it; without them the node has no genesis and no network identity",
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
    copy_keys(
        consensus,
        &["ConsensusMode", "LowLevelGenesisOptions"],
        flat,
    );
    Ok(())
}

/// The `Network` section, under the flat names dugite reads. The deadline
/// targets gained a `Deadline` prefix in the envelope (`Migrate.hs` L137-143),
/// and the `AcceptedConnectionsLimit` sub-keys were capitalised (L158-163).
fn read_network(configuration: &Map<String, Value>, flat: &mut Map<String, Value>) {
    let Some(network) = section(configuration, "Network") else {
        return;
    };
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

/// The `Testing` section. `cardano-config` `Testing.hs` L53-103, L112-123.
///
/// The Dijkstra genesis is coupled to `ExperimentalHardForksEnabled`: a file
/// without its hash (or a hash without its file) is refused at parse
/// (`Protocol.hs` L65-79 `optionalHashedGenesisObjectCodec`); the flag set
/// without a file is refused at resolution (`Testing.hs` L112-121
/// `finalizeTesting`); and with the flag off the file is "passed over in
/// silence: the file is not opened" (`File.hs` L349-359), so it is not mapped.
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
    let has_file = testing.contains_key("DijkstraGenesisFile");
    let has_hash = testing.contains_key("DijkstraGenesisHash");
    match (has_file, has_hash) {
        (true, false) => {
            bail!("DijkstraGenesisHash is required when DijkstraGenesisFile is provided")
        }
        (false, true) => bail!("DijkstraGenesisHash was given without DijkstraGenesisFile"),
        _ => {}
    }
    let enabled = match testing.get("ExperimentalHardForksEnabled") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(other) => {
            bail!("Testing.ExperimentalHardForksEnabled: expected a boolean, got {other}")
        }
    };
    if enabled {
        if !has_file {
            bail!(
                "ExperimentalHardForksEnabled is true, so Testing must also give a \
                 DijkstraGenesisFile (with its DijkstraGenesisHash); add them, or set \
                 ExperimentalHardForksEnabled to false"
            );
        }
        copy_keys(
            testing,
            &["DijkstraGenesisFile", "DijkstraGenesisHash"],
            flat,
        );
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
        })
    }

    fn envelope(configuration: Value) -> Value {
        json!({ "Version": 2, "Configuration": configuration })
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
        assert!(v2.warnings.is_empty(), "{:?}", v2.warnings);

        for (version, needle) in [
            (json!(3), "unsupported configuration version: 3"),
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
    fn dijkstra_genesis_is_coupled_to_the_experimental_flag() {
        let with = |testing: Value| envelope(json!({ "Protocol": protocol(), "Testing": testing }));
        // Off: the file is passed over, not read.
        let off = read_envelope(&with(json!({
            "DijkstraGenesisFile": "d.json", "DijkstraGenesisHash": "ee"
        })))
        .unwrap();
        assert!(!off
            .flat
            .as_object()
            .unwrap()
            .contains_key("DijkstraGenesisFile"));
        // On: mapped.
        let on = read_envelope(&with(json!({
            "ExperimentalHardForksEnabled": true,
            "DijkstraGenesisFile": "d.json", "DijkstraGenesisHash": "ee"
        })))
        .unwrap();
        assert_eq!(on.flat["DijkstraGenesisFile"], "d.json");
        // On without a file, or a file without its hash: refused.
        let e = err(with(json!({ "ExperimentalHardForksEnabled": true })));
        assert!(e.contains("must also give a DijkstraGenesisFile"), "{e}");
        let e = err(with(json!({ "DijkstraGenesisFile": "d.json" })));
        assert!(e.contains("DijkstraGenesisHash is required"), "{e}");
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
