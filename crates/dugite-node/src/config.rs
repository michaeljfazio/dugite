use anyhow::{Context, Result};
use dugite_primitives::block::ProtocolVersion;
use dugite_primitives::network::NetworkId;
use dugite_storage::StorageConfigJson;
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use std::path::Path;

pub use crate::genesis::byron_genesis_hash;

/// Consensus protocol mode.
///
/// Matches cardano-node's `ConsensusMode`:
/// - `PraosMode`: Standard Ouroboros Praos operation.
/// - `GenesisMode`: Enables Ouroboros Genesis for trustless bulk sync.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConsensusMode {
    /// Standard Ouroboros Praos operation.
    ///
    /// JSON: `"PraosMode"` — the cardano-node 11.0.1 canonical spelling.
    /// `Cardano.Network.ConsensusMode`'s `FromJSON` accepts EXACTLY
    /// `["GenesisMode", "PraosMode"]` (confirmed against a real cardano-node
    /// 11.0.1 binary: feeding it `"Praos"` or `"Genesis"` fails with
    /// `expected one of the tags ["GenesisMode","PraosMode"], but found tag
    /// "Genesis"` — there is no short form upstream at all). `"Praos"` is
    /// kept here as a dugite-only legacy alias for backward compatibility
    /// with configs already written against the earlier (wrong) belief that
    /// it was cardano-node's canonical spelling.
    #[default]
    #[serde(rename = "PraosMode", alias = "Praos")]
    PraosMode,
    /// Ouroboros Genesis for trustless bulk sync from untrusted peers.
    ///
    /// JSON: `"GenesisMode"` (cardano-node 11.0.1 canonical — see
    /// `PraosMode`'s doc for how this was verified). `"Genesis"` is a
    /// dugite-only legacy alias, same reasoning as `PraosMode`'s `"Praos"`.
    #[serde(rename = "GenesisMode", alias = "Genesis")]
    GenesisMode,
}

impl ConsensusMode {
    /// Lower-case string identifier matching the dugite-node `--consensus-mode`
    /// CLI flag values (`"praos"` / `"genesis"`).
    pub fn as_runtime_str(self) -> &'static str {
        match self {
            ConsensusMode::PraosMode => "praos",
            ConsensusMode::GenesisMode => "genesis",
        }
    }
}

/// Low-level Ouroboros Genesis tuning knobs.
///
/// Mirrors cardano-node's `LowLevelGenesisOptions` config object, parsed into
/// `GenesisConfigFlags` (ouroboros-consensus `Ouroboros.Consensus.Node.Genesis`).
/// Field names and defaults are byte-for-byte those of cardano-node 11.0.1
/// (`Cardano.Node.Orphans` `FromJSON GenesisConfigFlags`):
///
/// ```json
/// { "EnableCSJ": true, "EnableLoEAndGDD": true, "EnableLoP": true,
///   "BlockFetchGracePeriod": 10, "BucketCapacity": 100000,
///   "BucketRate": 500, "CSJJumpSize": 4320, "GDDRateLimit": 1.0 }
/// ```
///
/// Only consulted when `ConsensusMode` is `Genesis` (Praos mode is
/// `disableGenesisConfig`: every subsystem off).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LowLevelGenesisOptions {
    /// Enable ChainSync Jumping (`gcfEnableCSJ`, default true).
    #[serde(rename = "EnableCSJ", default = "default_true")]
    pub enable_csj: bool,
    /// Enable the Limit on Eagerness + Genesis Density Disconnection
    /// (`gcfEnableLoEAndGDD`, default true).
    #[serde(rename = "EnableLoEAndGDD", default = "default_true")]
    pub enable_loe_and_gdd: bool,
    /// Enable the Limit on Patience leaky bucket (`gcfEnableLoP`, default true).
    #[serde(rename = "EnableLoP", default = "default_true")]
    pub enable_lop: bool,
    /// BlockFetch bulk-sync grace period in seconds before rotating a
    /// starving peer (`gcfBlockFetchGracePeriod`; upstream default 10 s).
    #[serde(rename = "BlockFetchGracePeriod", default)]
    pub block_fetch_grace_period_secs: Option<f64>,
    /// LoP bucket capacity in tokens (`gcfBucketCapacity`; default 100 000).
    #[serde(rename = "BucketCapacity", default)]
    pub bucket_capacity: Option<u64>,
    /// LoP bucket leak rate in tokens/second (`gcfBucketRate`; default 500).
    #[serde(rename = "BucketRate", default)]
    pub bucket_rate: Option<u64>,
    /// CSJ jump size in slots (`gcfCSJJumpSize`; default 2*2160 = 4320, the
    /// Byron forecast range).
    #[serde(rename = "CSJJumpSize", default)]
    pub csj_jump_size: Option<u64>,
    /// Minimum seconds between GDD evaluations (`gcfGDDRateLimit`; default 1.0).
    #[serde(rename = "GDDRateLimit", default)]
    pub gdd_rate_limit_secs: Option<f64>,
    /// Minimum wall-clock seconds between epoch-boundary ledger snapshots
    /// during genesis bulk sync (catch-up mode).  Defaults to 1800 s (30 min).
    /// Raising this reduces snapshot I/O during fast bulk sync; lowering it
    /// increases the rollback blast radius on unexpected shutdown.
    /// See issue #747.  Dugite-specific — not a cardano-node config key.
    #[serde(rename = "SnapshotMinIntervalBulkSync", default)]
    pub snapshot_min_interval_bulk_sync_secs: Option<f64>,
}

fn default_true() -> bool {
    true
}

impl Default for LowLevelGenesisOptions {
    fn default() -> Self {
        LowLevelGenesisOptions {
            enable_csj: true,
            enable_loe_and_gdd: true,
            enable_lop: true,
            block_fetch_grace_period_secs: None,
            bucket_capacity: None,
            bucket_rate: None,
            csj_jump_size: None,
            gdd_rate_limit_secs: None,
            snapshot_min_interval_bulk_sync_secs: None,
        }
    }
}

impl LowLevelGenesisOptions {
    /// `gbfcGracePeriod` with the `mkGenesisConfig` default applied (10 s).
    pub fn effective_block_fetch_grace_period_secs(&self) -> f64 {
        self.block_fetch_grace_period_secs.unwrap_or(10.0)
    }

    /// `csbcCapacity` with the upstream default applied (100 000 tokens).
    pub fn effective_bucket_capacity(&self) -> u64 {
        self.bucket_capacity.unwrap_or(100_000)
    }

    /// `csbcRate` with the upstream default applied (500 tokens/s).
    pub fn effective_bucket_rate(&self) -> u64 {
        self.bucket_rate.unwrap_or(500)
    }

    /// `csjcJumpSize` with the upstream default applied (4320 slots).
    pub fn effective_csj_jump_size(&self) -> u64 {
        self.csj_jump_size.unwrap_or(2 * 2160)
    }

    /// `lgpGDDRateLimit` with the upstream default applied (1.0 s).
    pub fn effective_gdd_rate_limit_secs(&self) -> f64 {
        self.gdd_rate_limit_secs.unwrap_or(1.0)
    }

    /// Minimum seconds between epoch-boundary snapshots during bulk sync.
    /// Default 1800 s (30 min).  Issue #747.
    pub fn effective_snapshot_min_interval_bulk_sync_secs(&self) -> f64 {
        self.snapshot_min_interval_bulk_sync_secs.unwrap_or(1800.0)
    }
}

/// Resolve the effective consensus mode (#535).
///
/// Precedence: explicit CLI flag (`--consensus-mode`) wins; otherwise the
/// JSON config field `ConsensusMode` is canonical (mirroring cardano-node).
///
/// Returns `(mode, source)` where `source` is `"cli"` or `"config"` for the
/// startup log line — operators must be able to see which source won.
///
/// Invalid CLI values (anything other than `"praos"` / `"genesis"`) are
/// rejected by `clap`'s `value_parser` before reaching this function.
pub fn resolve_consensus_mode(
    cli: Option<&str>,
    config: ConsensusMode,
) -> (&'static str, &'static str) {
    match cli {
        Some("genesis") => ("genesis", "cli"),
        Some("praos") => ("praos", "cli"),
        Some(_) => (config.as_runtime_str(), "config"),
        None => (config.as_runtime_str(), "config"),
    }
}

/// Resolve the effective UTxO RPC config from CLI + JSON config —
/// issue #672.
///
/// Precedence (highest first):
///   1. `--no-rpc` → server disabled (returns `None`).
///   2. `--rpc-host` / `--rpc-port` set → server enabled, CLI values
///      override config values.
///   3. `config.rpc.enabled` true → server enabled with the config-file
///      values.
///   4. Otherwise → server disabled (returns `None`).
///
/// Returns the constructed `dugite_rpc::RpcConfig` ready to hand to
/// [`dugite_rpc::RpcServer::start`], or `None` if the server should not
/// start.
pub fn resolve_rpc(
    no_rpc: bool,
    cli_host: Option<&str>,
    cli_port: Option<u16>,
    config: Option<&RpcConfigJson>,
) -> Result<Option<dugite_rpc::RpcConfig>, String> {
    if no_rpc {
        return Ok(None);
    }

    // CLI presence forces enable; otherwise fall back to config.enabled.
    let cli_present = cli_host.is_some() || cli_port.is_some();
    let cfg_enabled = config.map(|c| c.enabled).unwrap_or(false);
    if !cli_present && !cfg_enabled {
        return Ok(None);
    }

    let mut out = dugite_rpc::RpcConfig::default();

    if let Some(cfg) = config {
        if let Some(ref addr) = cfg.listen_addr {
            out.bind = addr
                .parse::<std::net::IpAddr>()
                .map_err(|e| format!("Rpc.ListenAddr is not a valid IP address: {e}"))?;
        }
        if let Some(p) = cfg.port {
            out.port = p;
        }
        if let Some(n) = cfg.max_concurrent_streams {
            out.max_concurrent_streams = n;
        }
        // Zero would be a server that serves nobody.
        for (key, value, limit) in [
            (
                "MaxConnections",
                cfg.max_connections,
                &mut out.max_connections,
            ),
            (
                "MaxConnectionsPerAddress",
                cfg.max_connections_per_address,
                &mut out.max_connections_per_address,
            ),
        ] {
            match value {
                Some(0) => return Err(format!("Rpc.{key} must be at least 1")),
                Some(n) => *limit = n,
                None => {}
            }
        }
        if let Some(n) = cfg.stream_buffer_size {
            out.stream_buffer = n;
        }
        if let Some(b) = cfg.reflection_enabled {
            out.reflection_enabled = b;
        }
        if let Some(b) = cfg.web_enabled {
            out.web_enabled = b;
        }
        if let Some(b) = cfg.alpha_enabled {
            out.alpha_enabled = b;
        }
        if let Some(ref tls) = cfg.tls {
            out.tls = Some(dugite_rpc::RpcTlsConfig {
                cert_path: tls.cert_path.clone(),
                key_path: tls.key_path.clone(),
            });
        }
    }

    if let Some(host) = cli_host {
        out.bind = host
            .parse::<std::net::IpAddr>()
            .map_err(|e| format!("--rpc-host is not a valid IP address: {e}"))?;
    }
    if let Some(port) = cli_port {
        out.port = port;
    }

    Ok(Some(out))
}

/// Inbound connection limits (matches Haskell AcceptedConnectionsLimit).
///
/// Haskell's hand-written `FromJSON` instance uses short keys (`hardLimit`,
/// `softLimit`, `delay`).  We expose those as the primary names and accept the
/// old long camelCase names as aliases for backward compatibility.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct AcceptedConnectionsLimit {
    /// Refuse new inbound connections beyond this count.
    #[serde(
        alias = "acceptedConnectionsHardLimit",
        rename = "hardLimit",
        default = "default_hard_limit"
    )]
    pub hard_limit: u32,
    /// Start delaying new connections at this count.
    #[serde(
        alias = "acceptedConnectionsSoftLimit",
        rename = "softLimit",
        default = "default_soft_limit"
    )]
    pub soft_limit: u32,
    /// Max delay in seconds applied to connections above soft limit.
    #[serde(
        alias = "acceptedConnectionsDelay",
        rename = "delay",
        default = "default_conn_delay"
    )]
    pub delay: f64,
}

/// Refuse a flat configuration whose `AcceptedConnectionsLimit` leaves a member out.
///
/// cardano-node 11.2.4 reads the flat form with ouroboros-network's instance
/// (`POM.hs` L377, `v .:? "AcceptedConnectionsLimit"`; ouroboros-network 2.1.1.0
/// `OrphanInstances.hs` L303-308):
/// ```haskell
/// parseJSON = withObject "AcceptedConnectionsLimit" $ \v ->
///   AcceptedConnectionsLimit <$> v .: "hardLimit" <*> v .: "softLimit" <*> v .: "delay"
/// ```
/// so the key may be absent, but an object must give all three. An enveloped file
/// may leave members to the defaults (cardano-config 2.2.3.0 `File/Network.hs`,
/// `optionalFieldStrict`), and is not checked here.
///
/// A member counts as given under its older long name too, which dugite reads and
/// cardano-node does not (the serde aliases of [`AcceptedConnectionsLimit`]).
/// Anything that is not an object is left to the type's own error.
fn require_every_accepted_connections_limit(doc: &serde_json::Value) -> Result<()> {
    let Some(limit) = doc
        .get("AcceptedConnectionsLimit")
        .and_then(|v| v.as_object())
    else {
        return Ok(());
    };
    let missing: Vec<&str> = [
        ("hardLimit", "acceptedConnectionsHardLimit"),
        ("softLimit", "acceptedConnectionsSoftLimit"),
        ("delay", "acceptedConnectionsDelay"),
    ]
    .into_iter()
    .filter(|(name, older)| !limit.contains_key(*name) && !limit.contains_key(*older))
    .map(|(name, _)| name)
    .collect();
    if !missing.is_empty() {
        anyhow::bail!(
            "AcceptedConnectionsLimit does not give {}: in a flat configuration file it must \
             give hardLimit, softLimit and delay, as cardano-node requires. (Leave the key \
             out for the defaults; a cardano-config enveloped file may give some of them.)",
            missing.join(", ")
        );
    }
    Ok(())
}

impl Default for AcceptedConnectionsLimit {
    fn default() -> Self {
        Self {
            hard_limit: 512,
            soft_limit: 384,
            delay: 5.0,
        }
    }
}

/// Diffusion mode — controls whether the node accepts inbound N2N connections.
///
/// Matches cardano-node's `DiffusionMode` config field:
/// - `InitiatorAndResponder` (default): full P2P mode — opens listening port
///   and accepts inbound connections.
/// - `InitiatorOnly`: node only makes outbound connections, never listens for
///   inbound.  Advertises `initiator_only = true` in the N2N handshake so
///   remote peers do not attempt reverse connections.  For a node that only
///   follows the chain, never for a block producer: relays cannot fetch its
///   blocks (see `node::forging_control::warn_if_initiator_only`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffusionMode {
    /// Only initiate outbound connections (a node that only follows the chain).
    InitiatorOnly,
    /// Both initiate outbound and accept inbound connections (relay, block producer).
    #[default]
    InitiatorAndResponder,
}

impl fmt::Display for DiffusionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InitiatorOnly => write!(f, "InitiatorOnly"),
            Self::InitiatorAndResponder => write!(f, "InitiatorAndResponder"),
        }
    }
}

/// Node configuration (compatible with cardano-node config format)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct NodeConfig {
    /// Network identifier
    #[serde(default = "default_network")]
    pub network: NetworkId,

    /// Network magic number
    #[serde(default)]
    pub network_magic: Option<u64>,

    /// Protocol parameters (can be a string like "Cardano" or a struct)
    #[serde(default, deserialize_with = "deserialize_protocol")]
    pub protocol: Protocol,

    /// RequiresNetworkMagic at top level (guild/newer configs)
    #[serde(default)]
    pub requires_network_magic: Option<String>,

    /// Shelley genesis file path
    #[serde(default)]
    pub shelley_genesis_file: Option<String>,

    /// Byron genesis file path
    #[serde(default)]
    pub byron_genesis_file: Option<String>,

    /// Alonzo genesis file path
    #[serde(default)]
    pub alonzo_genesis_file: Option<String>,

    /// Conway genesis file path
    #[serde(default)]
    pub conway_genesis_file: Option<String>,

    /// Dijkstra genesis file path (post-Conway HFC; carries pparams 34-37).
    ///
    /// Mirrors cardano-node's `DijkstraGenesisFile` config field. Parsed
    /// via `dugite_primitives::genesis::DijkstraGenesis`; not yet wired
    /// into runtime ledger rules (issue #462 Phase 6 — parse only).
    #[serde(default)]
    pub dijkstra_genesis_file: Option<String>,

    /// Expected Blake2b-256 hash of the Byron genesis file (hex string)
    #[serde(default)]
    pub byron_genesis_hash: Option<String>,

    /// Expected Blake2b-256 hash of the Shelley genesis file (hex string)
    #[serde(default)]
    pub shelley_genesis_hash: Option<String>,

    /// Expected Blake2b-256 hash of the Alonzo genesis file (hex string)
    #[serde(default)]
    pub alonzo_genesis_hash: Option<String>,

    /// Expected Blake2b-256 hash of the Conway genesis file (hex string)
    #[serde(default)]
    pub conway_genesis_hash: Option<String>,

    /// Expected Blake2b-256 hash of the Dijkstra genesis file (hex string).
    ///
    /// Mirrors cardano-node's `DijkstraGenesisHash` config field.
    #[serde(default)]
    pub dijkstra_genesis_hash: Option<String>,

    /// Diffusion mode — controls inbound connection acceptance.
    ///
    /// `"InitiatorAndResponder"` (default): relays and block producers, accepts inbound.
    /// `"InitiatorOnly"`: outbound only, for a node that only follows the chain.
    /// Matches cardano-node's `DiffusionMode` config field.
    #[serde(default)]
    pub diffusion_mode: DiffusionMode,

    /// Enable peer sharing mini-protocol (default: `None` = auto).
    ///
    /// When `None`, peer sharing is automatically disabled for block producers
    /// (when `--shelley-kes-key` is provided) and enabled for relays — matching
    /// the Haskell cardano-node default behaviour.  Set explicitly to override.
    #[serde(default)]
    pub peer_sharing: Option<bool>,

    /// Target number of root peers (default: 60, matching cardano-node).
    ///
    /// Validated at startup and exported as a Prometheus gauge. Note: dugite's
    /// governor maintains root-peer connectivity via per-local-root-group
    /// warm/hot valency (`LocalRootGroupTarget`) rather than this aggregate
    /// target, so changing it affects validation/metrics, not the per-group
    /// connection policy.
    #[serde(default = "default_root_peers")]
    pub target_number_of_root_peers: usize,

    /// Target number of active peers (default: 20, matching cardano-node)
    #[serde(default = "default_active_peers")]
    pub target_number_of_active_peers: usize,

    /// Target number of established peers (default: 30, matching cardano-node)
    #[serde(default = "default_established_peers")]
    pub target_number_of_established_peers: usize,

    /// Target number of known peers (default: 150, matching cardano-node)
    #[serde(default = "default_known_peers")]
    pub target_number_of_known_peers: usize,

    /// Target number of active big ledger peers (default: 5, matching cardano-node)
    #[serde(default = "default_active_big_ledger_peers")]
    pub target_number_of_active_big_ledger_peers: usize,

    /// Target number of established big ledger peers (default: 10, matching cardano-node)
    #[serde(default = "default_established_big_ledger_peers")]
    pub target_number_of_established_big_ledger_peers: usize,

    /// Target number of known big ledger peers (default: 15, matching cardano-node).
    ///
    /// Validated at startup and exported as a Prometheus gauge. Note: dugite
    /// caps the known peer set as a whole via `target_number_of_known_peers`
    /// (`max_cold`) and does not enforce a separate known-big-ledger-peer cap —
    /// BLPs are scarce and selectively forgetting them would harm Genesis sync.
    #[serde(default = "default_known_big_ledger_peers")]
    pub target_number_of_known_big_ledger_peers: usize,

    /// Trace options
    #[serde(default)]
    pub trace_options: TraceOptions,

    /// Minimum severity for logging
    #[serde(default = "default_min_severity")]
    pub min_severity: String,

    /// Tracing filter directive in `tracing_subscriber::EnvFilter` syntax
    /// (e.g. `"info,dugite_network=trace,dugite_consensus=debug"`).
    ///
    /// If set, this overrides the global level on **SIGHUP reload** (#473) —
    /// operators can edit the config file at runtime, send `SIGHUP`, and the
    /// per-subsystem trace verbosity is reloaded without a process restart.
    ///
    /// If absent, the initial `--log-level` CLI flag value remains in effect.
    /// The initial process startup does not yet read this field; only SIGHUP
    /// applies it. (Operators wanting startup-time effect can pass the same
    /// directive via the `RUST_LOG` env var, which is honoured by `--log-level`.)
    #[serde(default)]
    pub log_directive: Option<String>,

    /// Prometheus metrics port.
    ///
    /// When set to 0 the metrics server is disabled.  The CLI flag
    /// `--metrics-port` takes precedence over this field; the CLI flag
    /// `--no-metrics` forces the port to 0 regardless of this value.
    /// If neither the CLI flag nor this field is present the node falls back
    /// to 12796 (deliberately offset from cardano-node's 12798 so a dugite
    /// node can run alongside a cardano-node without a Prometheus port clash).
    #[serde(default)]
    pub metrics_port: Option<u16>,

    /// The address the metrics server listens on, see [`resolve_metrics_host`].
    #[serde(default)]
    pub metrics_host: Option<String>,

    /// Master switch for the Prometheus metrics endpoint, matching
    /// cardano-node's `TurnOnLogMetrics`.
    ///
    /// When `false`, the metrics server is not started regardless of
    /// `MetricsPort` — equivalent to setting the port to 0. An explicit
    /// `--metrics-port` CLI flag still wins (operator override), but the
    /// config-file `MetricsPort` does not re-enable a server disabled here.
    /// Defaults to `true` so existing configs keep metrics on.
    #[serde(default = "default_turn_on_log_metrics")]
    pub turn_on_log_metrics: bool,

    /// Storage configuration (optional overrides for storage profiles)
    #[serde(default)]
    pub storage: Option<StorageConfigJson>,

    /// UTxO RPC (gRPC) server configuration — issue #672.
    ///
    /// `None` (or absent) leaves the RPC server disabled. When present
    /// the `Enabled` field gates startup; CLI flags `--no-rpc`,
    /// `--rpc-host`, `--rpc-port` override. See `resolve_rpc()` for the
    /// full precedence table.
    #[serde(default)]
    pub rpc: Option<RpcConfigJson>,

    /// Governor churn interval during normal (caught-up) operation, in seconds.
    ///
    /// Controls how often the governor rotates a random subset of peers to
    /// ensure the node does not become permanently attached to the same set.
    /// Matches cardano-node default of 3300 s (55 minutes).
    #[serde(default = "default_churn_interval_normal_secs")]
    pub churn_interval_normal_secs: u64,

    /// Governor churn interval during syncing, in seconds.
    ///
    /// Faster rotation while syncing so that the node can quickly shed
    /// unresponsive peers.  Matches cardano-node default of 900 s (15 minutes).
    #[serde(default = "default_churn_interval_sync_secs")]
    pub churn_interval_sync_secs: u64,

    /// Enable experimental hard fork transitions (default: false).
    ///
    /// When true, the node signals `ProtVer 11 0` in forged block headers,
    /// advertising readiness for the next major protocol version (Dijkstra era).
    /// When false (default), the node signals `ProtVer 10 8` — the maximum
    /// Conway-era protocol version supported by this software release.
    ///
    /// Matches cardano-node's `ExperimentalHardForksEnabled` config field.
    /// Must remain false on mainnet unless instructed otherwise.
    #[serde(default)]
    pub experimental_hard_forks_enabled: bool,

    /// cardano-node `StartAsNonProducingNode` (default false).
    ///
    /// When true the node does not forge, even with block-producer
    /// credentials. cardano-config 2.2.3.0 `File/Protocol.hs` L156-162:
    /// "true suppresses block production even with credentials present".
    /// cardano-node 11.2.3 `Run.hs` L262-266 starts with
    /// `DisabledBlockForging` when it is set. The credentials are still
    /// loaded and checked, so a broken key file is still refused. It applies at
    /// startup only: a SIGHUP enables forging (see `node::forging_control`).
    #[serde(default)]
    pub start_as_non_producing_node: bool,

    /// cardano-node `TestShelleyHardForkAtEpoch` (`TriggerHardForkAtEpoch`).
    #[serde(default)]
    pub test_shelley_hard_fork_at_epoch: Option<u64>,

    /// cardano-node `TestAllegraHardForkAtEpoch` (`TriggerHardForkAtEpoch`).
    #[serde(default)]
    pub test_allegra_hard_fork_at_epoch: Option<u64>,

    /// cardano-node `TestMaryHardForkAtEpoch` (`TriggerHardForkAtEpoch`).
    #[serde(default)]
    pub test_mary_hard_fork_at_epoch: Option<u64>,

    /// cardano-node `TestAlonzoHardForkAtEpoch` (`TriggerHardForkAtEpoch`).
    #[serde(default)]
    pub test_alonzo_hard_fork_at_epoch: Option<u64>,

    /// cardano-node `TestBabbageHardForkAtEpoch` (`TriggerHardForkAtEpoch`).
    #[serde(default)]
    pub test_babbage_hard_fork_at_epoch: Option<u64>,

    /// cardano-node `TestConwayHardForkAtEpoch` (`TriggerHardForkAtEpoch`).
    #[serde(default)]
    pub test_conway_hard_fork_at_epoch: Option<u64>,

    /// cardano-node `TestDijkstraHardForkAtEpoch` (`TriggerHardForkAtEpoch`).
    #[serde(default)]
    pub test_dijkstra_hard_fork_at_epoch: Option<u64>,

    /// Consensus protocol mode (`"PraosMode"` or `"GenesisMode"`).
    #[serde(default)]
    pub consensus_mode: ConsensusMode,

    /// Low-level Ouroboros Genesis tuning (cardano-node
    /// `LowLevelGenesisOptions`). Only consulted in Genesis mode; absent ⇒
    /// upstream defaults (`defaultGenesisConfigFlags`).
    #[serde(default)]
    pub low_level_genesis_options: Option<LowLevelGenesisOptions>,

    /// Path to a lightweight-checkpoints JSON file (cardano-node
    /// `CheckpointsFile`): `{"checkpoints":[{"blockNo":N,"hash":hex},...]}`.
    /// Resolved relative to the config file's directory. Checkpoints are
    /// enforced for every header in both consensus modes.
    #[serde(rename = "CheckpointsFile", default)]
    pub checkpoints_file: Option<String>,

    /// Optional Blake2b-256 hex of the checkpoints file bytes
    /// (`CheckpointsFileHash`); a mismatch is a fatal startup error.
    #[serde(rename = "CheckpointsFileHash", default)]
    pub checkpoints_file_hash: Option<String>,

    // ── Genesis mode sync targets ──────────────────────────────────────
    /// Active peers during Genesis bulk sync (default: 5, matching cardano-node).
    #[serde(default = "default_sync_active_peers")]
    pub sync_target_number_of_active_peers: usize,
    /// Established peers during Genesis bulk sync (default: 10, matching cardano-node).
    #[serde(default = "default_sync_established_peers")]
    pub sync_target_number_of_established_peers: usize,
    /// Known peers during Genesis bulk sync (default: 150, matching cardano-node).
    #[serde(default = "default_sync_known_peers")]
    pub sync_target_number_of_known_peers: usize,
    /// Root peers during Genesis bulk sync (default: 0).
    #[serde(default)]
    pub sync_target_number_of_root_peers: usize,
    /// Active big ledger peers during Genesis bulk sync (default: 30).
    #[serde(default = "default_sync_active_blp")]
    pub sync_target_number_of_active_big_ledger_peers: usize,
    /// Established big ledger peers during Genesis bulk sync (default: 40, matching cardano-node).
    #[serde(default = "default_sync_established_blp")]
    pub sync_target_number_of_established_big_ledger_peers: usize,
    /// Known big ledger peers during Genesis bulk sync (default: 100).
    #[serde(default = "default_sync_known_blp")]
    pub sync_target_number_of_known_big_ledger_peers: usize,
    /// Pause sync if active BLPs drop below this (Genesis safety gate, default: 5).
    #[serde(default = "default_min_blp_trusted")]
    pub min_big_ledger_peers_for_trusted_state: usize,

    // ── Connection management ──────────────────────────────────────────
    /// Inbound connection limits (hard/soft/delay).
    #[serde(default)]
    pub accepted_connections_limit: Option<AcceptedConnectionsLimit>,
    /// How long a peer that connected to us may leave the connection unused, at
    /// its start or after its last mini-protocol ended, before it is closed
    /// (seconds).
    #[serde(default = "default_protocol_idle_timeout")]
    pub protocol_idle_timeout: f64,
    /// How long a peer we demoted to cold is not dialled again after its
    /// connection is closed (seconds), as cardano-node's connection manager
    /// holds it in `TerminatingState`. Unless the peer dials us first.
    #[serde(default = "default_time_wait_timeout")]
    pub time_wait_timeout: f64,
    /// How long the TxSubmission2 server waits, after a peer's `MsgInit`, before it asks
    /// that peer for its first transaction ids (seconds). cardano-node's key of the same
    /// name (`POM.hs` L420-423 of 11.2.4); absent or `null`, the default is 60 seconds
    /// (`defaultTxSubmissionInitDelay`). It holds for every peer, in every consensus mode.
    #[serde(default)]
    pub tx_submission_init_delay: Option<f64>,
    /// Outbound governor poll interval (seconds).
    ///
    /// Accepted for cardano-node config-file compatibility but NOT currently
    /// enforced: the governor runs on a fixed, tuned 2 s tick. Reserved.
    #[serde(default = "default_egress_poll_interval")]
    pub egress_poll_interval: f64,
    /// ChainSync-specific idle timeout (seconds).
    ///
    /// Accepted for cardano-node config-file compatibility but NOT currently
    /// enforced: dugite uses a randomized timeout between Haskell's
    /// `minChainSyncTimeout` / `maxChainSyncTimeout` bounds (a fixed override
    /// would defeat that). Reserved for a future release.
    #[serde(default)]
    pub chain_sync_idle_timeout: Option<f64>,

    // ── Inbound rate limiting (G1) ─────────────────────────────────────
    /// How many inbound N2N connections one IPv4 address, or one IPv6 /64, may open
    /// within 60 seconds.
    ///
    /// 0 is no limit. Addresses of local roots are exempt. cardano-node has no
    /// such limit.
    #[serde(default = "default_per_ip_rate_limit_n2n")]
    pub per_ip_rate_limit_n2n: usize,

    /// How many inbound N2N connections one IPv4 address, or one IPv6 /64, may
    /// hold at the same time.
    ///
    /// 0 is no limit. Addresses of local roots are exempt. cardano-node has no
    /// such limit.
    #[serde(default = "default_max_inbound_per_ip")]
    pub max_inbound_per_ip: usize,

    /// Maximum concurrent N2C (Unix socket) connections.
    ///
    /// Default: 16.  Prevents a local attacker or misbehaving wallet from
    /// accumulating unbounded JoinHandles in the N2C accept loop (G3).
    #[serde(default = "default_max_n2c_connections")]
    pub max_n2c_connections: usize,

    /// Maximum blocks pulled by a single BlockFetch `MsgRequestRange` (bulk sync).
    ///
    /// A larger range amortises the request round-trip across more blocks,
    /// which helps tiny-block Byron bulk sync; the actual range is still sized
    /// adaptively by an 8 MiB byte budget so large Conway blocks shrink it.
    /// `None` (the default) uses the maximum — the network `MAX_BLOCKS_PER_FETCH`
    /// cap (2000).  Any value is clamped to `[64, 2000]` at use; it can never
    /// exceed the network per-batch DoS cap.  The `DUGITE_BLOCKFETCH_MAX_RANGE`
    /// environment variable overrides this field when set.
    #[serde(default, rename = "BlockFetchMaxRange")]
    pub blockfetch_max_range: Option<usize>,

    /// `AllowNonPublicLedgerPeers` (dugite only, default `false`): accept
    /// ledger and big ledger peers at non-public IPs (loopback, RFC 1918,
    /// link-local, CGNAT, ...), for devnets whose pools register private
    /// relays. cardano-node has no such filter; dugite keeps it on by default
    /// as SSRF hardening, since pool relays are registered by anyone. A relay
    /// at the node's own address or on port 0 is refused either way.
    #[serde(default, rename = "AllowNonPublicLedgerPeers")]
    pub allow_non_public_ledger_peers: bool,

    /// `MempoolTimeoutSoft`, in seconds: a tx whose validation takes longer is discarded
    /// instead of admitted (cardano-node 11.2.4 `POM.hs` L402-404, L939-946). All three
    /// timeouts are set or none is; none means 1 / 1.5 / 5 seconds.
    #[serde(default, rename = "MempoolTimeoutSoft")]
    pub mempool_timeout_soft: Option<f64>,
    /// `MempoolTimeoutHard`, in seconds: a validation that takes longer ends the submitter's
    /// connection.
    #[serde(default, rename = "MempoolTimeoutHard")]
    pub mempool_timeout_hard: Option<f64>,
    /// `MempoolTimeoutCapacity`, in seconds: the mempool is full when its txs took longer than
    /// this between them to validate.
    #[serde(default, rename = "MempoolTimeoutCapacity")]
    pub mempool_timeout_capacity: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub struct Protocol {
    #[serde(default = "default_requires_network_magic")]
    pub requires_network_magic: String,
}

/// UTxO RPC server configuration — issue #672.
///
/// Mirrors `dugite_rpc::RpcConfig` for the JSON wire format with
/// PascalCase keys to match the surrounding cardano-node-style config.
/// `Enabled` defaults to `false` so an `Rpc` block present in the file
/// must opt-in to start the server.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct RpcConfigJson {
    /// Whether to start the RPC server. Overridden by `--rpc-port`/
    /// `--rpc-host` (forces on) and `--no-rpc` (forces off).
    #[serde(default)]
    pub enabled: bool,
    /// IP address to bind. Defaults to `127.0.0.1` (loopback only).
    #[serde(default)]
    pub listen_addr: Option<String>,
    /// TCP port. Defaults to `dugite_rpc::config::DEFAULT_RPC_PORT` (50051).
    #[serde(default)]
    pub port: Option<u16>,
    /// Maximum concurrent HTTP/2 streams per connection.
    #[serde(default)]
    pub max_concurrent_streams: Option<u32>,
    /// Maximum open connections, all together. Defaults to 64.
    #[serde(default)]
    pub max_connections: Option<u32>,
    /// Maximum open connections from one address. Defaults to 16.
    #[serde(default)]
    pub max_connections_per_address: Option<u32>,
    /// Per-stream buffer size (events).
    #[serde(default)]
    pub stream_buffer_size: Option<usize>,
    /// Expose gRPC reflection. Defaults to true.
    #[serde(default)]
    pub reflection_enabled: Option<bool>,
    /// Accept gRPC-Web (HTTP/1.1). Defaults to false.
    #[serde(default)]
    pub web_enabled: Option<bool>,
    /// Expose v1alpha services in addition to v1beta. Defaults to true.
    #[serde(default)]
    pub alpha_enabled: Option<bool>,
    /// Optional TLS termination.
    #[serde(default)]
    pub tls: Option<RpcTlsConfigJson>,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct RpcTlsConfigJson {
    pub cert_path: std::path::PathBuf,
    pub key_path: std::path::PathBuf,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub struct TraceOptions {
    #[serde(default)]
    pub trace_block_fetch_client: bool,
    #[serde(default)]
    pub trace_block_fetch_server: bool,
    #[serde(default)]
    pub trace_chain_db: bool,
    #[serde(default)]
    pub trace_chain_sync_client: bool,
    #[serde(default)]
    pub trace_chain_sync_server: bool,
    #[serde(default)]
    pub trace_forge: bool,
    #[serde(default)]
    pub trace_mempool: bool,
    /// The options of the root namespace in cardano-node's tracing system. Only
    /// [`TraceOptions::prometheus_host`] reads it.
    #[serde(
        rename = "",
        default,
        skip_serializing_if = "serde_json::Value::is_null"
    )]
    pub root: serde_json::Value,
}

impl TraceOptions {
    /// The host in the `PrometheusSimple [suffix|nosuffix] [host] port` backend.
    ///
    /// trace-dispatcher 2.13.4 `Cardano/Logging/Types.hs` L410-428
    /// `parsePrometheusString`. cardano-node 11.2.4 takes the first one, and only
    /// of the root namespace (`Tracing/API.hs` L187-195). A backend dugite cannot
    /// read is passed over, as dugite reads nothing else of the tracing options.
    pub fn prometheus_host(&self) -> Option<&str> {
        let backends = self.root.get("backends")?.as_array()?;
        backends.iter().find_map(|backend| {
            let words: Vec<&str> = backend.as_str()?.split_whitespace().collect();
            let is_modifier = |word: &str| matches!(word, "suffix" | "nosuffix");
            let (host, port) = match words[..] {
                ["PrometheusSimple", port] => (None, port),
                ["PrometheusSimple", word, port] => ((!is_modifier(word)).then_some(word), port),
                ["PrometheusSimple", word, host, port] if is_modifier(word) => (Some(host), port),
                _ => return None,
            };
            port.parse::<u16>().ok().filter(|port| *port > 0)?;
            Some(host)
        })?
    }
}

fn default_network() -> NetworkId {
    NetworkId::Mainnet
}

/// Whether this node forges. cardano-node's `hasProtocolFile` (`Cardano.Node.Types`, cardano-node
/// 11.2.4): any protocol file given (dugite's are the KES key, VRF key and operational
/// certificate) makes the node a block producer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeRole {
    Relay,
    BlockProducer,
}

impl NodeRole {
    /// The role `POM.hs` `makeNodeConfiguration` (L867-872) picks from the protocol files.
    pub fn from_protocol_files(
        kes_key: Option<&Path>,
        vrf_key: Option<&Path>,
        operational_certificate: Option<&Path>,
    ) -> Self {
        if kes_key.is_some() || vrf_key.is_some() || operational_certificate.is_some() {
            NodeRole::BlockProducer
        } else {
            NodeRole::Relay
        }
    }
}

static NODE_ROLE: std::sync::OnceLock<NodeRole> = std::sync::OnceLock::new();

/// Record the node's role, once, before the configuration is read, so every later read of
/// the file (the start-up read and the SIGHUP reload) applies the same role's defaults.
pub fn set_node_role(role: NodeRole) {
    let _ = NODE_ROLE.set(role);
}

/// The role recorded by [`set_node_role`]; a relay until one is.
pub fn node_role() -> NodeRole {
    NODE_ROLE.get().copied().unwrap_or(NodeRole::Relay)
}

impl NodeConfig {
    /// The configuration read the way `run_node` reads it: the node's role is recorded from
    /// its protocol-file arguments first (so this read and every later one, the SIGHUP reload
    /// included, give a producer a producer's peer-target defaults), then the file is loaded.
    pub fn load_for_startup(
        path: &Path,
        kes_key: Option<&Path>,
        vrf_key: Option<&Path>,
        operational_certificate: Option<&Path>,
    ) -> Result<Self> {
        set_node_role(NodeRole::from_protocol_files(
            kes_key,
            vrf_key,
            operational_certificate,
        ));
        Self::load(path)
    }
}

/// `Ouroboros.defaultDeadlineTargets` (ouroboros-network 2.1.1.0, revision f4bf3dd0,
/// `Ouroboros/Network/Diffusion/Configuration.hs` L64-75) is the only default that depends on
/// the role:
///
/// ```haskell
/// targetNumberOfRootPeers  = case bp of { BlockProducer -> 100; Relay -> 60  },
/// targetNumberOfKnownPeers = case bp of { BlockProducer -> 100; Relay -> 150 },
/// targetNumberOfEstablishedPeers = 30, targetNumberOfActivePeers = 20,
/// targetNumberOfKnownBigLedgerPeers = 15, targetNumberOfEstablishedBigLedgerPeers = 10,
/// targetNumberOfActiveBigLedgerPeers = 5
/// ```
///
/// The relay values are the serde defaults; a block producer's root and known targets are
/// written into a document that does not state them (`POM.hs` `<>!`: a stated value wins).
/// The sync targets (`Cardano.defaultSyncTargets`, cardano-diffusion 1.4.1.0,
/// `Cardano/Network/Diffusion/Configuration.hs` L55-64: 0/150/10/5, BLP 100/40/30) and
/// `MinBigLedgerPeersForTrustedState` (`defaultNumberOfBigLedgerPeers` = 5) do not depend on it.
fn apply_role_defaults(flat: &mut serde_json::Value, role: NodeRole) {
    if role != NodeRole::BlockProducer {
        return;
    }
    if let Some(obj) = flat.as_object_mut() {
        for key in ["TargetNumberOfRootPeers", "TargetNumberOfKnownPeers"] {
            obj.entry(key).or_insert(serde_json::json!(100));
        }
    }
}

fn default_root_peers() -> usize {
    60
}

fn default_active_peers() -> usize {
    20 // Haskell cardano-node default
}

fn default_established_peers() -> usize {
    30 // Haskell cardano-node default
}

fn default_known_peers() -> usize {
    150 // Haskell cardano-node default
}

fn default_active_big_ledger_peers() -> usize {
    5
}

fn default_established_big_ledger_peers() -> usize {
    10
}

fn default_known_big_ledger_peers() -> usize {
    15
}

fn default_churn_interval_normal_secs() -> u64 {
    3300 // 55 minutes, matching cardano-node
}

fn default_churn_interval_sync_secs() -> u64 {
    900 // 15 minutes, matching cardano-node
}

fn default_hard_limit() -> u32 {
    512
}

fn default_soft_limit() -> u32 {
    384
}

fn default_conn_delay() -> f64 {
    5.0
}

fn default_sync_active_peers() -> usize {
    5 // Haskell cardano-node default
}

fn default_sync_established_peers() -> usize {
    10 // Haskell cardano-node default
}

fn default_sync_known_peers() -> usize {
    150 // Haskell cardano-node default
}

fn default_sync_active_blp() -> usize {
    30
}

fn default_sync_established_blp() -> usize {
    40 // Haskell cardano-node default
}

fn default_sync_known_blp() -> usize {
    100
}

fn default_min_blp_trusted() -> usize {
    5
}

fn default_protocol_idle_timeout() -> f64 {
    5.0
}

fn default_time_wait_timeout() -> f64 {
    60.0
}

/// `defaultTxSubmissionInitDelay` of ouroboros-network 2.1.1.0
/// (`TxSubmission/Inbound/V2/Types.hs` L856-857), in seconds.
const DEFAULT_TX_SUBMISSION_INIT_DELAY_SECS: f64 = 60.0;

impl NodeConfig {
    /// `TxSubmissionInitDelay` as a wait. A value that is no duration (negative) is no
    /// wait, as `threadDelay` has none for it.
    pub fn effective_tx_submission_init_delay(&self) -> std::time::Duration {
        let secs = self
            .tx_submission_init_delay
            .unwrap_or(DEFAULT_TX_SUBMISSION_INIT_DELAY_SECS);
        std::time::Duration::try_from_secs_f64(secs).unwrap_or(std::time::Duration::ZERO)
    }
}

/// Haskell default is 0 — governor runs on-demand without a fixed poll interval.
fn default_egress_poll_interval() -> f64 {
    0.0
}

fn default_min_severity() -> String {
    "Info".to_string()
}

/// Metrics are enabled by default (matches the prior behaviour where the
/// endpoint was gated only by the port).
fn default_turn_on_log_metrics() -> bool {
    true
}

fn default_requires_network_magic() -> String {
    "RequiresMagic".to_string()
}

/// Default N2N per-IP rate limit: 5 connections per 60-second window.
fn default_per_ip_rate_limit_n2n() -> usize {
    5
}

/// A sixteenth of the default hard limit of 512: room for many nodes behind one
/// address (NAT), and no address can take more than a small part of the places.
fn default_max_inbound_per_ip() -> usize {
    32
}

/// Default maximum concurrent N2C connections (G3).
fn default_max_n2c_connections() -> usize {
    16
}

/// Deserialize Protocol from either a string (e.g. "Cardano") or a struct
fn deserialize_protocol<'de, D>(deserializer: D) -> Result<Protocol, D::Error>
where
    D: Deserializer<'de>,
{
    use serde::de;

    struct ProtocolVisitor;

    impl<'de> de::Visitor<'de> for ProtocolVisitor {
        type Value = Protocol;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a string or Protocol object")
        }

        fn visit_str<E: de::Error>(self, _value: &str) -> Result<Protocol, E> {
            Ok(Protocol::default())
        }

        fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> Result<Protocol, M::Error> {
            Deserialize::deserialize(de::value::MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_any(ProtocolVisitor)
}

/// Validate peer selection target consistency for one target set.
///
/// Mirrors Haskell's `sanePeerSelectionTargets` from
/// `Ouroboros.Network.PeerSelection.Governor.Types`.  The function is called
/// for **both** the deadline and the Genesis sync target sets, unconditionally
/// (i.e. without checking `ConsensusMode`).
///
/// The 14 predicates checked are:
///
/// Ordering invariants (cold ≥ warm ≥ hot):
///   1.  active     <= established
///   2.  established<= known
///   3.  root       <= known
///   4.  active_blp <= established_blp
///   5.  established_blp <= known_blp
///
/// Upper-bound safety limits (prevent runaway resource usage):
///   6.  active     <= 100
///   7.  established <= 1000
///   8.  known      <= 10000
///   9.  active_blp <= 100
///   10. established_blp <= 1000
///   11. known_blp  <= 10000
///
/// (The ≥ 0 checks are implicit because all fields are `usize`.)
///
/// `label` is a short prefix used in the error message ("deadline" or "sync").
#[allow(clippy::too_many_arguments)]
fn sane_peer_selection_targets(
    label: &str,
    active: usize,
    established: usize,
    known: usize,
    root: usize,
    active_blp: usize,
    established_blp: usize,
    known_blp: usize,
) -> Result<()> {
    // ── Ordering invariants ───────────────────────────────────────────────────
    if active > established {
        anyhow::bail!("[{label}] active ({active}) must be <= established ({established})");
    }
    if established > known {
        anyhow::bail!("[{label}] established ({established}) must be <= known ({known})");
    }
    if root > known {
        anyhow::bail!("[{label}] root ({root}) must be <= known ({known})");
    }
    if active_blp > established_blp {
        anyhow::bail!(
            "[{label}] active_big_ledger_peers ({active_blp}) must be <= \
             established_big_ledger_peers ({established_blp})"
        );
    }
    if established_blp > known_blp {
        anyhow::bail!(
            "[{label}] established_big_ledger_peers ({established_blp}) must be <= \
             known_big_ledger_peers ({known_blp})"
        );
    }

    // ── Upper-bound safety limits ─────────────────────────────────────────────
    const MAX_ACTIVE: usize = 100;
    const MAX_ESTABLISHED: usize = 1000;
    const MAX_KNOWN: usize = 10_000;

    if active > MAX_ACTIVE {
        anyhow::bail!("[{label}] active ({active}) exceeds maximum allowed ({MAX_ACTIVE})");
    }
    if established > MAX_ESTABLISHED {
        anyhow::bail!(
            "[{label}] established ({established}) exceeds maximum allowed ({MAX_ESTABLISHED})"
        );
    }
    if known > MAX_KNOWN {
        anyhow::bail!("[{label}] known ({known}) exceeds maximum allowed ({MAX_KNOWN})");
    }
    if active_blp > MAX_ACTIVE {
        anyhow::bail!(
            "[{label}] active_big_ledger_peers ({active_blp}) exceeds maximum allowed \
             ({MAX_ACTIVE})"
        );
    }
    if established_blp > MAX_ESTABLISHED {
        anyhow::bail!(
            "[{label}] established_big_ledger_peers ({established_blp}) exceeds maximum \
             allowed ({MAX_ESTABLISHED})"
        );
    }
    if known_blp > MAX_KNOWN {
        anyhow::bail!(
            "[{label}] known_big_ledger_peers ({known_blp}) exceeds maximum allowed \
             ({MAX_KNOWN})"
        );
    }

    Ok(())
}

impl NodeConfig {
    /// The `TestXHardForkAtEpoch` triggers as era -> epoch. An era without an
    /// entry follows the protocol-version rule (`TriggerHardForkAtVersion`).
    pub fn hard_fork_triggers(
        &self,
    ) -> std::collections::BTreeMap<dugite_primitives::era::Era, u64> {
        use dugite_primitives::era::Era;
        [
            (Era::Shelley, self.test_shelley_hard_fork_at_epoch),
            (Era::Allegra, self.test_allegra_hard_fork_at_epoch),
            (Era::Mary, self.test_mary_hard_fork_at_epoch),
            (Era::Alonzo, self.test_alonzo_hard_fork_at_epoch),
            (Era::Babbage, self.test_babbage_hard_fork_at_epoch),
            (Era::Conway, self.test_conway_hard_fork_at_epoch),
            (Era::Dijkstra, self.test_dijkstra_hard_fork_at_epoch),
        ]
        .into_iter()
        .filter_map(|(era, at)| at.map(|e| (era, e)))
        .collect()
    }

    /// Returns the protocol version this node should stamp on forged block headers.
    ///
    /// This is a **software capability signal**, not the on-chain protocol version.
    /// It tells the network the maximum protocol version this node supports.
    ///
    /// Matches cardano-node's `cardanoProtocolVersion` in `Cardano.Node.Protocol.Cardano.hs`:
    /// - `ExperimentalHardForksEnabled = false` → `ProtVer 11 0`  (signals Conway readiness)
    /// - `ExperimentalHardForksEnabled = true`  → `ProtVer 12 0`  (Dijkstra, preview testnet)
    ///
    /// Values from current master branch (2026-05-07):
    ///   if npcExperimentalHardForksEnabled then ProtVer (natVersion @12) 0
    ///                                      else ProtVer (natVersion @11) 0
    ///
    /// `maxMajorProtVer` is derived from this: nodes that claim ProtVer 11 will accept
    /// blocks with on-chain ProtVer <= 11; those claiming ProtVer 12 accept <= 12.
    /// cardano-node 11.2.4 ships `ExperimentalHardForksEnabled: false` on every network, preview
    /// included; `true` also needs a Dijkstra genesis (`config_envelope::read_testing`).
    pub fn node_protocol_version(&self) -> ProtocolVersion {
        if self.experimental_hard_forks_enabled {
            ProtocolVersion {
                major: 12,
                minor: 0,
            }
        } else {
            ProtocolVersion {
                major: 11,
                minor: 0,
            }
        }
    }

    /// Returns the maximum major protocol version this node can validate.
    ///
    /// Derived from the node protocol version's major component.
    /// Used by the Praos consensus layer for the obsolete-node envelope check:
    /// if the on-chain ledger protocol version exceeds this, the node rejects
    /// all block headers (forcing an upgrade).
    pub fn max_major_protocol_version(&self) -> u64 {
        self.node_protocol_version().major
    }

    /// Read the configuration file at `path`, in either dialect cardano-node
    /// 11.2.x reads: the `cardano-config` envelope or the legacy flat form.
    ///
    /// A path that does not exist is an error. It used to yield
    /// `NodeConfig::default()` — a mainnet node with no genesis — which is what
    /// cardano-node never does: its legacy parser `decodeFileThrow`s the file
    /// (cardano-node 11.2.3 `POM.hs` L1064-1069) and its `cardano-config`
    /// parser reads it with `BS.readFile` (`Merge.hs` L41-42).
    ///
    /// The dialect is decided as cardano-node decides it, see
    /// [`crate::config_envelope::is_envelope`]. Either way, a document that
    /// does not name the four era genesis files is refused: see
    /// [`NodeConfig::from_document`].
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file: {}", path.display()))?;

        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let doc: serde_json::Value = match ext {
            "json" => serde_json::from_str(&content)
                .with_context(|| format!("Failed to parse JSON config: {}", path.display()))?,
            "yaml" | "yml" => anyhow::bail!(
                "{}: YAML configuration files are not supported; use the JSON form \
                 (cardano-node publishes both, e.g. mainnet-config.json)",
                path.display()
            ),
            _ => {
                let value: toml::Value = toml::from_str(&content)
                    .with_context(|| format!("Failed to parse TOML config: {}", path.display()))?;
                serde_json::to_value(value)
                    .with_context(|| format!("Failed to read TOML config: {}", path.display()))?
            }
        };
        Self::from_document(doc)
            .with_context(|| format!("Invalid node configuration: {}", path.display()))
    }

    /// Read a configuration document already decoded from its file.
    ///
    /// - A `cardano-config` envelope is read by
    ///   [`crate::config_envelope::read_envelope`], which refuses what
    ///   `cardano-config` 2.2.3.0 refuses (an unsupported `Version`, a section
    ///   that is not an object, a `Protocol` section without the four genesis
    ///   files and their hashes, …). Its warnings are logged.
    /// - The legacy flat form is deserialised as before, and then must name
    ///   the Byron, Shelley, Alonzo and Conway genesis files. cardano-node's
    ///   legacy parser requires them too (cardano-node 11.2.3 `POM.hs`
    ///   L350-360, L583-592 `ByronGenesisFile`, L613-622 `ShelleyGenesisFile`,
    ///   L632 `AlonzoGenesisFile`, L640 `ConwayGenesisFile`, each a failure when
    ///   absent). Without them dugite used to start on built-in mainnet
    ///   parameters, with no error.
    pub fn from_document(doc: serde_json::Value) -> Result<Self> {
        Self::from_document_for_role(doc, node_role())
    }

    /// [`NodeConfig::from_document`] for a node of the given role.
    ///
    /// The role decides the deadline targets a configuration that does not state them gets
    /// ([`apply_role_defaults`]). A target the document states is never touched.
    pub fn from_document_for_role(mut doc: serde_json::Value, role: NodeRole) -> Result<Self> {
        if crate::config_envelope::is_envelope(&doc) {
            let mut envelope = crate::config_envelope::read_envelope(&doc)?;
            for warning in &envelope.warnings {
                tracing::warn!("node configuration: {warning}");
            }
            apply_role_defaults(&mut envelope.flat, role);
            let config: Self = serde_json::from_value(envelope.flat)
                .context("Failed to read the enveloped configuration")?;
            config.require_soft_limit_within_hard_limit()?;
            tracing::info!(
                version = envelope.version,
                min_node_version = envelope.min_node_version.as_deref().unwrap_or("-"),
                "Read a cardano-config enveloped configuration"
            );
            Ok(config)
        } else {
            apply_role_defaults(&mut doc, role);
            require_every_accepted_connections_limit(&doc)?;
            let config: Self = serde_json::from_value(doc)?;
            config.require_genesis_files()?;
            Ok(config)
        }
    }

    /// Refuse an enveloped configuration whose soft limit of accepted connections is
    /// above the hard one, defaults included (hard 512, soft 384).
    ///
    /// cardano-config 2.2.3.0 `Configuration.hs` L305-314, a `CheckError`:
    /// ```haskell
    /// ( "AcceptedConnectionsLimit's SoftLimit must be no greater than its HardLimit: the node "
    ///     <> "starts delaying new connections at the soft limit and refuses them at the hard one" )
    /// ( \nc -> let l = File.acceptedConnectionsLimitOf (networkConfiguration nc)
    ///           in File.acceptedConnectionsSoftLimit l <= File.acceptedConnectionsHardLimit l )
    /// ```
    /// It is a check of the enveloped form only. cardano-node's flat reader
    /// (`POM.hs` L377) has none, so a flat file with such limits starts there, and here.
    fn require_soft_limit_within_hard_limit(&self) -> Result<()> {
        let limit = self.accepted_connections_limit.unwrap_or_default();
        if limit.soft_limit > limit.hard_limit {
            anyhow::bail!(
                "AcceptedConnectionsLimit: SoftLimit ({}) must be no greater than HardLimit \
                 ({}), defaults included: the node starts delaying new connections at the \
                 soft limit and refuses them at the hard one. cardano-node refuses this \
                 configuration too",
                limit.soft_limit,
                limit.hard_limit
            );
        }
        Ok(())
    }

    /// Refuse a configuration that names no genesis for one of the four eras
    /// cardano-node requires. See [`NodeConfig::from_document`].
    ///
    /// The legacy `GenesisFile` alias cardano-node's legacy parser accepts for
    /// Byron and Shelley (`POM.hs` L585, L615) is not read by dugite, so a
    /// configuration relying on it is refused here rather than run without a
    /// genesis.
    fn require_genesis_files(&self) -> Result<()> {
        let missing: Vec<&str> = [
            ("ByronGenesisFile", &self.byron_genesis_file),
            ("ShelleyGenesisFile", &self.shelley_genesis_file),
            ("AlonzoGenesisFile", &self.alonzo_genesis_file),
            ("ConwayGenesisFile", &self.conway_genesis_file),
        ]
        .into_iter()
        .filter(|(_, file)| file.is_none())
        .map(|(key, _)| key)
        .collect();
        if !missing.is_empty() {
            anyhow::bail!(
                "the configuration does not give {}. A node configuration must name the \
                 Byron, Shelley, Alonzo and Conway genesis files; without them the node has \
                 no genesis and no network identity. (A cardano-config enveloped \
                 configuration keeps them under Configuration.Protocol.)",
                missing.join(", ")
            );
        }
        Ok(())
    }

    /// Get effective network magic (from explicit field or network default)
    #[cfg(test)]
    pub fn network_magic(&self) -> u64 {
        self.network_magic.unwrap_or_else(|| self.network.magic())
    }

    /// The Dijkstra genesis file and hash cardano-node reads: neither, unless
    /// `ExperimentalHardForksEnabled` is on (cardano-node 11.2.4
    /// `Configuration/POM.hs` L361):
    ///
    /// ```text
    /// (if npcExperimentalHardForksEnabled hfp then Just <$> parseDijkstraProtocol v else pure Nothing)
    /// ```
    ///
    /// cardano-node's own `testnet-template-config.json` names a file with the
    /// flag off. Everything that reads these two keys goes through here.
    pub fn dijkstra_genesis(&self) -> (&Option<String>, &Option<String>) {
        if self.experimental_hard_forks_enabled {
            (&self.dijkstra_genesis_file, &self.dijkstra_genesis_hash)
        } else {
            (&None, &None)
        }
    }

    /// Resolve effective peer sharing setting.
    ///
    /// If `peer_sharing` is explicitly set in the config, returns that value.
    /// Otherwise, returns `false` for block producers (when `is_block_producer`
    /// is true) and `true` for relays — matching Haskell cardano-node defaults.
    pub fn effective_peer_sharing(&self, is_block_producer: bool) -> bool {
        self.peer_sharing.unwrap_or(!is_block_producer)
    }

    /// The mempool's validation timeouts, as cardano-node 11.2.4 resolves them
    /// (`POM.hs` L939-946): all three set is those; none set is 1 s / 1.5 s / 5 s; anything in
    /// between is refused with Haskell's message. A value is any number of seconds, negative
    /// and zero included, as `DiffTime`'s `FromJSON` accepts it (what the node then does with
    /// one is [`DiffTime`'s](dugite_primitives::mempool::DiffTime) and the admission loop's).
    pub fn mempool_timeouts(&self) -> Result<dugite_primitives::mempool::MempoolTimeoutConfig> {
        use dugite_primitives::mempool::{DiffTime, MempoolTimeoutConfig};
        // aeson's `FromJSON DiffTime` takes any JSON number, negative and zero included, and
        // `POM.hs` checks nothing but all-or-none, so so does this. A JSON number is always
        // finite; a value the config format could still deliver as NaN or infinite is refused.
        let diff_time = |name: &str, v: f64| -> Result<DiffTime> {
            DiffTime::from_secs_f64(v)
                .ok_or_else(|| anyhow::anyhow!("{name} must be a number of seconds, got {v}"))
        };
        match (
            self.mempool_timeout_soft,
            self.mempool_timeout_hard,
            self.mempool_timeout_capacity,
        ) {
            (Some(s), Some(h), Some(c)) => Ok(MempoolTimeoutConfig {
                soft: diff_time("MempoolTimeoutSoft", s)?,
                hard: diff_time("MempoolTimeoutHard", h)?,
                capacity: diff_time("MempoolTimeoutCapacity", c)?,
            }),
            (None, None, None) => Ok(MempoolTimeoutConfig::default()),
            _ => anyhow::bail!("Mempool timeouts must be either all set or all unset"),
        }
    }

    /// Validate configuration at startup: check genesis file existence and hash formats.
    /// `config_dir` is the directory containing the config file, used to resolve
    /// relative genesis file paths.
    pub fn validate(&self, config_dir: &Path) -> Result<()> {
        self.validate_values()?;
        self.validate_genesis_files(config_dir)
    }

    /// The part of [`NodeConfig::validate`] that needs no other file.
    pub fn validate_values(&self) -> Result<()> {
        // The mempool timeouts are all-or-none (`POM.hs` L939-946): refused here, at startup.
        self.mempool_timeouts()?;
        // ── Peer target sanity checks (Haskell: sanePeerSelectionTargets) ─────
        //
        // Haskell cardano-node calls `sanePeerSelectionTargets` at startup for
        // BOTH the deadline targets and the Genesis sync targets, regardless of
        // consensus mode.  Violation causes a startup failure.
        //
        // Reference: ouroboros-network/src/Ouroboros/Network/PeerSelection/Governor/Types.hs
        sane_peer_selection_targets(
            "deadline",
            self.target_number_of_active_peers,
            self.target_number_of_established_peers,
            self.target_number_of_known_peers,
            self.target_number_of_root_peers,
            self.target_number_of_active_big_ledger_peers,
            self.target_number_of_established_big_ledger_peers,
            self.target_number_of_known_big_ledger_peers,
        )?;

        sane_peer_selection_targets(
            "sync",
            self.sync_target_number_of_active_peers,
            self.sync_target_number_of_established_peers,
            self.sync_target_number_of_known_peers,
            self.sync_target_number_of_root_peers,
            self.sync_target_number_of_active_big_ledger_peers,
            self.sync_target_number_of_established_big_ledger_peers,
            self.sync_target_number_of_known_big_ledger_peers,
        )
    }

    /// The part of [`NodeConfig::validate`] that reads the genesis files.
    pub fn validate_genesis_files(&self, config_dir: &Path) -> Result<()> {
        let (dijkstra_file, dijkstra_hash) = self.dijkstra_genesis();
        let genesis_files: &[(&str, &Option<String>, &Option<String>)] = &[
            ("Byron", &self.byron_genesis_file, &self.byron_genesis_hash),
            (
                "Shelley",
                &self.shelley_genesis_file,
                &self.shelley_genesis_hash,
            ),
            (
                "Alonzo",
                &self.alonzo_genesis_file,
                &self.alonzo_genesis_hash,
            ),
            (
                "Conway",
                &self.conway_genesis_file,
                &self.conway_genesis_hash,
            ),
            ("Dijkstra", dijkstra_file, dijkstra_hash),
        ];

        for (era, file_opt, hash_opt) in genesis_files {
            let resolved = if let Some(ref file_path) = file_opt {
                let resolved = config_dir.join(file_path);
                if !resolved.exists() {
                    anyhow::bail!(
                        "{era} genesis file not found: {} (resolved from config dir {})",
                        resolved.display(),
                        config_dir.display()
                    );
                }
                Some(resolved)
            } else {
                None
            };

            if let Some(ref hash_hex) = hash_opt {
                if hash_hex.len() != 64 || !hash_hex.chars().all(|c| c.is_ascii_hexdigit()) {
                    anyhow::bail!(
                        "{era} genesis hash is not a valid 64-character hex string: {hash_hex}"
                    );
                }

                // VERIFY the hash against the file, do not merely check that it
                // looks like one. Until now this loop only validated the STRING,
                // and nothing anywhere compared it to the genesis it pins —
                // `load_with_hash` computes a hash, logs it at debug and returns
                // it, and no caller ever checked it. So the field was decorative:
                // any 64 hex characters were accepted, including the hash of a
                // different network's genesis. Genesis fixes initial funds,
                // protocol parameters and system start, so an unpinned genesis is
                // an unpinned ledger. cardano-node refuses to start on mismatch.
                //
                // BYRON USES A DIFFERENT SCHEME. Its hash is taken over a
                // canonical-JSON RE-SERIALISATION, not over the file bytes,
                // which is why cardano-cli exposes
                // `byron genesis print-genesis-hash` separately from
                // `latest genesis hash`. Hashing the raw bytes of the very same
                // file gives a different value — mainnet's real Byron hash is
                // 5f20df93…, its raw-bytes hash is dbbdaeab… — so using one
                // scheme for both eras would reject the official configs.
                if let Some(ref path) = resolved {
                    let bytes = std::fs::read(path).with_context(|| {
                        format!("failed to read {era} genesis at {}", path.display())
                    })?;
                    let computed = if *era == "Byron" {
                        byron_genesis_hash(&bytes)?.to_hex()
                    } else {
                        dugite_primitives::hash::blake2b_256(&bytes).to_hex()
                    };
                    if !computed.eq_ignore_ascii_case(hash_hex) {
                        anyhow::bail!(
                            "{era} genesis hash mismatch for {}: config says {hash_hex}, \
                             file hashes to {computed}. The genesis file does not match the \
                             hash pinning it — refusing to start rather than build a ledger \
                             from an unverified genesis.",
                            path.display()
                        );
                    }
                }
            }
        }

        Ok(())
    }
}

impl Default for NodeConfig {
    fn default() -> Self {
        NodeConfig {
            network: NetworkId::Mainnet,
            network_magic: None,
            protocol: Protocol::default(),
            requires_network_magic: None,
            shelley_genesis_file: None,
            byron_genesis_file: None,
            alonzo_genesis_file: None,
            conway_genesis_file: None,
            dijkstra_genesis_file: None,
            byron_genesis_hash: None,
            shelley_genesis_hash: None,
            alonzo_genesis_hash: None,
            conway_genesis_hash: None,
            dijkstra_genesis_hash: None,
            diffusion_mode: DiffusionMode::default(),
            peer_sharing: None,
            target_number_of_root_peers: 60,
            target_number_of_active_peers: 20,
            target_number_of_established_peers: 30,
            target_number_of_known_peers: 150,
            target_number_of_active_big_ledger_peers: 5,
            target_number_of_established_big_ledger_peers: 10,
            target_number_of_known_big_ledger_peers: 15,
            trace_options: TraceOptions::default(),
            min_severity: "Info".to_string(),
            log_directive: None,
            metrics_port: None,
            metrics_host: None,
            turn_on_log_metrics: default_turn_on_log_metrics(),
            storage: None,
            rpc: None,
            churn_interval_normal_secs: default_churn_interval_normal_secs(),
            churn_interval_sync_secs: default_churn_interval_sync_secs(),
            experimental_hard_forks_enabled: false,
            start_as_non_producing_node: false,
            test_shelley_hard_fork_at_epoch: None,
            test_allegra_hard_fork_at_epoch: None,
            test_mary_hard_fork_at_epoch: None,
            test_alonzo_hard_fork_at_epoch: None,
            test_babbage_hard_fork_at_epoch: None,
            test_conway_hard_fork_at_epoch: None,
            test_dijkstra_hard_fork_at_epoch: None,
            consensus_mode: ConsensusMode::default(),
            low_level_genesis_options: None,
            checkpoints_file: None,
            checkpoints_file_hash: None,
            sync_target_number_of_active_peers: 5,
            sync_target_number_of_established_peers: 10,
            sync_target_number_of_known_peers: 150,
            sync_target_number_of_root_peers: 0,
            sync_target_number_of_active_big_ledger_peers: default_sync_active_blp(),
            sync_target_number_of_established_big_ledger_peers: default_sync_established_blp(),
            sync_target_number_of_known_big_ledger_peers: default_sync_known_blp(),
            min_big_ledger_peers_for_trusted_state: default_min_blp_trusted(),
            accepted_connections_limit: None,
            protocol_idle_timeout: default_protocol_idle_timeout(),
            time_wait_timeout: default_time_wait_timeout(),
            tx_submission_init_delay: None,
            egress_poll_interval: default_egress_poll_interval(),
            chain_sync_idle_timeout: None,
            per_ip_rate_limit_n2n: default_per_ip_rate_limit_n2n(),
            max_inbound_per_ip: default_max_inbound_per_ip(),
            max_n2c_connections: default_max_n2c_connections(),
            blockfetch_max_range: None,
            allow_non_public_ledger_peers: false,
            mempool_timeout_soft: None,
            mempool_timeout_hard: None,
            mempool_timeout_capacity: None,
        }
    }
}

/// Dugite's default Prometheus metrics port.
///
/// Deliberately **not** cardano-node's 12798: dugite is frequently run
/// alongside a cardano-node on the same host (the devnet and the bp-pair soak
/// rig both do), and colliding on 12798 would make one of them fail to bind.
/// The shipped configs set `MetricsPort` explicitly anyway (preview 12796,
/// preprod 12799, mainnet 12800, bp-pair 12796/12797).
pub const DEFAULT_METRICS_PORT: u16 = 12796;

/// Resolve the effective metrics port, highest precedence first:
///
///   1. `--no-metrics`                     -> 0 (disabled)
///   2. `--metrics-port <PORT>`            -> explicit operator override, and
///      it wins even over `TurnOnLogMetrics=false`
///   3. `TurnOnLogMetrics: false` in JSON  -> 0 (master off-switch, matching
///      cardano-node)
///   4. `MetricsPort` in JSON              -> site-wide default from the file
///   5. [`DEFAULT_METRICS_PORT`]
///
/// This is THE implementation — `run_node()` calls it and the tests exercise
/// it directly. It previously existed twice: once for real in `main.rs` and
/// once as a "plain function that mirrors the logic in run_node()" inside this
/// file's test module. The mirror drifted on both axes — it defaulted to 12798
/// and omitted the `TurnOnLogMetrics` branch entirely — so the tests passed
/// while validating a rule the binary did not implement (#941).
pub fn resolve_metrics_port(
    no_metrics: bool,
    cli: Option<u16>,
    turn_on_log_metrics: bool,
    config: Option<u16>,
) -> u16 {
    if no_metrics {
        0
    } else if let Some(p) = cli {
        p
    } else if !turn_on_log_metrics {
        0
    } else {
        config.unwrap_or(DEFAULT_METRICS_PORT)
    }
}

/// The address the metrics server listens on when nothing sets one: only this
/// host can connect. cardano-node 11.2.4 has the same default (trace-dispatcher
/// 2.13.4 `Prometheus/NetworkRun.hs` L62-69).
pub const DEFAULT_METRICS_HOST: &str = "127.0.0.1";

/// The address or name the metrics server listens on. The first that is set, and
/// not empty, counts:
///
///   1. `--metrics-host`
///   2. `DUGITE_METRICS_HOST`, for a container image: other command line arguments
///      replace the image's, not its environment
///   3. `MetricsHost` in the configuration file
///   4. the host in cardano-node's `PrometheusSimple` backend. Its port is
///      cardano-node's own and does not count, see [`DEFAULT_METRICS_PORT`]
///   5. [`DEFAULT_METRICS_HOST`]
pub fn resolve_metrics_host(
    cli: Option<&str>,
    environment: Option<&str>,
    config: &NodeConfig,
) -> String {
    [
        cli,
        environment,
        config.metrics_host.as_deref(),
        config.trace_options.prometheus_host(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|host| !host.is_empty())
    .unwrap_or(DEFAULT_METRICS_HOST)
    .to_string()
}

/// Whether only this host can connect to a server on `host`.
pub fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_backends(json: serde_json::Value) -> NodeConfig {
        serde_json::from_value(serde_json::json!({ "TraceOptions": { "": json } })).unwrap()
    }

    #[test]
    fn the_first_metrics_host_that_is_set_counts() {
        let mut config = with_backends(serde_json::json!({
            "backends": ["EKGBackend", "PrometheusSimple suffix 10.0.0.4 12798"]
        }));
        config.metrics_host = Some("10.0.0.3".into());
        let host = |cli, environment, config: &_| resolve_metrics_host(cli, environment, config);
        assert_eq!(
            host(Some("10.0.0.1"), Some("10.0.0.2"), &config),
            "10.0.0.1"
        );
        assert_eq!(host(None, Some("10.0.0.2"), &config), "10.0.0.2");
        assert_eq!(host(None, Some(""), &config), "10.0.0.3", "empty is unset");
        config.metrics_host = None;
        assert_eq!(host(None, None, &config), "10.0.0.4");
        assert_eq!(host(None, None, &NodeConfig::default()), "127.0.0.1");
    }

    #[test]
    fn the_prometheus_host_is_read_as_cardano_node_reads_it() {
        let host = |backend: &str| {
            let config = with_backends(serde_json::json!({ "backends": [backend] }));
            config.trace_options.prometheus_host().map(str::to_owned)
        };
        for (backend, expected) in [
            ("PrometheusSimple suffix ::1 12798", Some("::1")),
            ("PrometheusSimple nosuffix 0.0.0.0 12798", Some("0.0.0.0")),
            ("PrometheusSimple 0.0.0.0 12798", Some("0.0.0.0")),
            ("PrometheusSimple suffix 12798", None),
            ("PrometheusSimple 12798", None),
            ("PrometheusSimple other 0.0.0.0 12798", None),
            ("PrometheusSimple suffix 0.0.0.0 0", None),
            ("PrometheusSimple suffix 0.0.0.0 port", None),
            ("Stdout 0.0.0.0 12798", None),
        ] {
            assert_eq!(host(backend).as_deref(), expected, "{backend}");
        }

        // The first counts, also if it names no host.
        let config = with_backends(serde_json::json!({
            "backends": ["PrometheusSimple 12798", "PrometheusSimple 0.0.0.0 12798"]
        }));
        assert_eq!(config.trace_options.prometheus_host(), None);
        // Another namespace does not.
        let json = r#"{"TraceOptions": {"ChainDB":
            {"backends": ["PrometheusSimple 0.0.0.0 12798"]}}}"#;
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.trace_options.prometheus_host(), None);
        // What dugite cannot read does not stop it.
        for root in [
            serde_json::json!(1),
            serde_json::json!({ "backends": [1, null] }),
        ] {
            assert_eq!(with_backends(root).trace_options.prometheus_host(), None);
        }
    }

    /// In each shipped configuration, which is an envelope, and in the example of
    /// one with another host. `MetricsHost` comes first there too.
    #[test]
    fn the_prometheus_host_and_metrics_host_of_an_envelope_count() {
        for network in ["mainnet", "preprod", "preview"] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../../config/{network}/config.json"));
            let read = |text: &str| {
                let envelope: serde_json::Value = serde_json::from_str(text).unwrap();
                let flat = crate::config_envelope::read_envelope(&envelope)
                    .unwrap()
                    .flat;
                let config: NodeConfig = serde_json::from_value(flat).unwrap();
                resolve_metrics_host(None, None, &config)
            };
            let text = std::fs::read_to_string(path).unwrap();
            assert_eq!(read(&text), "127.0.0.1");
            let other = text.replace("suffix 127.0.0.1 12798", "suffix 10.0.0.4 12798");
            assert_eq!(read(&other), "10.0.0.4", "{network}");
            let mut own: serde_json::Value = serde_json::from_str(&other).unwrap();
            own["Configuration"]["MetricsHost"] = "10.0.0.5".into();
            assert_eq!(read(&own.to_string()), "10.0.0.5", "{network}");
        }
    }

    #[test]
    fn loopback_addresses_are_known() {
        for host in ["127.0.0.1", "127.1.2.3", "::1", "localhost"] {
            assert!(is_loopback(host), "{host}");
        }
        for host in ["0.0.0.0", "::", "10.0.0.1", "example.org"] {
            assert!(!is_loopback(host), "{host}");
        }
    }

    #[test]
    fn test_default_config() {
        let config = NodeConfig::default();
        assert_eq!(config.network, NetworkId::Mainnet);
        assert_eq!(config.network_magic(), 764824073);
    }

    #[test]
    fn test_custom_magic() {
        let config = NodeConfig {
            network_magic: Some(42),
            ..NodeConfig::default()
        };
        assert_eq!(config.network_magic(), 42);
    }

    #[test]
    fn test_validate_default_config_passes() {
        let config = NodeConfig::default();
        assert!(config.validate(Path::new(".")).is_ok());
    }

    #[test]
    fn test_validate_missing_genesis_file() {
        let config = NodeConfig {
            shelley_genesis_file: Some("nonexistent-genesis.json".to_string()),
            ..NodeConfig::default()
        };
        let err = config.validate(Path::new(".")).unwrap_err();
        assert!(err.to_string().contains("Shelley genesis file not found"));
    }

    #[test]
    fn byron_genesis_hash_matches_cardano_node() {
        // Byron hashes a canonical-JSON re-serialisation, NOT the file bytes.
        // Three independent real files, so a rule that happens to fit one cannot
        // pass. Every value here was produced by `cardano-cli byron genesis
        // print-genesis-hash` against these exact files — mainnet's also matches
        // the published constant, and preview had no published reference at all,
        // so cardano-cli is the oracle rather than a transcription.
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("crate is two levels below the repo root")
            .join("config");

        let vectors = [
            (
                "mainnet",
                "5f20df933584822601f9e3f8c024eb5eb252fe8cefb24d1317dc3d432e940ebb",
            ),
            (
                "preprod",
                "d4b8de7a11d929a323373cbab6c1a9bdc931beffff11db111cf9d57356ee1937",
            ),
            (
                "preview",
                "83de1d7302569ad56cf9139a41e2e11346d4cb4a31c00142557b6ab3fa550761",
            ),
        ];

        let mut checked = 0;
        for (net, want) in vectors {
            let path = root.join(net).join("byron-genesis.json");
            if !path.exists() {
                continue;
            }
            let bytes = std::fs::read(&path).expect("read byron genesis");
            let got = super::byron_genesis_hash(&bytes).expect("hash byron genesis");
            assert_eq!(
                got.to_hex(),
                want,
                "{net} Byron genesis must hash to cardano-node's value"
            );

            // And the raw-bytes hash must DIFFER, or the vector cannot tell the
            // canonical scheme from the naive one and proves nothing.
            let raw = dugite_primitives::hash::blake2b_256(&bytes).to_hex();
            assert_ne!(
                raw, want,
                "{net} file is already canonical, so this vector cannot \
                 distinguish the two schemes — pick a different one"
            );
            checked += 1;
        }
        assert_eq!(checked, 3, "all three vectors must actually be exercised");
    }

    /// The configs dugite SHIPS must satisfy dugite's own validation.
    ///
    /// Genesis hashes went unverified for the entire life of the project, so
    /// nothing ever established that the values recorded in
    /// `config/{mainnet,preview,preprod}/config.json` describe the genesis
    /// files sitting beside them. Now that `validate` enforces it, this asserts
    /// the shipped set is self-consistent — a check that costs nothing and
    /// whose absence is how a wrong hash would reach an operator.
    ///
    /// It is deliberately NOT a hardcoded list of expected hashes: that would
    /// need updating in two places whenever a genesis legitimately changes, and
    /// the second place is the one people forget.
    #[test]
    fn shipped_network_configs_pass_their_own_validation() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("crate is two levels below the repo root")
            .join("config");

        let mut checked = 0;
        for net in ["mainnet", "preview", "preprod"] {
            let dir = root.join(net);
            let cfg_path = dir.join("config.json");
            if !cfg_path.exists() {
                continue;
            }
            let cfg: NodeConfig = serde_json::from_str(
                &std::fs::read_to_string(&cfg_path).expect("read shipped config"),
            )
            .unwrap_or_else(|e| panic!("{net} config does not parse: {e}"));
            cfg.validate(&dir)
                .unwrap_or_else(|e| panic!("shipped {net} config fails validation: {e}"));
            checked += 1;
        }

        // Finding no configs would make this pass while testing nothing — the
        // failure mode this whole comparison campaign keeps running into.
        assert_eq!(
            checked, 3,
            "expected to validate mainnet, preview and preprod configs; \
             validated {checked}. A config that is not found is not a config \
             that passed."
        );
    }

    /// A configured genesis hash must be CHECKED against the file, not merely
    /// parsed. It was parse-only: 64 hex characters was the entire contract, so
    /// any genesis file at all was accepted under any hash, including one
    /// belonging to a different network. Genesis fixes initial funds, protocol
    /// parameters and system start — an unpinned genesis is an unpinned ledger.
    #[test]
    fn genesis_hash_is_verified_against_the_file() {
        let dir = std::env::temp_dir().join(format!("dugite-genesis-hash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let body = br#"{"epochLength":432000}"#;
        std::fs::write(dir.join("shelley-genesis.json"), body).unwrap();
        let real = dugite_primitives::hash::blake2b_256(body).to_hex();

        // Correct hash: accepted.
        let ok = NodeConfig {
            shelley_genesis_file: Some("shelley-genesis.json".to_string()),
            shelley_genesis_hash: Some(real.clone()),
            ..NodeConfig::default()
        };
        ok.validate(&dir)
            .expect("the true hash of the file must be accepted");

        // Wrong hash: REFUSED. Well-formed and plausible — exactly the case the
        // old parse-only check waved through.
        let wrong = "0".repeat(64);
        assert_ne!(wrong, real);
        let bad = NodeConfig {
            shelley_genesis_file: Some("shelley-genesis.json".to_string()),
            shelley_genesis_hash: Some(wrong),
            ..NodeConfig::default()
        };
        let err = bad.validate(&dir).unwrap_err().to_string();
        assert!(
            err.contains("Shelley genesis hash mismatch") && err.contains(&real),
            "the error must name the mismatch AND the value the file really \
             hashes to, so an operator can fix the config without guessing: {err}"
        );

        // Swapping the FILE under an unchanged hash must also be caught. That is
        // the substitution this check exists to detect, and it is a different
        // direction from changing the hash under a fixed file.
        std::fs::write(
            dir.join("shelley-genesis.json"),
            br#"{"epochLength":86400}"#,
        )
        .unwrap();
        let swapped = NodeConfig {
            shelley_genesis_file: Some("shelley-genesis.json".to_string()),
            shelley_genesis_hash: Some(real),
            ..NodeConfig::default()
        };
        assert!(
            swapped.validate(&dir).is_err(),
            "a genesis file swapped under an unchanged hash must be refused"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_validate_invalid_genesis_hash_too_short() {
        let config = NodeConfig {
            byron_genesis_hash: Some("abcdef".to_string()),
            ..NodeConfig::default()
        };
        let err = config.validate(Path::new(".")).unwrap_err();
        assert!(err.to_string().contains("not a valid 64-character hex"));
    }

    #[test]
    fn test_validate_invalid_genesis_hash_non_hex() {
        let config = NodeConfig {
            alonzo_genesis_hash: Some(
                "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz".to_string(),
            ),
            ..NodeConfig::default()
        };
        let err = config.validate(Path::new(".")).unwrap_err();
        assert!(err.to_string().contains("Alonzo genesis hash"));
    }

    #[test]
    fn test_validate_valid_genesis_hash() {
        let config = NodeConfig {
            shelley_genesis_hash: Some(
                "363498d1024f84bb39d3fa9593ce391483cb40d479b87233f868d6e57c3a400d".to_string(),
            ),
            ..NodeConfig::default()
        };
        assert!(config.validate(Path::new(".")).is_ok());
    }

    #[test]
    fn test_dijkstra_genesis_fields_deserialise() {
        // Mirrors cardano-node's PascalCase field names for the new
        // post-Conway HFC genesis (issue #462 Phase 6 / Phase 4).
        let json = r#"{
            "DijkstraGenesisFile": "preview-dijkstra-genesis.json",
            "DijkstraGenesisHash": "0000000000000000000000000000000000000000000000000000000000000000"
        }"#;
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        assert_eq!(
            config.dijkstra_genesis_file.as_deref(),
            Some("preview-dijkstra-genesis.json")
        );
        assert_eq!(
            config.dijkstra_genesis_hash.as_deref(),
            Some("0000000000000000000000000000000000000000000000000000000000000000")
        );
    }

    /// With `ExperimentalHardForksEnabled` off cardano-node parses neither
    /// Dijkstra key (`POM.hs` L361): a missing file, a wrong hash and a string
    /// that is no hash are all passed over.
    #[test]
    fn the_dijkstra_genesis_keys_are_not_checked_with_experimental_hard_forks_off() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("dijkstra.json"), "{ not json").unwrap();
        let wrong = "00".repeat(32);
        for (file, hash) in [
            ("absent.json", None),
            ("dijkstra.json", Some(wrong.as_str())),
            ("dijkstra.json", Some("deadbeef")),
        ] {
            let mut config = NodeConfig {
                dijkstra_genesis_file: Some(file.to_string()),
                dijkstra_genesis_hash: hash.map(str::to_string),
                ..NodeConfig::default()
            };
            config
                .validate(dir.path())
                .unwrap_or_else(|e| panic!("{file} {hash:?}: {e:#}"));
            config.experimental_hard_forks_enabled = true;
            let err = config.validate(dir.path()).expect_err(file).to_string();
            assert!(err.contains("Dijkstra genesis"), "{file} {hash:?}: {err}");
        }
    }

    #[test]
    fn test_validate_invalid_dijkstra_genesis_hash() {
        let config = NodeConfig {
            experimental_hard_forks_enabled: true,
            dijkstra_genesis_hash: Some("deadbeef".to_string()),
            ..NodeConfig::default()
        };
        let err = config.validate(Path::new(".")).unwrap_err();
        assert!(
            err.to_string().contains("Dijkstra genesis hash"),
            "validator must mention Dijkstra by name; got: {err}"
        );
    }

    #[test]
    fn test_validate_missing_dijkstra_genesis_file() {
        let config = NodeConfig {
            experimental_hard_forks_enabled: true,
            dijkstra_genesis_file: Some("nonexistent-dijkstra-genesis.json".to_string()),
            ..NodeConfig::default()
        };
        let err = config.validate(Path::new(".")).unwrap_err();
        assert!(
            err.to_string().contains("Dijkstra genesis file not found"),
            "expected Dijkstra file-not-found error; got: {err}"
        );
    }

    // ── MetricsPort config field ──────────────────────────────────────────────

    #[test]
    fn test_default_config_has_no_metrics_port() {
        // When the field is absent from the config file the operator gets None,
        // and the node binary falls back to 12798 (matching cardano-node's default).
        let config = NodeConfig::default();
        assert!(config.metrics_port.is_none());
    }

    #[test]
    fn test_metrics_port_from_json() {
        // Verify that "MetricsPort" is correctly deserialised from config JSON.
        let json = r#"{"MetricsPort": 9876}"#;
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.metrics_port, Some(9876));
    }

    #[test]
    fn test_metrics_port_zero_from_json() {
        // Port 0 in the config file should disable metrics (same semantics as
        // the --metrics-port 0 CLI flag).
        let json = r#"{"MetricsPort": 0}"#;
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.metrics_port, Some(0));
    }

    #[test]
    fn test_metrics_port_absent_from_json() {
        // Absence of the field must deserialise as None so the node can fall
        // through to the default port.
        let json = r#"{}"#;
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        assert!(config.metrics_port.is_none());
    }

    #[test]
    fn test_metrics_port_round_trip_serialise() {
        // Confirm that a port value survives a JSON round-trip.
        let original = NodeConfig {
            metrics_port: Some(8080),
            ..NodeConfig::default()
        };
        let json = serde_json::to_string(&original).unwrap();
        let restored: NodeConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.metrics_port, Some(8080));
    }

    // ── Metrics port resolution priority (#941) ──────────────────────────────
    //
    // These exercise the REAL `resolve_metrics_port` from this module, not a
    // reimplementation of it. The previous mirror drifted from the binary on
    // two axes (default port, and a missing TurnOnLogMetrics branch).

    #[test]
    fn test_resolve_no_metrics_flag_wins_over_all() {
        // --no-metrics must win even when a CLI port and a config port are set.
        assert_eq!(resolve_metrics_port(true, Some(9000), true, Some(8000)), 0);
    }

    #[test]
    fn test_resolve_cli_port_wins_over_config() {
        assert_eq!(
            resolve_metrics_port(false, Some(9000), true, Some(8000)),
            9000
        );
    }

    #[test]
    fn test_resolve_config_port_used_when_no_cli() {
        assert_eq!(resolve_metrics_port(false, None, true, Some(8080)), 8080);
    }

    #[test]
    fn test_resolve_falls_back_to_default_port() {
        assert_eq!(
            resolve_metrics_port(false, None, true, None),
            DEFAULT_METRICS_PORT
        );
        assert_eq!(DEFAULT_METRICS_PORT, 12796);
    }

    #[test]
    fn test_resolve_cli_port_zero_disables_metrics() {
        // Passing --metrics-port 0 from the CLI should disable the server.
        assert_eq!(resolve_metrics_port(false, Some(0), true, None), 0);
    }

    #[test]
    fn test_resolve_config_port_zero_disables_metrics() {
        // Setting MetricsPort=0 in the config file should also disable the server.
        assert_eq!(resolve_metrics_port(false, None, true, Some(0)), 0);
    }

    #[test]
    fn test_resolve_turn_on_log_metrics_false_disables() {
        // TurnOnLogMetrics=false is the config master off-switch (cardano-node
        // parity) and beats a MetricsPort value in the same file. The old
        // mirrored helper had no such branch, so this was untested (#941).
        assert_eq!(resolve_metrics_port(false, None, false, Some(8080)), 0);
        assert_eq!(resolve_metrics_port(false, None, false, None), 0);
    }

    #[test]
    fn test_resolve_cli_port_beats_turn_on_log_metrics_false() {
        // An explicit --metrics-port is an operator override and wins even
        // over the master off-switch.
        assert_eq!(
            resolve_metrics_port(false, Some(9100), false, Some(8080)),
            9100
        );
    }

    // ── RPC config resolution (#672 M1.A) ────────────────────────────────────

    fn empty_rpc_json(enabled: bool) -> RpcConfigJson {
        RpcConfigJson {
            enabled,
            listen_addr: None,
            port: None,
            max_concurrent_streams: None,
            max_connections: None,
            max_connections_per_address: None,
            stream_buffer_size: None,
            reflection_enabled: None,
            web_enabled: None,
            alpha_enabled: None,
            tls: None,
        }
    }

    #[test]
    fn rpc_resolve_no_rpc_flag_wins_over_all() {
        let cfg = empty_rpc_json(true);
        let out = resolve_rpc(true, Some("0.0.0.0"), Some(9999), Some(&cfg)).expect("resolve");
        assert!(out.is_none(), "--no-rpc must disable regardless");
    }

    #[test]
    fn rpc_resolve_returns_none_when_disabled_and_no_cli() {
        let cfg = empty_rpc_json(false);
        let out = resolve_rpc(false, None, None, Some(&cfg)).expect("resolve");
        assert!(out.is_none());
        let out2 = resolve_rpc(false, None, None, None).expect("resolve");
        assert!(out2.is_none());
    }

    #[test]
    fn rpc_resolve_cli_port_alone_enables_server() {
        let out = resolve_rpc(false, None, Some(7777), None)
            .expect("resolve")
            .expect("Some(config)");
        assert_eq!(out.port, 7777);
        assert_eq!(out.bind, std::net::IpAddr::from([127, 0, 0, 1]));
    }

    #[test]
    fn rpc_resolve_cli_host_alone_enables_server() {
        let out = resolve_rpc(false, Some("0.0.0.0"), None, None)
            .expect("resolve")
            .expect("Some(config)");
        assert_eq!(out.port, dugite_rpc::config::DEFAULT_RPC_PORT);
        assert_eq!(out.bind, std::net::IpAddr::from([0, 0, 0, 0]));
    }

    #[test]
    fn rpc_resolve_cli_overrides_config() {
        let mut cfg = empty_rpc_json(true);
        cfg.port = Some(1000);
        cfg.listen_addr = Some("10.0.0.1".into());
        let out = resolve_rpc(false, Some("0.0.0.0"), Some(2000), Some(&cfg))
            .expect("resolve")
            .expect("Some(config)");
        assert_eq!(out.port, 2000);
        assert_eq!(out.bind, std::net::IpAddr::from([0, 0, 0, 0]));
    }

    #[test]
    fn rpc_resolve_reads_the_connection_limits_and_refuses_zero() {
        let resolve = |json: &str| {
            let cfg: RpcConfigJson = serde_json::from_str(json).unwrap();
            resolve_rpc(false, None, None, Some(&cfg))
                .map(|rpc| rpc.map(|rpc| (rpc.max_connections, rpc.max_connections_per_address)))
        };
        assert_eq!(resolve(r#"{"Enabled": true}"#), Ok(Some((64, 16))));
        assert_eq!(
            resolve(r#"{"Enabled": true, "MaxConnections": 9, "MaxConnectionsPerAddress": 7}"#),
            Ok(Some((9, 7)))
        );
        for key in ["MaxConnections", "MaxConnectionsPerAddress"] {
            let error = resolve(&format!(r#"{{"Enabled": true, "{key}": 0}}"#)).unwrap_err();
            assert_eq!(error, format!("Rpc.{key} must be at least 1"));
        }
    }

    #[test]
    fn rpc_resolve_config_only_uses_config_values() {
        let mut cfg = empty_rpc_json(true);
        cfg.port = Some(54321);
        cfg.listen_addr = Some("192.168.1.10".into());
        cfg.web_enabled = Some(true);
        cfg.alpha_enabled = Some(false);
        let out = resolve_rpc(false, None, None, Some(&cfg))
            .expect("resolve")
            .expect("Some(config)");
        assert_eq!(out.port, 54321);
        assert_eq!(out.bind, std::net::IpAddr::from([192, 168, 1, 10]));
        assert!(out.web_enabled);
        assert!(!out.alpha_enabled);
    }

    #[test]
    fn rpc_resolve_rejects_malformed_addr() {
        let mut cfg = empty_rpc_json(true);
        cfg.listen_addr = Some("not-an-ip".into());
        let err = resolve_rpc(false, None, None, Some(&cfg)).unwrap_err();
        assert!(err.to_lowercase().contains("rpc.listenaddr") || err.contains("IP"));
    }

    #[test]
    fn rpc_resolve_rejects_malformed_cli_host() {
        let err = resolve_rpc(false, Some("not-an-ip"), Some(1), None).unwrap_err();
        assert!(err.to_lowercase().contains("rpc-host") || err.contains("IP"));
    }

    // ── existing metrics tests follow ────────────────────────────────────────

    #[test]
    fn test_default_metrics_port_is_offset_from_cardano_node() {
        // Dugite defaults to 12796, deliberately NOT cardano-node's 12798:
        // the two are routinely co-located (local devnet, bp-pair soak rig),
        // and sharing the port would make one fail to bind.
        //
        // This used to assert 12798 against a constant that only existed in
        // this test module, while the binary used 12796 — the drift #941 fixed.
        assert_eq!(DEFAULT_METRICS_PORT, 12796);
        assert_ne!(
            DEFAULT_METRICS_PORT, 12798,
            "must not collide with cardano-node"
        );
    }

    // ── DiffusionMode config field ──────────────────────────────────────────

    #[test]
    fn test_default_diffusion_mode() {
        let config = NodeConfig::default();
        assert_eq!(config.diffusion_mode, DiffusionMode::InitiatorAndResponder);
    }

    #[test]
    fn test_diffusion_mode_initiator_only_from_json() {
        let json = r#"{"DiffusionMode": "InitiatorOnly"}"#;
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.diffusion_mode, DiffusionMode::InitiatorOnly);
    }

    #[test]
    fn test_diffusion_mode_initiator_and_responder_from_json() {
        let json = r#"{"DiffusionMode": "InitiatorAndResponder"}"#;
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.diffusion_mode, DiffusionMode::InitiatorAndResponder);
    }

    #[test]
    fn test_diffusion_mode_absent_defaults_to_initiator_and_responder() {
        let json = r#"{}"#;
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.diffusion_mode, DiffusionMode::InitiatorAndResponder);
    }

    #[test]
    fn test_diffusion_mode_display() {
        assert_eq!(DiffusionMode::InitiatorOnly.to_string(), "InitiatorOnly");
        assert_eq!(
            DiffusionMode::InitiatorAndResponder.to_string(),
            "InitiatorAndResponder"
        );
    }

    // ── PeerSharing config field ────────────────────────────────────────────

    #[test]
    fn test_default_peer_sharing_is_none() {
        let config = NodeConfig::default();
        assert!(config.peer_sharing.is_none());
    }

    #[test]
    fn test_peer_sharing_true_from_json() {
        let json = r#"{"PeerSharing": true}"#;
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.peer_sharing, Some(true));
    }

    #[test]
    fn test_peer_sharing_false_from_json() {
        let json = r#"{"PeerSharing": false}"#;
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.peer_sharing, Some(false));
    }

    #[test]
    fn test_effective_peer_sharing_auto_relay() {
        // Relay (not BP) with no explicit setting → enabled
        let config = NodeConfig::default();
        assert!(config.effective_peer_sharing(false));
    }

    #[test]
    fn test_effective_peer_sharing_auto_block_producer() {
        // Block producer with no explicit setting → disabled
        let config = NodeConfig::default();
        assert!(!config.effective_peer_sharing(true));
    }

    #[test]
    fn test_effective_peer_sharing_explicit_override() {
        // Explicit true overrides BP auto-disable
        let config = NodeConfig {
            peer_sharing: Some(true),
            ..NodeConfig::default()
        };
        assert!(config.effective_peer_sharing(true));
    }

    // ── ConsensusMode config field ──────────────────────────────────────────

    #[test]
    fn test_consensus_mode_default() {
        let config = NodeConfig::default();
        assert_eq!(config.consensus_mode, ConsensusMode::PraosMode);
    }

    #[test]
    fn test_consensus_mode_genesis_from_json() {
        let json = r#"{"ConsensusMode": "GenesisMode"}"#;
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.consensus_mode, ConsensusMode::GenesisMode);
    }

    #[test]
    fn test_consensus_mode_cardano_node_canonical_values() {
        // Verified against a real cardano-node 11.0.1 binary: it rejects
        // "Genesis"/"Praos" outright (`expected one of the tags
        // ["GenesisMode","PraosMode"], but found tag "Genesis"`). A
        // cardano-node config file must work verbatim with dugite, so these
        // are the values that matter for that goal.
        let config: NodeConfig =
            serde_json::from_str(r#"{"ConsensusMode": "GenesisMode"}"#).unwrap();
        assert_eq!(config.consensus_mode, ConsensusMode::GenesisMode);
        let config: NodeConfig = serde_json::from_str(r#"{"ConsensusMode": "PraosMode"}"#).unwrap();
        assert_eq!(config.consensus_mode, ConsensusMode::PraosMode);
        // Legacy dugite-only spellings remain accepted as aliases — earlier
        // shipped dugite configs used these under the (wrong) belief they
        // were cardano-node's canonical spelling; real cardano-node rejects
        // both.
        let config: NodeConfig = serde_json::from_str(r#"{"ConsensusMode": "Genesis"}"#).unwrap();
        assert_eq!(config.consensus_mode, ConsensusMode::GenesisMode);
        let config: NodeConfig = serde_json::from_str(r#"{"ConsensusMode": "Praos"}"#).unwrap();
        assert_eq!(config.consensus_mode, ConsensusMode::PraosMode);
    }

    #[test]
    fn test_consensus_mode_serializes_to_cardano_node_value() {
        // Round-trip emits the cardano-node canonical strings — the ones a
        // real cardano-node binary actually accepts, not the short forms
        // dugite used to treat as canonical (see the doc comments on
        // `ConsensusMode` for how that was verified and corrected).
        assert_eq!(
            serde_json::to_string(&ConsensusMode::GenesisMode).unwrap(),
            r#""GenesisMode""#
        );
        assert_eq!(
            serde_json::to_string(&ConsensusMode::PraosMode).unwrap(),
            r#""PraosMode""#
        );
    }

    // ── LowLevelGenesisOptions (cardano-node GenesisConfigFlags) ────────────

    #[test]
    fn test_low_level_genesis_options_absent_yields_defaults() {
        // cardano-node `defaultGenesisConfigFlags`: all subsystems enabled,
        // every tunable at its upstream default.
        let config: NodeConfig = serde_json::from_str("{}").unwrap();
        let opts = config.low_level_genesis_options.unwrap_or_default();
        assert!(opts.enable_csj);
        assert!(opts.enable_loe_and_gdd);
        assert!(opts.enable_lop);
        assert_eq!(opts.effective_block_fetch_grace_period_secs(), 10.0);
        assert_eq!(opts.effective_bucket_capacity(), 100_000);
        assert_eq!(opts.effective_bucket_rate(), 500);
        assert_eq!(opts.effective_csj_jump_size(), 4320);
        assert_eq!(opts.effective_gdd_rate_limit_secs(), 1.0);
    }

    #[test]
    fn test_low_level_genesis_options_cardano_node_field_names() {
        // Field names from cardano-node 11.0.1 Cardano.Node.Orphans
        // (FromJSON GenesisConfigFlags): EnableCSJ, EnableLoEAndGDD, EnableLoP,
        // BlockFetchGracePeriod, BucketCapacity, BucketRate, CSJJumpSize,
        // GDDRateLimit — all optional.
        let json = r#"{
            "ConsensusMode": "GenesisMode",
            "LowLevelGenesisOptions": {
                "EnableCSJ": false,
                "EnableLoP": true,
                "BlockFetchGracePeriod": 22.5,
                "BucketCapacity": 50000,
                "CSJJumpSize": 1000
            }
        }"#;
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        let opts = config.low_level_genesis_options.unwrap();
        assert!(!opts.enable_csj);
        assert!(opts.enable_loe_and_gdd); // absent → default true
        assert!(opts.enable_lop);
        assert_eq!(opts.effective_block_fetch_grace_period_secs(), 22.5);
        assert_eq!(opts.effective_bucket_capacity(), 50_000);
        assert_eq!(opts.effective_bucket_rate(), 500); // absent → default
        assert_eq!(opts.effective_csj_jump_size(), 1000);
        assert_eq!(opts.effective_gdd_rate_limit_secs(), 1.0); // absent → default
    }

    // ── ConsensusMode CLI/JSON resolution (#535) ─────────────────────────────

    #[test]
    fn test_resolve_consensus_mode_cli_overrides_config() {
        // CLI explicitly says praos → wins over config GenesisMode.
        assert_eq!(
            resolve_consensus_mode(Some("praos"), ConsensusMode::GenesisMode),
            ("praos", "cli")
        );
        // CLI explicitly says genesis → wins over config PraosMode.
        assert_eq!(
            resolve_consensus_mode(Some("genesis"), ConsensusMode::PraosMode),
            ("genesis", "cli")
        );
    }

    #[test]
    fn test_resolve_consensus_mode_config_used_when_cli_absent() {
        // No CLI flag → JSON config GenesisMode is honoured (#535 main bug).
        assert_eq!(
            resolve_consensus_mode(None, ConsensusMode::GenesisMode),
            ("genesis", "config")
        );
        // No CLI flag, config PraosMode → praos.
        assert_eq!(
            resolve_consensus_mode(None, ConsensusMode::PraosMode),
            ("praos", "config")
        );
    }

    #[test]
    fn test_resolve_consensus_mode_unexpected_cli_falls_back_to_config() {
        // clap normally rejects unknown values via `value_parser`, but the
        // helper must be total — if a future caller bypasses clap we fall
        // back to the JSON source-of-truth rather than panic.
        assert_eq!(
            resolve_consensus_mode(Some("weird"), ConsensusMode::GenesisMode),
            ("genesis", "config")
        );
    }

    #[test]
    fn test_consensus_mode_as_runtime_str() {
        assert_eq!(ConsensusMode::PraosMode.as_runtime_str(), "praos");
        assert_eq!(ConsensusMode::GenesisMode.as_runtime_str(), "genesis");
    }

    // ── Genesis sync targets ────────────────────────────────────────────────

    #[test]
    fn test_sync_targets_from_json() {
        let json = r#"{
            "SyncTargetNumberOfActiveBigLedgerPeers": 25,
            "MinBigLedgerPeersForTrustedState": 10
        }"#;
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.sync_target_number_of_active_big_ledger_peers, 25);
        assert_eq!(config.min_big_ledger_peers_for_trusted_state, 10);
    }

    // ── AcceptedConnectionsLimit ────────────────────────────────────────────

    #[test]
    fn test_accepted_connections_limit_from_json() {
        // Short keys matching Haskell's hand-written FromJSON instance.
        let json = r#"{
            "AcceptedConnectionsLimit": {
                "hardLimit": 256,
                "softLimit": 200,
                "delay": 2.0
            }
        }"#;
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        let limit = config.accepted_connections_limit.unwrap();
        assert_eq!(limit.hard_limit, 256);
        assert_eq!(limit.soft_limit, 200);
        assert!((limit.delay - 2.0_f64).abs() < f64::EPSILON);
    }

    #[test]
    fn test_accepted_connections_limit_backward_compat_aliases() {
        // Old long camelCase keys must still parse via serde aliases.
        let json = r#"{
            "AcceptedConnectionsLimit": {
                "acceptedConnectionsHardLimit": 300,
                "acceptedConnectionsSoftLimit": 250,
                "acceptedConnectionsDelay": 3
            }
        }"#;
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        let limit = config.accepted_connections_limit.unwrap();
        assert_eq!(limit.hard_limit, 300);
        assert_eq!(limit.soft_limit, 250);
        assert!((limit.delay - 3.0_f64).abs() < f64::EPSILON);
    }

    // ── Connection timeouts ─────────────────────────────────────────────────

    #[test]
    fn test_connection_timeouts_from_json() {
        let json = r#"{
            "ProtocolIdleTimeout": 10,
            "TimeWaitTimeout": 120,
            "EgressPollInterval": 20
        }"#;
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        assert!((config.protocol_idle_timeout - 10.0_f64).abs() < f64::EPSILON);
        assert!((config.time_wait_timeout - 120.0_f64).abs() < f64::EPSILON);
        assert!((config.egress_poll_interval - 20.0_f64).abs() < f64::EPSILON);
    }

    #[test]
    fn test_connection_timeouts_fractional() {
        // Fractional seconds must parse correctly — Haskell uses DiffTime.
        let json = r#"{
            "ProtocolIdleTimeout": 5.5,
            "TimeWaitTimeout": 60.25,
            "EgressPollInterval": 0.1,
            "ChainSyncIdleTimeout": 3373.5
        }"#;
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        assert!((config.protocol_idle_timeout - 5.5_f64).abs() < f64::EPSILON);
        assert!((config.time_wait_timeout - 60.25_f64).abs() < f64::EPSILON);
        assert!((config.egress_poll_interval - 0.1_f64).abs() < f64::EPSILON);
        assert!((config.chain_sync_idle_timeout.unwrap() - 3373.5_f64).abs() < f64::EPSILON);
    }

    // ── All new fields absent → defaults ────────────────────────────────────

    /// `TxSubmissionInitDelay`: 60 s when absent or `null` (`.:?` of aeson reads `null` as
    /// absent), seconds with a fraction otherwise, and zero is no wait.
    #[test]
    fn test_tx_submission_init_delay() {
        use std::time::Duration;
        let delay = |json: &str| {
            serde_json::from_str::<NodeConfig>(json)
                .unwrap()
                .effective_tx_submission_init_delay()
        };
        assert_eq!(delay("{}"), Duration::from_secs(60));
        assert_eq!(
            delay(r#"{"TxSubmissionInitDelay": null}"#),
            Duration::from_secs(60)
        );
        assert_eq!(
            delay(r#"{"TxSubmissionInitDelay": 2.5}"#),
            Duration::from_millis(2500)
        );
        assert_eq!(delay(r#"{"TxSubmissionInitDelay": 0}"#), Duration::ZERO);
        assert_eq!(delay(r#"{"TxSubmissionInitDelay": -1}"#), Duration::ZERO);
        // Not a number: the file is refused, as cardano-node refuses it.
        assert!(serde_json::from_str::<NodeConfig>(r#"{"TxSubmissionInitDelay": "60"}"#).is_err());
    }

    #[test]
    fn test_new_config_fields_absent_use_defaults() {
        let json = r#"{}"#;
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.consensus_mode, ConsensusMode::PraosMode);
        assert_eq!(config.sync_target_number_of_active_big_ledger_peers, 30);
        assert_eq!(
            config.sync_target_number_of_established_big_ledger_peers,
            40
        );
        assert_eq!(config.sync_target_number_of_known_big_ledger_peers, 100);
        assert_eq!(config.min_big_ledger_peers_for_trusted_state, 5);
        assert!((config.protocol_idle_timeout - 5.0_f64).abs() < f64::EPSILON);
        assert!((config.time_wait_timeout - 60.0_f64).abs() < f64::EPSILON);
        assert!((config.egress_poll_interval - 0.0_f64).abs() < f64::EPSILON);
        assert!(config.accepted_connections_limit.is_none());
        assert!(config.chain_sync_idle_timeout.is_none());
    }

    // ── Peer target ordering validation tests ─────────────────────────

    #[test]
    fn test_validate_known_less_than_established_fails() {
        let config = NodeConfig {
            target_number_of_known_peers: 10,
            target_number_of_established_peers: 20,
            ..NodeConfig::default()
        };
        let err = config.validate(Path::new(".")).unwrap_err();
        let msg = err.to_string();
        // New format: "[deadline] established (20) must be <= known (10)"
        assert!(
            msg.contains("[deadline]") && msg.contains("established"),
            "expected deadline/established in error, got: {msg}"
        );
    }

    #[test]
    fn test_validate_established_less_than_active_fails() {
        let config = NodeConfig {
            target_number_of_established_peers: 5,
            target_number_of_active_peers: 10,
            ..NodeConfig::default()
        };
        let err = config.validate(Path::new(".")).unwrap_err();
        let msg = err.to_string();
        // New format: "[deadline] active (10) must be <= established (5)"
        assert!(
            msg.contains("[deadline]") && msg.contains("active"),
            "expected deadline/active in error, got: {msg}"
        );
    }

    #[test]
    fn test_validate_blp_known_less_than_established_fails() {
        let config = NodeConfig {
            target_number_of_known_big_ledger_peers: 3,
            target_number_of_established_big_ledger_peers: 10,
            ..NodeConfig::default()
        };
        let err = config.validate(Path::new(".")).unwrap_err();
        let msg = err.to_string();
        // New format: "[deadline] established_big_ledger_peers (10) must be <= known_big_ledger_peers (3)"
        assert!(
            msg.contains("[deadline]") && msg.contains("big_ledger_peers"),
            "expected deadline/big_ledger_peers in error, got: {msg}"
        );
    }

    #[test]
    fn test_validate_genesis_sync_targets() {
        // Invalid sync targets (established > known) must fail regardless of ConsensusMode.
        let config = NodeConfig {
            sync_target_number_of_known_peers: 5,
            sync_target_number_of_established_peers: 10,
            ..NodeConfig::default()
        };
        let err = config.validate(Path::new(".")).unwrap_err();
        assert!(
            err.to_string().contains("[sync]"),
            "expected [sync] label in error, got: {err}"
        );
    }

    #[test]
    fn test_validate_sync_targets_always_checked() {
        // Invalid sync targets must fail in PraosMode too (Haskell validates both
        // deadline and sync targets unconditionally, not just in GenesisMode).
        let config = NodeConfig {
            consensus_mode: ConsensusMode::PraosMode,
            sync_target_number_of_known_peers: 5,
            sync_target_number_of_established_peers: 10,
            ..NodeConfig::default()
        };
        let err = config.validate(Path::new(".")).unwrap_err();
        assert!(
            err.to_string().contains("[sync]"),
            "expected [sync] label in error, got: {err}"
        );
    }

    #[test]
    fn test_validate_root_exceeds_known_fails() {
        // root > known violates the third ordering invariant.
        let config = NodeConfig {
            target_number_of_root_peers: 200,
            target_number_of_known_peers: 150,
            ..NodeConfig::default()
        };
        let err = config.validate(Path::new(".")).unwrap_err();
        assert!(
            err.to_string().contains("root"),
            "expected root in error, got: {err}"
        );
    }

    #[test]
    fn test_validate_active_exceeds_100_fails() {
        // active > 100 violates the upper-bound safety limit.
        let config = NodeConfig {
            target_number_of_active_peers: 101,
            target_number_of_established_peers: 200,
            target_number_of_known_peers: 500,
            ..NodeConfig::default()
        };
        let err = config.validate(Path::new(".")).unwrap_err();
        assert!(
            err.to_string().contains("active") && err.to_string().contains("100"),
            "expected active/100 in error, got: {err}"
        );
    }

    #[test]
    fn test_validate_blp_upper_bounds() {
        // established_big_ledger_peers > 1000 violates the upper bound.
        let config = NodeConfig {
            target_number_of_active_big_ledger_peers: 5,
            target_number_of_established_big_ledger_peers: 1001,
            target_number_of_known_big_ledger_peers: 5000,
            ..NodeConfig::default()
        };
        let err = config.validate(Path::new(".")).unwrap_err();
        assert!(
            err.to_string().contains("big_ledger_peers") && err.to_string().contains("1000"),
            "expected big_ledger_peers/1000 in error, got: {err}"
        );
    }

    // ── NodeConfig::load: the file `run_node` reads (#1120) ────────────────

    fn repo_root() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn envelope_fixture(network: &str, file: &str) -> serde_json::Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/cardano-config-v2")
            .join(network)
            .join(file);
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// `NodeConfig::load` on `doc` written to a temporary `name`, as `{e:#}`.
    fn load_error(name: &str, contents: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, contents).unwrap();
        match NodeConfig::load(&path) {
            Ok(c) => panic!("{name} loaded: genesis {:?}", c.shelley_genesis_file),
            Err(e) => format!("{e:#}"),
        }
    }

    #[test]
    fn load_refuses_a_config_path_that_does_not_exist() {
        let dir = tempfile::tempdir().unwrap();
        let err = NodeConfig::load(&dir.path().join("config.json")).unwrap_err();
        assert!(
            format!("{err:#}").contains("Failed to read config file"),
            "{err:#}"
        );
    }

    /// Each of the four era genesis files is required in the flat form, as
    /// cardano-node's legacy parser requires it (`POM.hs` L583-640).
    #[test]
    fn load_refuses_a_flat_config_without_any_one_genesis_file() {
        let shipped: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(
                repo_root()
                    .join("crates/dugite-node/tests/fixtures/flat-config/preprod.config.json"),
            )
            .unwrap(),
        )
        .unwrap();
        for key in [
            "ByronGenesisFile",
            "ShelleyGenesisFile",
            "AlonzoGenesisFile",
            "ConwayGenesisFile",
        ] {
            let mut doc = shipped.clone();
            doc.as_object_mut().unwrap().remove(key);
            let err = load_error("config.json", &doc.to_string());
            assert!(
                err.contains(key) && err.contains("no network identity"),
                "{key}: {err}"
            );
        }
        // An empty document is not a configuration either.
        let err = load_error("config.json", "{}");
        assert!(err.contains("ByronGenesisFile"), "{err}");
    }

    #[test]
    fn load_refuses_an_envelope_of_an_unsupported_version() {
        let mut doc = envelope_fixture("mainnet", "mainnet-config.json");
        doc["Version"] = serde_json::json!(3);
        let err = load_error("config.json", &doc.to_string());
        assert!(
            err.contains("unsupported configuration version: 3"),
            "{err}"
        );
    }

    #[test]
    fn load_refuses_an_envelope_without_any_one_genesis_file_or_hash() {
        let published = envelope_fixture("preprod", "config.json");
        for key in [
            "ByronGenesisFile",
            "ByronGenesisHash",
            "ShelleyGenesisFile",
            "ShelleyGenesisHash",
            "AlonzoGenesisFile",
            "AlonzoGenesisHash",
            "ConwayGenesisFile",
            "ConwayGenesisHash",
        ] {
            let mut doc = published.clone();
            doc["Configuration"]["Protocol"]
                .as_object_mut()
                .unwrap()
                .remove(key);
            let err = load_error("config.json", &doc.to_string());
            assert!(
                err.contains(key) && err.contains("no network identity"),
                "{key}: {err}"
            );
        }
    }

    /// The Byron output-address network check (`validateTxOutNM`) infers
    /// `RequiresNetworkMagic` from the protocol magic: `RequiresNoMagic` for
    /// mainnet, `RequiresMagic` for every other network. That is cardano-node's
    /// own configuration of the networks this node ships: pin it against the
    /// shipped configs so the two cannot drift apart.
    #[test]
    fn the_shipped_configs_agree_with_the_inferred_requires_network_magic() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
        for (file, magic, expected) in [
            ("mainnet/config.json", 764_824_073u64, "RequiresNoMagic"),
            ("mainnet/config-csj.json", 764_824_073, "RequiresNoMagic"),
            ("preprod/config.json", 1, "RequiresMagic"),
            ("preview/config.json", 2, "RequiresMagic"),
        ] {
            let path = root.join(file);
            if !path.exists() {
                continue;
            }
            // The setting lives under `Configuration.Protocol` in an envelope,
            // under `Protocol` or at the top level in the flat form.
            let json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let configured = json["Configuration"]["Protocol"]["RequiresNetworkMagic"]
                .as_str()
                .or_else(|| json["Protocol"]["RequiresNetworkMagic"].as_str())
                .or_else(|| json["RequiresNetworkMagic"].as_str())
                // absent: the node's default (`default_requires_network_magic`)
                .or(Some("RequiresMagic"));
            let inferred = if magic == 764_824_073 {
                "RequiresNoMagic"
            } else {
                "RequiresMagic"
            };
            assert_eq!(inferred, expected, "{file}");
            assert_eq!(configured, Some(expected), "{file}");
        }
    }

    #[test]
    fn load_reads_the_published_envelopes() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cardano-config-v2");
        let mainnet = NodeConfig::load(&dir.join("mainnet/mainnet-config.json")).unwrap();
        assert_eq!(
            mainnet.byron_genesis_file.as_deref(),
            Some("mainnet-byron-genesis.json")
        );
        assert_eq!(
            mainnet.byron_genesis_hash.as_deref(),
            Some("5f20df933584822601f9e3f8c024eb5eb252fe8cefb24d1317dc3d432e940ebb")
        );
        assert_eq!(mainnet.consensus_mode, ConsensusMode::GenesisMode);
        assert_eq!(
            mainnet.checkpoints_file.as_deref(),
            Some("mainnet-checkpoints.json")
        );
        assert_eq!(
            mainnet.requires_network_magic.as_deref(),
            Some("RequiresNoMagic")
        );
        let preview = NodeConfig::load(&dir.join("preview/config.json")).unwrap();
        assert_eq!(preview.test_shelley_hard_fork_at_epoch, Some(0));
        assert_eq!(preview.test_mary_hard_fork_at_epoch, Some(0));
        assert!(!preview.experimental_hard_forks_enabled);
        assert_eq!(
            preview.requires_network_magic.as_deref(),
            Some("RequiresMagic")
        );
    }

    /// The TOML form goes through the same reader.
    #[test]
    fn load_reads_toml_in_both_dialects_and_refuses_it_without_genesis() {
        let flat = r#"
ByronGenesisFile = "b.json"
ShelleyGenesisFile = "s.json"
AlonzoGenesisFile = "a.json"
ConwayGenesisFile = "c.json"
TargetNumberOfActivePeers = 7
"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, flat).unwrap();
        let c = NodeConfig::load(&path).unwrap();
        assert_eq!(c.target_number_of_active_peers, 7);
        assert_eq!(c.conway_genesis_file.as_deref(), Some("c.json"));

        let enveloped = r#"
Version = 2
[Configuration.Protocol]
ByronGenesisFile = "b.json"
ByronGenesisHash = "aa"
ShelleyGenesisFile = "s.json"
ShelleyGenesisHash = "bb"
AlonzoGenesisFile = "a.json"
AlonzoGenesisHash = "cc"
ConwayGenesisFile = "c.json"
ConwayGenesisHash = "dd"
"#;
        std::fs::write(&path, enveloped).unwrap();
        let c = NodeConfig::load(&path).unwrap();
        assert_eq!(c.shelley_genesis_file.as_deref(), Some("s.json"));

        let err = load_error("config.toml", "TargetNumberOfActivePeers = 7\n");
        assert!(err.contains("ByronGenesisFile"), "{err}");
    }

    // ── The mempool's validation timeouts ───────────────────────────────────────────────────
    //
    // cardano-node 11.2.4 `POM.hs` L939-946: all three set, or none (then 1 / 1.5 / 5 seconds).

    fn timeouts_of(soft: Option<f64>, hard: Option<f64>, capacity: Option<f64>) -> String {
        let config = NodeConfig {
            mempool_timeout_soft: soft,
            mempool_timeout_hard: hard,
            mempool_timeout_capacity: capacity,
            ..NodeConfig::default()
        };
        match config.mempool_timeouts() {
            Ok(t) => format!("{}/{}/{}", t.soft, t.hard, t.capacity),
            Err(e) => format!("error: {e}"),
        }
    }

    #[test]
    fn unset_mempool_timeouts_are_haskells_defaults() {
        assert_eq!(timeouts_of(None, None, None), "1s/1.5s/5s");
    }

    #[test]
    fn set_mempool_timeouts_are_used() {
        assert_eq!(timeouts_of(Some(0.5), Some(2.0), Some(10.0)), "0.5s/2s/10s");
    }

    #[test]
    fn some_but_not_all_mempool_timeouts_are_refused_as_cardano_node_refuses_them() {
        for (s, h, c) in [
            (Some(1.0), None, None),
            (None, Some(1.5), None),
            (None, None, Some(5.0)),
            (Some(1.0), Some(1.5), None),
            (Some(1.0), None, Some(5.0)),
            (None, Some(1.5), Some(5.0)),
        ] {
            assert_eq!(
                timeouts_of(s, h, c),
                "error: Mempool timeouts must be either all set or all unset",
                "{s:?} {h:?} {c:?}"
            );
        }
    }

    /// `POM.hs` L939-947 checks nothing but all-or-none, and aeson's `FromJSON DiffTime` takes any
    /// JSON number: negative and zero values start the node, and are what the mempool compares.
    #[test]
    fn negative_and_zero_mempool_timeouts_are_accepted_as_cardano_node_accepts_them() {
        assert_eq!(
            timeouts_of(Some(-1.0), Some(0.0), Some(-0.5)),
            "-1s/0s/-0.5s"
        );
        let config = NodeConfig {
            mempool_timeout_soft: Some(-1.0),
            mempool_timeout_hard: Some(-1.5),
            mempool_timeout_capacity: Some(-5.0),
            ..NodeConfig::default()
        };
        assert!(config.mempool_timeouts().is_ok());
    }

    /// A number the format could deliver that is not a number of seconds at all.
    #[test]
    fn a_mempool_timeout_that_is_not_finite_is_refused() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let got = timeouts_of(Some(bad), Some(1.5), Some(5.0));
            assert!(
                got.starts_with("error: MempoolTimeoutSoft must be a number of seconds"),
                "{bad}: {got}"
            );
        }
    }

    /// Only a JSON number is a `DiffTime` (`withBoundedScientific`): a string is refused.
    #[test]
    fn a_mempool_timeout_given_as_a_string_is_refused() {
        let mut v = serde_json::to_value(NodeConfig::default()).unwrap();
        v.as_object_mut()
            .unwrap()
            .insert("MempoolTimeoutSoft".into(), serde_json::json!("1"));
        assert!(serde_json::from_value::<NodeConfig>(v).is_err());
    }

    #[test]
    fn validate_refuses_a_partial_set_of_mempool_timeouts() {
        let config = NodeConfig {
            mempool_timeout_hard: Some(1.5),
            ..NodeConfig::default()
        };
        let err = config.validate(Path::new(".")).unwrap_err().to_string();
        assert_eq!(err, "Mempool timeouts must be either all set or all unset");
    }

    #[test]
    fn the_flat_keys_deserialise_into_the_timeouts() {
        let mut v = serde_json::to_value(NodeConfig::default()).unwrap();
        let obj = v.as_object_mut().unwrap();
        obj.insert("MempoolTimeoutSoft".into(), serde_json::json!(2));
        obj.insert("MempoolTimeoutHard".into(), serde_json::json!(3.5));
        obj.insert("MempoolTimeoutCapacity".into(), serde_json::json!(9.0));
        let config: NodeConfig = serde_json::from_value(v).unwrap();
        let t = config.mempool_timeouts().unwrap();
        assert_eq!(
            (t.soft.as_nanos(), t.hard.as_nanos(), t.capacity.as_nanos()),
            (2_000_000_000, 3_500_000_000, 9_000_000_000)
        );
    }

    // ── Peer-target defaults per role (cardano-node 11.2.4 `POM.hs` L867-872) ─────────

    const GENESIS_FILES: &str = r#""ByronGenesisFile": "b.json", "ShelleyGenesisFile": "s.json",
        "AlonzoGenesisFile": "a.json", "ConwayGenesisFile": "c.json""#;

    fn flat_doc(extra: &str) -> serde_json::Value {
        serde_json::from_str(&format!("{{{GENESIS_FILES}{extra}}}")).unwrap()
    }

    fn deadline_targets(c: &NodeConfig) -> [usize; 7] {
        [
            c.target_number_of_root_peers,
            c.target_number_of_known_peers,
            c.target_number_of_established_peers,
            c.target_number_of_active_peers,
            c.target_number_of_known_big_ledger_peers,
            c.target_number_of_established_big_ledger_peers,
            c.target_number_of_active_big_ledger_peers,
        ]
    }

    fn sync_targets(c: &NodeConfig) -> [usize; 8] {
        [
            c.sync_target_number_of_root_peers,
            c.sync_target_number_of_known_peers,
            c.sync_target_number_of_established_peers,
            c.sync_target_number_of_active_peers,
            c.sync_target_number_of_known_big_ledger_peers,
            c.sync_target_number_of_established_big_ledger_peers,
            c.sync_target_number_of_active_big_ledger_peers,
            c.min_big_ledger_peers_for_trusted_state,
        ]
    }

    /// `defaultDeadlineTargets Relay` (root 60, known 150, established 30, active 20, BLP
    /// 15/10/5), `defaultSyncTargets` (0/150/10/5, BLP 100/40/30) and
    /// `defaultNumberOfBigLedgerPeers` (5).
    #[test]
    fn a_relay_without_targets_gets_the_relay_defaults() {
        let c = NodeConfig::from_document_for_role(flat_doc(""), NodeRole::Relay).unwrap();
        assert_eq!(deadline_targets(&c), [60, 150, 30, 20, 15, 10, 5]);
        assert_eq!(sync_targets(&c), [0, 150, 10, 5, 100, 40, 30, 5]);
    }

    /// `defaultDeadlineTargets BlockProducer`: root 100 and known 100, the rest as a relay's.
    #[test]
    fn a_block_producer_without_targets_gets_the_block_producer_defaults() {
        let c = NodeConfig::from_document_for_role(flat_doc(""), NodeRole::BlockProducer).unwrap();
        assert_eq!(deadline_targets(&c), [100, 100, 30, 20, 15, 10, 5]);
        assert_eq!(sync_targets(&c), [0, 150, 10, 5, 100, 40, 30, 5]);
    }

    /// `POM.hs` `<>!`: a target the file states wins over the role's default.
    #[test]
    fn the_config_file_overrides_the_role_defaults() {
        let extra = r#", "TargetNumberOfRootPeers": 7, "TargetNumberOfKnownPeers": 9"#;
        for role in [NodeRole::Relay, NodeRole::BlockProducer] {
            let c = NodeConfig::from_document_for_role(flat_doc(extra), role).unwrap();
            assert_eq!(
                (
                    c.target_number_of_root_peers,
                    c.target_number_of_known_peers
                ),
                (7, 9),
                "{role:?}"
            );
        }
    }

    /// The same override through a `cardano-config` envelope, whose key is the
    /// `Deadline`-prefixed one.
    #[test]
    fn an_enveloped_config_overrides_the_role_defaults_too() {
        let doc = serde_json::json!({
            "Version": 2,
            "Configuration": {
                "Network": {"DeadlineTargetNumberOfRootPeers": 7},
                "Protocol": {
                    "ByronGenesisFile": "b.json", "ByronGenesisHash": "00",
                    "ShelleyGenesisFile": "s.json", "ShelleyGenesisHash": "00",
                    "AlonzoGenesisFile": "a.json", "AlonzoGenesisHash": "00",
                    "ConwayGenesisFile": "c.json", "ConwayGenesisHash": "00"
                }
            }
        });
        let c = NodeConfig::from_document_for_role(doc, NodeRole::BlockProducer).unwrap();
        assert_eq!(c.target_number_of_root_peers, 7, "stated: kept");
        assert_eq!(
            c.target_number_of_known_peers, 100,
            "not stated: the producer's"
        );
    }

    /// `AllowNonPublicLedgerPeers` is off unless stated, and is read from the
    /// flat form and from an envelope (a dugite extension key there).
    #[test]
    fn allow_non_public_ledger_peers_is_off_unless_stated() {
        let off = NodeConfig::from_document_for_role(flat_doc(""), NodeRole::Relay).unwrap();
        assert!(!off.allow_non_public_ledger_peers);
        let on = NodeConfig::from_document_for_role(
            flat_doc(r#", "AllowNonPublicLedgerPeers": true"#),
            NodeRole::Relay,
        )
        .unwrap();
        assert!(on.allow_non_public_ledger_peers);
        let doc = serde_json::json!({
            "Version": 2,
            "Configuration": {
                "AllowNonPublicLedgerPeers": true,
                "Protocol": {
                    "ByronGenesisFile": "b.json", "ByronGenesisHash": "00",
                    "ShelleyGenesisFile": "s.json", "ShelleyGenesisHash": "00",
                    "AlonzoGenesisFile": "a.json", "AlonzoGenesisHash": "00",
                    "ConwayGenesisFile": "c.json", "ConwayGenesisHash": "00"
                }
            }
        });
        let enveloped = NodeConfig::from_document_for_role(doc, NodeRole::Relay).unwrap();
        assert!(enveloped.allow_non_public_ledger_peers);
    }

    fn enveloped_doc(limits: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "Version": 2,
            "Configuration": {
                "Network": { "AcceptedConnectionsLimit": limits },
                "Protocol": {
                    "ByronGenesisFile": "b.json", "ByronGenesisHash": "00",
                    "ShelleyGenesisFile": "s.json", "ShelleyGenesisHash": "00",
                    "AlonzoGenesisFile": "a.json", "AlonzoGenesisHash": "00",
                    "ConwayGenesisFile": "c.json", "ConwayGenesisHash": "00"
                }
            }
        })
    }

    /// ouroboros-network's `FromJSON AcceptedConnectionsLimit` asks for all three
    /// members with `.:`, and cardano-node reads a flat file with it: a file that
    /// leaves one out does not start there, and does not start here. The message
    /// names what is missing.
    #[test]
    fn a_flat_file_must_give_every_member_of_the_accepted_connections_limit() {
        let read = |limits: &str| {
            NodeConfig::from_document_for_role(
                flat_doc(&format!(r#", "AcceptedConnectionsLimit": {limits}"#)),
                NodeRole::Relay,
            )
        };
        for (limits, missing) in [
            (r#"{ "hardLimit": 600 }"#, "softLimit, delay"),
            (r#"{ "hardLimit": 600, "softLimit": 500 }"#, "delay"),
            (r#"{ "softLimit": 500, "delay": 5 }"#, "hardLimit"),
            (r#"{}"#, "hardLimit, softLimit, delay"),
        ] {
            let error = format!("{:#}", read(limits).expect_err(limits));
            assert!(
                error.contains(&format!(
                    "AcceptedConnectionsLimit does not give {missing}:"
                )),
                "{limits}: {error}"
            );
        }

        // All three, the key left out, and the older names are read as before.
        let whole = read(r#"{ "hardLimit": 600, "softLimit": 500, "delay": 2.5 }"#).unwrap();
        let limit = whole.accepted_connections_limit.unwrap();
        assert_eq!((limit.hard_limit, limit.soft_limit), (600, 500));
        assert!((limit.delay - 2.5).abs() < f64::EPSILON);
        let absent = NodeConfig::from_document_for_role(flat_doc(""), NodeRole::Relay).unwrap();
        assert!(absent.accepted_connections_limit.is_none());
        let older = read(
            r#"{ "acceptedConnectionsHardLimit": 300, "acceptedConnectionsSoftLimit": 250,
                 "acceptedConnectionsDelay": 3 }"#,
        )
        .unwrap();
        assert_eq!(older.accepted_connections_limit.unwrap().hard_limit, 300);
    }

    /// The flat reader of cardano-node has no check of soft against hard, so a flat
    /// file with the soft limit above the hard one starts there, and here.
    #[test]
    fn a_flat_file_may_have_its_soft_limit_above_the_hard_one() {
        let c = NodeConfig::from_document_for_role(
            flat_doc(
                r#", "AcceptedConnectionsLimit": { "hardLimit": 99, "softLimit": 384, "delay": 5 }"#,
            ),
            NodeRole::Relay,
        )
        .unwrap();
        let limit = c.accepted_connections_limit.unwrap();
        assert_eq!((limit.hard_limit, limit.soft_limit), (99, 384));
    }

    /// cardano-config's check of the enveloped form: the soft limit is no greater
    /// than the hard one, with the defaults (512, 384) standing in for what the file
    /// leaves out. Members may be left out there.
    #[test]
    fn an_enveloped_file_with_its_soft_limit_above_the_hard_one_is_refused() {
        let read = |limits: serde_json::Value| {
            NodeConfig::from_document_for_role(enveloped_doc(limits), NodeRole::Relay)
        };
        for (limits, soft, hard) in [
            // The default soft limit, 384, is above this hard limit.
            (serde_json::json!({ "HardLimit": 99 }), 384, 99),
            // The default hard limit, 512, is below this soft limit.
            (serde_json::json!({ "SoftLimit": 513 }), 513, 512),
            (
                serde_json::json!({ "HardLimit": 3, "SoftLimit": 4, "Delay": 1 }),
                4,
                3,
            ),
        ] {
            let error = format!("{:#}", read(limits.clone()).expect_err("refused"));
            assert!(
                error.contains(&format!(
                    "SoftLimit ({soft}) must be no greater than HardLimit ({hard})"
                )),
                "{limits}: {error}"
            );
        }

        // Equal limits, a file that gives only some members, and none at all.
        for limits in [
            serde_json::json!({ "HardLimit": 384 }),
            serde_json::json!({ "SoftLimit": 512 }),
            serde_json::json!({ "HardLimit": 3, "SoftLimit": 2, "Delay": 1 }),
            serde_json::json!({ "Delay": 9 }),
            serde_json::json!({}),
        ] {
            read(limits.clone()).unwrap_or_else(|e| panic!("{limits}: {e:#}"));
        }
        let plain = serde_json::json!({
            "Version": 2,
            "Configuration": { "Protocol": enveloped_doc(serde_json::json!({}))
                ["Configuration"]["Protocol"].clone() }
        });
        NodeConfig::from_document_for_role(plain, NodeRole::Relay).unwrap();
    }

    /// `hasProtocolFile`: any protocol file makes the node a block producer.
    #[test]
    fn any_protocol_file_makes_a_block_producer() {
        let f = Some(Path::new("k"));
        assert_eq!(
            NodeRole::from_protocol_files(None, None, None),
            NodeRole::Relay
        );
        assert_eq!(
            NodeRole::from_protocol_files(f, None, None),
            NodeRole::BlockProducer
        );
        assert_eq!(
            NodeRole::from_protocol_files(None, f, None),
            NodeRole::BlockProducer
        );
        assert_eq!(
            NodeRole::from_protocol_files(None, None, f),
            NodeRole::BlockProducer
        );
    }
}
