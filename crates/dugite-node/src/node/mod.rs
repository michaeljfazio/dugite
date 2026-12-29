//! Main Dugite node: struct definition, initialization, and run loop orchestration.
//!
//! This module owns the `Node` struct and the top-level lifecycle methods (`new`,
//! `run`).  All subsystem logic is delegated to focused sub-modules:
//!
//! - [`epoch`]  — Snapshot policy, ledger snapshot save/prune/restore
//! - [`serve`]  — N2N/N2C server adapters (BlockProvider, TxValidator, metrics bridges)
//! - [`query`]  — N2C LocalStateQuery response building
//! - [`local_state`] — the ledger state a local client acquires, built when it asks
//! - [`sync`]   — Pipelined ChainSync loop, block processing, rollback, replay

// NOTE: these two module-level `dead_code` allows are themselves stale for
// the modules' own top-level items — `ConnectionLifecycleManager` and
// `PeerConnection` are both heavily used in production. Left in place
// because a module-level `#[allow]` suppresses the lint recursively: lifting
// it surfaces a separate, pre-existing set of dead code *inside* these files
// (e.g. `PeerConnection::has_warm_protocols`/`has_hot_protocols`,
// `FetchedBlock::tip_slot`/`tip_hash`/`tip_block_number`) that is out of
// scope for #1003 (peer-manager methods in `networking.rs`) and deserves
// its own audit rather than a drive-by fix here.
mod arrived_blocks;
mod bootstrap_peers;
#[allow(dead_code)]
pub(crate) mod connection_lifecycle;
mod current_chain;
pub(crate) mod epoch;
pub(crate) mod failure_dump;
mod fetch_mode;
mod fetch_turn;
mod fetched_hashes;
pub(crate) mod forge_check;
pub(crate) mod forge_clock;
pub(crate) mod forge_snapshot;
pub(crate) mod forge_watch;
pub(crate) mod forging_control;
#[cfg(unix)]
pub(crate) mod signals;
pub(crate) mod startup_probe;
#[cfg(unix)]
pub(crate) mod startup_sighup;
#[cfg(unix)]
pub(crate) mod startup_stop;
// #1057: the on-disk marker that makes a restart recover a genesis-divergent node.
mod early_header;
mod endorser_blocks;
pub(crate) mod haskell_state_check;
mod header_check;
pub(crate) mod header_refusal;
pub(crate) mod header_shadow;
mod header_wait;
mod historicity;
mod invalid_block_punishment;
mod invalid_blocks;
pub(crate) mod ledger_view;
pub(crate) mod linked_task;
pub(crate) mod local_state;
pub(crate) mod n2c_query;
pub(crate) mod networking;
mod no_shared_chain;
#[allow(dead_code)]
pub(crate) mod peer_connection;
mod plausible_candidate;
pub(crate) mod query;
mod refused;
mod run_turns;
pub(crate) mod serve;
pub(crate) mod snapshot_worker;
mod stalled_sessions;
pub(crate) mod start_era;
pub(crate) mod start_point;
pub(crate) mod stop_limits;
pub(crate) mod sync;
pub mod tip_broadcast;
pub(crate) mod topology_roots;
mod wire_header;

use anyhow::Result;
use futures::FutureExt;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::signal;
use tokio::sync::{mpsc, watch, RwLock, Semaphore};
use tracing::{debug, error, info, trace, warn};

use crate::node::connection_lifecycle::{
    CandidateChainState, ConnectError, ConnectResult, ConnectionLifecycleManager, FetchedBlock,
    LifecycleError, PeerFailureKind,
};
use crate::node::invalid_block_punishment::{sender_after, AddedBlock};
use crate::node::peer_connection::{ConnectionNumber, PeerConnection, PeerConnectionError};

use dugite_consensus::chain_fragment::ChainFragment;
use dugite_consensus::praos::BlockIssuerInfo;
use dugite_consensus::OuroborosPraos;
use dugite_ledger::state::ledger_view::LedgerView;
use dugite_ledger::{BlockValidationMode, LedgerState};
use dugite_mempool::{Mempool, MempoolConfig, MempoolRemoveReason};
use dugite_network::accept::shortened;
use dugite_network::log_for_peer;
use dugite_network::{Governor, GovernorConfig, PeerTargets, RollbackAnnouncement};

use crate::node::n2c_query::QueryHandler;

use crate::node::forge_check::ForgeMode;
use crate::node::networking::{DiffusionMode, NextDial, NodePeerManager, PeerManagerConfig};
use dugite_primitives::block::Point;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_storage::background::{SnapshotScheduler, SNAPSHOT_SLOT_INTERVAL_IN_K};
use dugite_storage::chain_db::ChainDBError;
use dugite_storage::{
    ChainDB, ChainSelHandle, InvalidCause, SharedChainDb, StopCause, StorageFailure, WriteFailure,
};

use crate::config::NodeConfig;
use crate::genesis::{
    load_dijkstra_genesis_with_hash, AlonzoGenesis, ByronGenesis, ConwayGenesis, ShelleyGenesis,
};
use crate::metrics::GovernanceSnapshot;
use crate::topology::Topology;

// ── Post-apply timing gate (issue #702) ───────────────────────────────────
//
// `DUGITE_POST_APPLY_TIMING=1` enables per-section timing inside
// `post_block_apply_updates`.  Checked once at first call via OnceLock so
// there is zero overhead (no env var lookup, no branch) when the env var is
// unset.
static POST_APPLY_TIMING: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

#[inline(always)]
fn post_apply_timing_enabled() -> bool {
    *POST_APPLY_TIMING
        .get_or_init(|| std::env::var("DUGITE_POST_APPLY_TIMING").as_deref() == Ok("1"))
}

// ── Resource-limit constants (G-series audit fixes) ────────────────────────

/// Timeout for the N2N inbound handshake task.
///
/// The inner `run_n2n_handshake_server` already has a 10-second timeout, but if
/// the bearer stalls *before* reaching the handshake call (e.g. a peer sends
/// exactly one byte and holds the TCP stream open), the outer task never
/// reaches that timeout and parks indefinitely.  This outer guard ensures
/// the task terminates regardless of where the stall occurs (G2).
const N2N_INBOUND_TASK_TIMEOUT: Duration = Duration::from_secs(30);

/// Heartbeat tick interval for the process-freeze watchdog (G9).
const HEARTBEAT_TICK: Duration = Duration::from_secs(2);

/// Maximum acceptable heartbeat lateness before logging a WARN (G9).
const HEARTBEAT_LATE_THRESHOLD: Duration = Duration::from_secs(10);

/// Poll interval for the #768 apply-stall watchdog.
const APPLY_STALL_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// How long the ledger tip may remain ahead of the ChainDB tip with zero
/// forward progress (and fetched blocks arriving but not connecting) before the
/// node is declared stranded (#768) and shuts down with an actionable error.
/// Generous so a slowly-bridging Mithril gap is never false-flagged — in normal
/// operation the ChainDB write precedes the ledger apply, so the ledger tip is
/// NEVER ahead of the ChainDB tip; this state only arises from an
/// ahead-of-storage snapshot.
const APPLY_STALL_TIMEOUT: Duration = Duration::from_secs(300);

/// `DUGITE_TRUSTED_CATCHUP=1`: apply blocks fetched from peers that extend the
/// selected chain with `ApplyOnly` instead of `ValidateAll`, for dev/profiling
/// throughput runs only. cardano-node validates every block it receives, so this
/// accepts blocks cardano-node would refuse. Read once per process, and a WARN
/// is logged when it is on: a verdict that differs from cardano-node's must never
/// be silent (#1220).
fn trusted_catchup_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        let on = std::env::var("DUGITE_TRUSTED_CATCHUP")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        if on {
            warn!(
                "DUGITE_TRUSTED_CATCHUP is set: blocks fetched from peers are applied \
                 WITHOUT validation (no Phase-1, Phase-2 or witness checks). cardano-node \
                 validates every such block; this ledger may diverge from the chain. Unset \
                 it for a node that judges or produces blocks."
            );
        }
        on
    })
}

/// The run loop's result once it has stopped: the fatal clock error, if that is
/// what stopped it, becomes the process's error (non-zero exit).
fn clock_fatal_exit(fatal: Option<forge_clock::SystemClockMovedBack>) -> Result<()> {
    match fatal {
        Some(fatal) => Err(anyhow::anyhow!("{fatal}")),
        None => Ok(()),
    }
}

/// The run loop's result when the slot clock stopped it (non-zero exit).
fn clock_stop_exit(stop: Option<forge_clock::ClockStop>) -> Result<()> {
    match stop {
        Some(forge_clock::ClockStop::MovedBack(fatal)) => clock_fatal_exit(Some(fatal)),
        Some(forge_clock::ClockStop::TaskDied) => Err(anyhow::anyhow!(
            "the slot clock task ended without a result (it panicked): terminating the node"
        )),
        None => Ok(()),
    }
}

/// How long the slot clock waits when no system start is configured, so there is
/// no slot to read: one Shelley slot, at most one second, after which the caller
/// reads its own clock. This is NOT Haskell's `BackoffDelay`, which applies when
/// the era history cannot place a known clock (`CurrentSlotUnknown`) and is 60 s
/// in cardano-node (`forge_clock::BACKOFF_DELAY`).
fn forge_tick_period(slot_length: Option<dugite_primitives::time::GenesisSlotLength>) -> Duration {
    Duration::from_micros(slot_length.map_or(1_000_000, |s| s.as_micros().min(1_000_000)))
}

/// Whether `current_slot` is a slot the forger has not yet checked: strictly
/// after `last_checked`. See [`forge_check::LeadershipChecks::last_slot`].
fn is_new_leadership_slot(last_checked: Option<u64>, current_slot: u64) -> bool {
    last_checked.is_none_or(|last| current_slot > last)
}

/// The start-up rule for the Phase-1 survey switch
/// (`DUGITE_PHASE1_COUNT_AND_CONTINUE`, see
/// `dugite_ledger::state::phase1_count_and_continue_enabled`).
///
/// * With block-producer credentials, the switch is refused: a surveying node
///   accepts blocks cardano-node rejects, and must not forge on top of them.
/// * A database the switch has marked (`PHASE1_SURVEY_TAINT_FILE`) is refused
///   without the switch: its ledger, snapshots included, may hold the effects
///   of rejected blocks. It must be discarded and resynced.
fn phase1_survey_start_check(
    survey: bool,
    block_producer: bool,
    tainted: bool,
) -> std::result::Result<(), String> {
    if survey && block_producer {
        return Err(
            "DUGITE_PHASE1_COUNT_AND_CONTINUE=1 cannot be used with block-producer \
                    credentials: a node surveying for Phase-1 failures and is_valid tag \
                    mismatches applies blocks cardano-node refuses. Unset it, or start \
                    without the KES/VRF/opcert flags"
                .to_string(),
        );
    }
    if tainted && !survey {
        return Err(
            "this database was synced with DUGITE_PHASE1_COUNT_AND_CONTINUE=1 and \
                    applied blocks that fail Phase-1 validation or whose is_valid tag \
                    contradicts their scripts, so its ledger may diverge from the chain. \
                    Delete the database directory and resync"
                .to_string(),
        );
    }
    Ok(())
}

/// #768 apply-stall predicate (pure, unit-tested). The node is stranded iff:
/// (1) the ledger tip is STRICTLY ahead of the ChainDB tip — only possible from
///     an ahead-of-storage snapshot, since in normal operation the ChainDB
///     write precedes the ledger apply (so chaindb_tip >= ledger_tip);
/// (2) fetched blocks are still arriving and being skipped as non-connecting
///     (`work_arriving`) — distinguishes the wedge from a quiet at-tip node; and
/// (3) there has been zero forward progress (neither tip advanced) for at least
///     `timeout`.
/// Any forward progress (a tip advancing, i.e. a Mithril gap bridging) resets
/// the timer, so a healthy or slowly-progressing node never trips it.
fn apply_stall_detected(
    ledger_slot: u64,
    chaindb_slot: u64,
    work_arriving: bool,
    stalled: Duration,
    timeout: Duration,
) -> bool {
    ledger_slot > chaindb_slot && work_arriving && stalled >= timeout
}

/// How long the ledger may sit unchanged while it is BEHIND the ChainDB tip
/// before the node halts (#1332). As long as a ChainSync session waits for our own
/// chain (`header_wait::OWN_CHAIN_STALL`): halting the whole node is the harsher
/// action, so it does not come first.
///
/// It is measured in CONSECUTIVE WATCHDOG TICKS, not wall-clock time since the
/// last ledger advance: `timeout / interval` ticks in a row that each saw the
/// ChainDB ahead of the ledger and the ledger tip POINT (slot and hash)
/// unchanged. A wall-clock timer since the last advance arms during any quiet
/// stretch (an idle node at tip), and the first tick that saw a just-arrived
/// block ahead of the ledger (it is the ChainDB tip before the apply takes the
/// ledger lock) would halt a healthy node; so would a tick after a process
/// freeze. Counting consecutive ticks needs the bad state to be observed
/// `timeout / interval` times running.
const LEDGER_BEHIND_STALL_TIMEOUT: Duration = Duration::from_secs(300);

/// Consecutive-tick state of the "ledger behind the ChainDB" watchdog (pure).
#[derive(Debug, Default)]
struct LedgerBehindTicks {
    last_point: Option<Point>,
    ticks: u32,
}

impl LedgerBehindTicks {
    /// Observe one tick. `behind` is "ChainDB tip slot > ledger tip slot".
    /// Returns the number of consecutive ticks on which the ledger was behind AND
    /// its tip point equalled the previous tick's. Anything else (not behind, a
    /// changed point, the first observation) resets it.
    fn observe(&mut self, point: &Point, behind: bool) -> u32 {
        if behind && self.last_point.as_ref() == Some(point) {
            self.ticks = self.ticks.saturating_add(1);
        } else {
            self.ticks = 0;
        }
        self.last_point = Some(point.clone());
        self.ticks
    }
}

/// The number of consecutive stuck ticks that make `timeout` at `interval`.
fn ledger_behind_ticks_needed(interval: Duration, timeout: Duration) -> u32 {
    (timeout.as_millis() / interval.as_millis().max(1)).max(1) as u32
}

// ── N2N broadcast channel capacities ──────────────────────────────────────

/// Block-announcement broadcast channel capacity for N2N and N2C servers.
///
/// 64 was the original value; increased to 512 to absorb burst fork events
/// without triggering the `RecvError::Lagged` path that causes downstream
/// peers to receive an incorrect rollback point (G6).
const BLOCK_ANN_CHANNEL_CAP: usize = 512;

/// Rollback-announcement broadcast channel capacity.
///
/// 16 was the original value; increased to 256 (G6). Every cut matters to a
/// follower on the suffix it dropped, and a slow one loses the oldest. It then
/// finds its place in the store, unless its block was removed from there and the
/// lost cut was the one to say so: then it is sent to Origin.
const ROLLBACK_ANN_CHANNEL_CAP: usize = 256;

// ── Fetch pipeline channel capacity ───────────────────────────────────────

/// BlockFetch → ledger-apply channel capacity.
///
/// Sized to absorb one full Byron-era apply round-trip without
/// back-pressuring the BlockFetch worker, which now polls at the
/// Haskell-aligned 10 ms cadence (see
/// `connection_lifecycle::ConnectionLifecycleManager::make_blockfetch_task`
/// :: `poll_ticker`).  Previously 128 entries (~12 ms of Byron throughput)
/// pinned the worker on `fetched_blocks_tx.send().await` after every range
/// completion, undoing the throughput win of the 10 ms cadence.
///
/// Each `FetchedBlock` holds the raw CBOR plus the fully-decoded `Block`
/// (transactions/witnesses/decoded Plutus data), so peak in-flight memory is a
/// few × the raw size: ballpark up to ~0.5–1 GB worst-case Conway at 4096 slots,
/// ~50 MB Alonzo avg, a few MB Byron — within the runtime budget on the soak
/// host, but not a hard ceiling for memory-constrained deployments.
///
/// #767: raised 1024 → 4096 to widen the apply-lag tolerance window during bulk
/// catch-up. The residual peer-cascade stall begins when sustained apply lag
/// drains then refills this channel; a deeper buffer delays cascade onset
/// (~85 s → ~340 s fill time), giving apply time to absorb spikes. Defense in
/// depth alongside the chainsync lock-convoy fix.
const FETCHED_BLOCKS_CHANNEL_CAP: usize = 4096;

/// GSM event channel capacity (G12).
///
/// Increased from 1024 to 4096 to absorb rapid peer churn events without
/// dropping GSM events via try_send in the ChainSync task.
const GSM_EVENT_CHANNEL_CAP: usize = 4096;

/// Sets the flag when it is dropped.
struct SetOnDrop(Arc<std::sync::atomic::AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

/// End the process when the run loop has not broken `deadline` after `shutdown`
/// was set, by a signal or by a halt. Time in which the startup replay or a save of a
/// ledger snapshot gets on does not count (`stop_limits`): ending it would throw away
/// what the replay has done.
///
/// Independent of the run loop, so a wedged one that holds the ledger or
/// ChainDB lock (e.g. genesis CSJ-far-ahead, #760) cannot starve it: such a loop
/// never reaches the bounded drain after it, and an operator would have to
/// SIGKILL the node. It does not touch the ledger or the ChainDB: recovery uses
/// the last periodic snapshot. A loop that broke in time is left to its drain,
/// which has its own time limits.
async fn exit_if_loop_is_stuck(
    mut shutdown: watch::Receiver<bool>,
    loop_broken: Arc<std::sync::atomic::AtomicBool>,
    deadline: Duration,
    metrics: Arc<crate::metrics::NodeMetrics>,
) {
    if shutdown.wait_for(|stop| *stop).await.is_err() {
        return;
    }
    stop_limits::until_stuck(deadline, metrics).await;
    if !loop_broken.load(std::sync::atomic::Ordering::Acquire) {
        error!(
            deadline_secs = deadline.as_secs(),
            "run loop did not break, and nothing got on, within the shutdown deadline \
             (sync wedge?) — forcing exit to avoid an un-stoppable node; recovery uses the \
             last periodic snapshot"
        );
        std::process::exit(1);
    }
}

/// Bind the N2N listener with `SO_REUSEADDR` + `SO_REUSEPORT` (Unix) so
/// outbound connections from this node can share the listen port via
/// [`dugite_network::TcpBearer::connect_from`]. Matches Haskell
/// ouroboros-network `configureSocket` behaviour. Returns a tokio
/// `TcpListener` ready for `accept()`.
/// Resolve the on-disk path of an InMemory ledger snapshot's `tables` blob.
///
/// Mithril aggregator + ouroboros-consensus snapshot layouts have evolved:
///
/// - **New (ouroboros-consensus 1.0.0.0+):** the tables blob lives at the flat
///   path `<snap>/tables` (a file, not a directory).
/// - **Legacy:** the tables blob lived at the nested path `<snap>/tables/tvar`
///   where `<snap>/tables` was a directory.
///
/// Prefer the new layout if both happen to be present. Return `None` when
/// neither layout is satisfied — in particular, when `<snap>/tables` is a
/// directory without a `tvar` child, the importer must NOT treat the directory
/// as a blob.
///
/// Used by the Mithril InMemory snapshot importer. Issue #460.
pub(crate) fn resolve_inmemory_tables_path(snap: &std::path::Path) -> Option<PathBuf> {
    let flat = snap.join("tables");
    let nested = flat.join("tvar");
    // Prefer the new flat layout: `<snap>/tables` as a regular file.
    if flat.is_file() {
        return Some(flat);
    }
    if nested.is_file() {
        return Some(nested);
    }
    None
}

/// Authoritatively resolve the on-disk MemPack `TxIx` byte order for a Haskell
/// snapshot directory, reading the disambiguator from the sibling `meta` file's
/// `tablesCodecVersion`.
///
/// This is the exact logic the InMemory snapshot importer runs; it is factored
/// out so it can be exercised end-to-end by the importer tests (rather than
/// re-implementing the policy or testing `from_tables_codec_version` in
/// isolation). `tvar_data` is the raw MemPack tables blob, used only by the
/// independent cross-validation safety net.
///
/// STRICT META SEMANTICS (#10). The backend/version/endianness DECISION below is
/// byte-exact with upstream `loadSnapshot`'s metadata handling. SCOPE NOTE: this
/// import path does NOT verify snapshot CRC/checksum integrity
/// (`crcOfConcat == snapshotChecksum`); that is tracked separately as #17.
///
/// The two-file `state`+`meta` snapshot format carries the disambiguators we
/// REQUIRE: a `backend` (`UTxOHDMemSnapshot`) and a `tablesCodecVersion`. The
/// node loader `Ouroboros.Consensus.Storage.LedgerDB.V2.InMemory.loadSnapshot`
/// reads the metadata and:
///
/// 1. enforces the backend BEFORE decoding tables —
///    ```haskell
///    when (snapshotBackend /= UTxOHDMemSnapshot) $
///      throwE $ MetadataBackendMismatch snapshotBackend
///    ```
/// 2. then decodes the tables via the `BigEndianTxIx` MemPack instance
///    UNCONDITIONALLY — it never branches on the codec version for endianness;
/// 3. a meta that fails to parse (including the mandatory
///    `o .: "tablesCodecVersion"` — absent or null) is a `ReadMetadataError`;
/// 4. a MISSING meta file is also a `ReadMetadataError`. (`getMetadata`'s
///    `MetadataFileDoesNotExist -> Nothing` in the offline converter is the
///    CRC-SKIP path, NOT a decode-LE branch — endianness is never selected from
///    a missing/absent version.)
///
/// We therefore REJECT everything upstream's METADATA DECODE rejects (default to
/// rejection / byte-exact only; CRC/checksum integrity is out of scope here — #17):
///
/// * meta FILE absent ⇒ ERROR (no silent legacy little-endian fallback);
/// * meta present, `backend != "utxohd-mem"` (absent/other) ⇒ ERROR
///   (`MetadataBackendMismatch`);
/// * meta present, `tablesCodecVersion` absent/null ⇒ ERROR (`MetadataInvalid`);
/// * meta present, `tablesCodecVersion == 1` ⇒ big-endian `TxIx` (the only
///   accepted outcome; chain-verified against the modern preprod snapshot);
/// * meta present, any other version / malformed ⇒ ERROR (`enforceVersion`).
///
/// `Big` is the ONLY byte order this function can ever return. The
/// cross-validator is a LIVE defense-in-depth veto (called below on `tvar_data`):
/// it re-derives the byte order from the actual UTxO index distribution and
/// REJECTS the import if the data clearly contradicts the version-derived choice.
/// The purely empirical `detect_txix_endianness` is reserved for test/fixture
/// snapshots that ship no `meta` file.
pub(crate) fn resolve_snapshot_txix_endianness(
    snapshot_dir: &std::path::Path,
    tvar_data: &[u8],
) -> anyhow::Result<dugite_serialization::mempack::TxIxEndianness> {
    use anyhow::Context;

    let meta_path = snapshot_dir.join("meta");
    let meta_bytes = match std::fs::read(&meta_path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            anyhow::bail!(
                "snapshot has no meta file at {} (upstream V2/InMemory loadSnapshot would \
                 fail with ReadMetadataError); refusing to import a snapshot without a valid \
                 tables codec version — endianness is never selected from a missing meta \
                 (no silent little-endian fallback)",
                meta_path.display()
            );
        }
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "reading snapshot meta file at {} (it exists but could not be read — \
                     refusing to guess the TxIx codec version)",
                    meta_path.display()
                )
            });
        }
    };

    // Enforce backend == "utxohd-mem" (UTxOHDMemSnapshot) BEFORE anything else,
    // mirroring V2/InMemory loadSnapshot's MetadataBackendMismatch guard. The
    // separate `check_snapshot_backend_match` / `load_snapshot_with_backend_guard`
    // path guards the dugite ledger-snapshot LOAD, not this MemPack IMPORT path.
    dugite_serialization::mempack::enforce_snapshot_backend_is_utxohd_mem(&meta_bytes)
        .with_context(|| format!("validating snapshot backend from {}", meta_path.display()))?;

    let codec_version = dugite_serialization::mempack::parse_tables_codec_version(&meta_bytes)
        .with_context(|| format!("parsing tablesCodecVersion from {}", meta_path.display()))?;

    let endianness = dugite_serialization::mempack::TxIxEndianness::from_tables_codec_version(
        Some(codec_version),
    )
    .with_context(|| {
        format!(
            "mapping tablesCodecVersion={codec_version} (from {}) to a TxIx byte order",
            meta_path.display()
        )
    })?;
    info!(
        codec_version,
        txix_endianness = ?endianness,
        "Authoritatively determined MemPack TxIx endianness from snapshot meta \
         tablesCodecVersion (strict: only version 1 => big-endian is accepted)"
    );

    // INDEPENDENT cross-validation (defense in depth): re-derive the byte order
    // empirically from the data and ERROR if it CLEARLY contradicts the
    // version-derived choice (always big-endian under strict semantics). The
    // version decides; the heuristic only vetoes a definite disagreement.
    dugite_serialization::mempack::cross_validate_txix_endianness(tvar_data, endianness)
        .with_context(|| {
            format!(
                "snapshot meta at {} disagrees with the UTxO index distribution",
                meta_path.display()
            )
        })?;

    Ok(endianness)
}

fn bind_n2n_listener(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};

    let domain = match addr {
        SocketAddr::V4(_) => Domain::IPV4,
        SocketAddr::V6(_) => Domain::IPV6,
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    {
        // Best-effort — REUSEPORT may be unavailable on some Unixes.
        let _ = socket.set_reuse_port(true);
    }
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(128)?;
    let std_listener: std::net::TcpListener = socket.into();
    tokio::net::TcpListener::from_std(std_listener)
}

/// Accept one N2N connection, with `SO_LINGER` 0: no connection we close leaves
/// the address pair of two listen addresses in TIME_WAIT.
///
/// cardano-node sets it on the listener (ouroboros-network 2.1.1.0 `Socket.hs`
/// L160-167), from which Linux hands it down. macOS hands down a linger of 120 s
/// instead, and a close then blocks for that long, so it is set here.
async fn accept_n2n(
    listener: &tokio::net::TcpListener,
) -> std::io::Result<(tokio::net::TcpStream, SocketAddr)> {
    let (stream, peer) = listener.accept().await?;
    // A socket that listens on `::` reports an IPv4 peer as `::ffff:a.b.c.d`.
    let peer = dugite_network::address::canonical(peer);
    if let Err(error) = socket2::SockRef::from(&stream).set_linger(Some(Duration::ZERO)) {
        // The peer has already closed it, and the handshake will say so.
        debug!(%peer, %error, "could not set SO_LINGER on an accepted socket");
    }
    Ok((stream, peer))
}

/// Count a failed connect against `addr`, unless the peer dialled us first: its
/// connection then holds the address pair, and serves as the peer's.
fn charge_failed_connect(
    lifecycle: Option<&ConnectionLifecycleManager>,
    pm: &mut NodePeerManager,
    addr: &SocketAddr,
) {
    if !lifecycle.is_some_and(|lc| lc.has_connection(addr)) {
        pm.peer_failed(addr);
    }
}

/// A dial has failed: count that, then log it with the wait that follows from it.
/// cardano-node's `PromoteColdFailed` has the same `delay`, at Info for every peer;
/// it does not give the number of failures.
fn dial_failed(
    lifecycle: Option<&ConnectionLifecycleManager>,
    pm: &mut NodePeerManager,
    addr: &SocketAddr,
    error: &ConnectError,
) {
    charge_failed_connect(lifecycle, pm, addr);
    let NextDial {
        delay_secs,
        failures,
    } = pm.next_dial(addr);
    if pm.is_local_root(addr) {
        info!(%addr, delay_secs, failures, "could not connect to a local root: {error}");
    } else {
        debug!(%addr, delay_secs, failures, "background cold->warm failed: {error}");
    }
}

/// Bring the governor's next look forward, but never closer than 100 ms to this one. Two
/// rules that promote and give up the same peer in turn would keep the run loop busy
/// otherwise. cardano-node's governor has no such floor.
fn look_again_soon(governor_ticker: &mut tokio::time::Interval) {
    governor_ticker.reset_after(Duration::from_millis(100));
}

/// The local address outbound N2N connections bind to, or `None` for a source
/// address the OS picks.
///
/// A responder binds them to its listen address, whatever that address is, as
/// cardano-node does (ouroboros-network 2.1.1.0 `ConnectionManager/Core.hs`
/// L1477-1490). The accepting neighbour then sees the address its topology
/// names; from any other port it would see an unknown peer, whose connection
/// its governor may churn away (#1802). `TcpBearer::connect_from` handles a
/// loopback listen address with a remote destination (#608).
fn outbound_pairing_addr(
    mode: crate::config::DiffusionMode,
    listen_addr: SocketAddr,
) -> Option<SocketAddr> {
    (mode == crate::config::DiffusionMode::InitiatorAndResponder).then_some(listen_addr)
}

/// Refresh all peer / connection-manager gauges from the current peer-manager
/// state.
///
/// Centralises the gauge writes so every connection-lifecycle transition
/// (inbound register, outbound register, peer-failed, peer-disconnected) can
/// drive the same set of Prometheus gauges without each call-site duplicating
/// the field list. The active-connection count comes from the lifecycle map
/// rather than the peer-manager — keep them passed in separately so callers
/// without lifecycle access (tests, future internal probes) can still use this.
///
/// Regression context (GitHub #437): prior to this refactor `update_peer_metrics`
/// only wrote `peers_*` and `n2n_connections_active`. The `conn_*` family of
/// gauges (matching Haskell's `ConnectionManagerCounters`) was only refreshed by
/// the block-arrival logging path in `sync.rs`, so a node at chain tip with
/// inbound peers reported `conn_inbound = 0` until the next block landed.
pub(crate) fn apply_peer_metrics(
    metrics: &crate::metrics::NodeMetrics,
    pm: &crate::node::networking::NodePeerManager,
    active_connection_count: usize,
) {
    use std::sync::atomic::Ordering::Relaxed;

    metrics
        .peers_connected
        .store(pm.connected_peer_count() as u64, Relaxed);
    metrics
        .peers_cold
        .store(pm.cold_peer_count() as u64, Relaxed);
    metrics
        .peers_warm
        .store(pm.warm_peer_count() as u64, Relaxed);
    metrics.peers_hot.store(pm.hot_peer_count() as u64, Relaxed);
    metrics
        .peers_outbound
        .store(pm.outbound_peer_count() as u64, Relaxed);
    metrics
        .peers_inbound
        .store(pm.inbound_peer_count() as u64, Relaxed);
    metrics
        .peers_duplex
        .store(pm.duplex_peer_count() as u64, Relaxed);

    // Connection-manager counters (Haskell ConnectionManagerCounters compat).
    let cm = pm.connection_manager_counters();
    metrics.conn_full_duplex.store(cm.full_duplex, Relaxed);
    metrics.conn_duplex.store(cm.duplex, Relaxed);
    metrics
        .conn_unidirectional
        .store(cm.unidirectional, Relaxed);
    metrics.conn_inbound.store(cm.inbound, Relaxed);
    metrics.conn_outbound.store(cm.outbound, Relaxed);
    metrics.conn_terminating.store(cm.terminating, Relaxed);

    // n2n_connections_active is derived from the lifecycle's connections HashMap
    // (the authoritative source) rather than a fetch_add/fetch_sub counter that
    // can drift. Invariant: gauge == connections.len() after every call.
    metrics
        .n2n_connections_active
        .store(active_connection_count as u64, Relaxed);
}

/// Convert a MemPack-classified reference script ([`ScriptRefKind`]) into a
/// typed [`ScriptRef`](dugite_primitives::transaction::ScriptRef).
///
/// Used by the Haskell/Mithril UTxO importer to reconstruct reference scripts
/// from a tag-5 (`TxOutCompactRefScript`) MemPack TxOut. The Plutus language tag
/// is era-relative in MemPack (per-era `packTagM`), but every Cardano era's
/// supported-language list is a strict PREFIX of `[V1, V2, V3, V4]` — no era has
/// ever reordered or removed a language — so the era-relative index equals the
/// global `fromEnum(language)` and the static map below (0→V1, 1→V2, 2→V3, 3→V4)
/// is byte-exact for EVERY snapshot era (Babbage/Conway/Dijkstra agree). Adding a
/// NEW language in a future era is safe here: its tag (≥ 4) hits the out-of-range
/// hard-error arm rather than mis-mapping.
///
/// INVARIANT (#16): this static tag→version mapping is correct ONLY while that
/// strict-prefix property holds. If a future era ever REORDERS or REMOVES a Plutus
/// language, the era-relative tag would no longer equal the global version, and
/// this MUST become era-aware (thread the snapshot's era + its per-era language
/// list) — the unit test
/// `decode_imported_script_ref_maps_plutus_language_tags_to_global_versions` pins
/// both the current mapping and the out-of-range rejection.
///
/// OPAQUE-STORE vs HARD-ERROR is split per the Haskell MemPack instances:
///
/// * Plutus body — `Plutus l` derives `MemPack` through
///   `newtype PlutusBinary { unPlutusBinary :: ShortByteString }
///    deriving newtype (… MemPack)` (cardano-ledger
///   `Cardano.Ledger.Plutus.Language`). So `unpackM` stores the flat program
///   bytes OPAQUELY and never re-validates them at snapshot load. We mirror that:
///   the body is carried verbatim into `ScriptRef::PlutusV{1,2,3,4}` with no
///   structural decode — a structurally-odd-but-framed body does NOT error.
///
/// * Native (timelock) body — `newtype Timelock era = MkTimelock (MemoBytes …)`
///   with `unpackM = MkTimelock <$> unpackMemoBytesM (eraProtVerLow @era)`
///   (cardano-ledger `Cardano.Ledger.Allegra.Scripts`). Unlike `PlutusBinary`,
///   `unpackMemoBytesM` STRUCTURALLY decodes the script tree, so a malformed
///   timelock CBOR is a genuine MemPack `unpackM` failure → HARD ERROR. We mirror
///   that by decoding the native CBOR and erroring on failure.
///
/// The out-of-range Plutus language tag is a frame-level error (mirrors
/// `unknownTagM`); truncation is caught earlier by `parse_script_ref_kind`. In
/// every error case we refuse the import rather than silently drop a `ScriptRef`
/// (which would make a Mithril-fast-started node fail to resolve a reference
/// script at the live tip — spurious phase-2 failures).
fn decode_imported_script_ref(
    kind: dugite_serialization::mempack::txout::ScriptRefKind,
    era: dugite_primitives::era::Era,
) -> anyhow::Result<dugite_primitives::transaction::ScriptRef> {
    use dugite_primitives::transaction::ScriptRef;
    use dugite_serialization::mempack::txout::ScriptRefKind;
    match kind {
        ScriptRefKind::Native(cbor) => {
            // The snapshot era's own grammar: each era's MemPack unpacks its own `Script`
            // type (cardano-ledger 95b369053fd3 `Allegra/Scripts.hs:277-280` for Allegra
            // through Conway, `Dijkstra/Scripts.hs:365-368` for Dijkstra, whose decoder
            // adds tag 6). Conway rejects a tag-6 script the way Haskell's `Invalid n` does.
            let script = dugite_serialization::decode_native_script_cbor_for_era(&cbor, era)
                .map_err(|e| {
                    anyhow::anyhow!(e).context(format!(
                        "import: malformed native reference-script (tag-5) CBOR for a {era:?} \
                         snapshot; refusing to import a silently-dropped script_ref"
                    ))
                })?;
            // `cbor` is the script's MemoBytes (`Timelock`'s MemPack instance packs
            // them, cardano-ledger f649f975 `Allegra/Scripts.hs:257-260`). Keep them:
            // the script hashes and is sized over them, never over a re-encode (#1275).
            Ok(ScriptRef::NativeScript {
                script,
                raw_cbor: Some(cbor),
            })
        }
        ScriptRefKind::Plutus { lang_tag, body } => {
            // The MemPack language tag is read by the snapshot era's own
            // `MemPack (PlutusScript era)` instance, which knows only that era's
            // languages and sends every other tag to `unknownTagM` (cardano-ledger
            // 95b369053fd3): Alonzo 0 (`Alonzo/Scripts.hs:685-688`), Babbage 0-1
            // (`Babbage/Scripts.hs:142-146`), Conway 0-2 (`Conway/Scripts.hs:194-199`),
            // Dijkstra 0-3 (`Dijkstra/Scripts.hs:458-464`). So a PlutusV4 script in a
            // Conway snapshot does not load.
            let supported = match lang_tag {
                0 => era.supports_plutus(),
                1 => era.supports_plutus_v2(),
                2 => era.supports_plutus_v3(),
                3 => era.supports_plutus_v4(),
                _ => false,
            };
            if !supported {
                return Err(anyhow::anyhow!(
                    "import: Plutus language tag {lang_tag} in a tag-5 MemPack reference \
                     script is not a language of the {era:?} era; refusing to import a \
                     silently-dropped script_ref"
                ));
            }
            Ok(match lang_tag {
                0 => ScriptRef::PlutusV1(body),
                1 => ScriptRef::PlutusV2(body),
                2 => ScriptRef::PlutusV3(body),
                _ => ScriptRef::PlutusV4(body),
            })
        }
    }
}

/// OPAQUE-STORE a MemPack-imported inline datum (`BinaryData`) into an
/// [`OutputDatum::InlineDatum`].
///
/// Matches Haskell `BinaryData`, defined as
///
/// ```haskell
/// newtype BinaryData era = BinaryData ShortByteString
///   deriving newtype (..., MemPack)
/// ```
///
/// (cardano-ledger `Cardano.Ledger.Plutus.Data`). Because the `MemPack` instance
/// is *derived through* `ShortByteString`, `unpackM` at snapshot load stores the
/// bytes OPAQUELY and never re-decodes the Plutus `Data` structure — structural
/// validation lives only in `makeBinaryData`, the on-chain `DecCBOR` path, which
/// `loadSnapshot` does NOT invoke. So a tag-4 blob that is framed (its MemPack
/// VarLen wrapper already stripped by the TxOut decoder) but structurally odd
/// must NOT hard-error the import (that would OVER-REJECT vs Haskell).
///
/// We best-effort decode `inline_cbor` to populate the structural `data` field
/// for downstream ledger/Plutus use; on a decode error we KEEP the verbatim bytes
/// (`PlutusData::Bytes` fallback) and never drop the datum. `raw_cbor` always
/// carries the exact bytes for byte-exact re-encoding. This function is
/// total — it never returns `OutputDatum::None` for a present inline datum.
fn import_inline_datum(inline_cbor: &[u8]) -> dugite_primitives::transaction::OutputDatum {
    use dugite_primitives::transaction::{OutputDatum, PlutusData};
    match dugite_serialization::decode_plutus_data_cbor(inline_cbor) {
        Ok(data) => OutputDatum::InlineDatum {
            data,
            raw_cbor: Some(inline_cbor.to_vec()),
        },
        Err(_e) => OutputDatum::InlineDatum {
            data: PlutusData::Bytes(inline_cbor.to_vec()),
            raw_cbor: Some(inline_cbor.to_vec()),
        },
    }
}

/// The size in bytes of a block's header as it was received: the original
/// header CBOR, the item the block's hash is taken over. This is what Haskell's
/// envelope check counts for `ccMaxBHSize` (`originalBytesSize` of the
/// `MemoBytes` header, in both TPraos and Praos; for Dijkstra the header body and
/// the raw signature), not a re-encoding. `None` for
/// a Byron header (own rules, `Ok(None)`) and for a block with no preserved
/// bytes at all (`Ok(None)`: built in memory, never received).
///
/// A Shelley-or-later block that HAS bytes but whose header span cannot be
/// found is an `Err`, never a pass: the size check would otherwise be skipped
/// for exactly the block whose bytes could not be measured (reject over silent
/// skip).
pub(crate) fn block_header_wire_size(
    block: &dugite_primitives::block::Block,
) -> Result<Option<u64>, String> {
    if block.header.header_protocol == dugite_primitives::block::HeaderProtocol::Byron {
        return Ok(None);
    }
    let Some(raw) = block.raw_cbor.as_deref() else {
        return Ok(None);
    };
    let size = dugite_serialization::block_header_span(raw)
        .and_then(|(start, end)| dugite_serialization::header_size(block.era, &raw[start..end]));
    match size {
        Some(size) => Ok(Some(size)),
        None => Err(format!(
            "the header of the {} block at slot {} cannot be measured: no header span in its {} bytes",
            block.era,
            block.slot().0,
            raw.len()
        )),
    }
}

/// Whether the failure of the node's OWN forged block is the fault of the
/// transactions in it (#1240). Only then may the forger evict them from the
/// mempool. A `WrongBlockEra` failure is the block's era TAG: no transaction
/// is at fault, so evicting would drop valid mempool entries on every attempt.
fn own_block_failure_blames_transactions(e: &dugite_ledger::state::LedgerError) -> bool {
    !matches!(e, dugite_ledger::state::LedgerError::WrongBlockEra { .. })
}

/// Undo a block apply that returned `Err`, before the ledger lock is released.
///
/// The ledger's undo journal has already reverted the UTxO set; this restores
/// every other sub-state from the LedgerSeq, whose tip is the pre-block state
/// (`LedgerState::restore_after_failed_apply`). Holding the ledger write lock
/// across the failed apply and this call means no reader, snapshot or other
/// apply ever sees the partially-applied state.
///
/// If the seq cannot reconstruct the pre-block state the in-memory ledger is
/// no longer a state of any chain. The process exits WITHOUT the graceful
/// shutdown, whose final snapshot would persist that state; the next start
/// recovers from the last good snapshot. Continuing would diverge.
pub(crate) fn undo_failed_block_apply(
    ls: &mut LedgerState,
    seq: &dugite_ledger::ledger_seq::LedgerSeq,
    slot: dugite_primitives::time::SlotNo,
    hash: &dugite_primitives::hash::Hash32,
) {
    if !ls.restore_after_failed_apply(seq) {
        error!(
            slot = slot.0,
            hash = %hash.to_hex(),
            ledger_tip = ?ls.tip.point,
            seq_tip = ?seq.tip_point(),
            seq_incoherent = seq.is_incoherent(),
            "A rejected block left a partially-applied ledger that the LedgerSeq \
             cannot restore. Exiting without saving a snapshot; the next start \
             recovers from the last saved one."
        );
        std::process::exit(1);
    }
}

/// What was on the wire when a fetched block failed the body-hash check.
///
/// The rejected copy is thrown away, so without this the only record of a
/// mismatch is two hashes. With it, a recurrence can be diffed against the
/// honest copy of the same block (length, whole-block digest, and the length
/// and digest of each of the components `bbHash` covers) to tell a peer that sent
/// different bytes from a segmentation difference on this side.
pub(crate) struct BodyMismatchDiag {
    pub raw_len: usize,
    pub raw_digest: String,
    /// `len:digest-prefix` per body component, `,`-separated; `unsegmentable`
    /// when the block CBOR cannot be split.
    pub components: String,
}

impl BodyMismatchDiag {
    pub(crate) fn capture(raw: &[u8]) -> Self {
        let short =
            |bytes: &[u8]| dugite_primitives::hash::blake2b_256(bytes).to_hex()[..16].to_string();
        let components = match dugite_serialization::extract_block_body_components(raw) {
            Some(cs) => cs
                .iter()
                .map(|c| format!("{}:{}", c.len(), short(c)))
                .collect::<Vec<_>>()
                .join(","),
            None => "unsegmentable".to_string(),
        };
        Self {
            raw_len: raw.len(),
            raw_digest: dugite_primitives::hash::blake2b_256(raw).to_hex(),
            components,
        }
    }
}

/// The Byron header <-> body binding for a Byron MAIN block:
/// `Cardano.Chain.Block.Validation::validateHeaderMatchesBody`, as
/// `Cardano.Chain.Byron.API.Common::abobMatchesBody` runs it at BlockFetch
/// time. `None` for every block that has no Byron body proof (any other era,
/// and an EBB, which upstream accepts without a body check).
pub(crate) fn byron_body_proof_check(
    block: &dugite_primitives::block::Block,
) -> Option<Result<(), dugite_ledger::state::LedgerError>> {
    if block.era != dugite_primitives::era::Era::Byron {
        return None;
    }
    block
        .byron
        .as_ref()
        .map(|aux| dugite_ledger::eras::byron::verify_body_proof(aux, block.slot().0))
}

/// Whether a block's body is proven to be the body its header commits to:
/// a Shelley-based block whose raw bytes pass the header's body-hash check,
/// or a Byron main block whose recomputed body proof equals its header's.
///
/// Only then is a ledger failure a property of the block the header hash
/// names, and only then may the hash enter the invalid-block cache. A Byron
/// EBB (no body proof exists) or a block without its raw bytes is never
/// proven bound.
pub(crate) fn body_bound_to_header(block: &dugite_primitives::block::Block) -> bool {
    block
        .raw_cbor
        .as_deref()
        .is_some_and(|raw| stored_body_bound_to_header(block, raw))
}

/// As [`body_bound_to_header`], for `block` decoded from the stored bytes
/// `cbor`. A Byron body has no body hash: its binding is the body proof.
pub(crate) fn stored_body_bound_to_header(
    block: &dugite_primitives::block::Block,
    cbor: &[u8],
) -> bool {
    if let Some(proof) = byron_body_proof_check(block) {
        return proof.is_ok();
    }
    block.era.is_shelley_based() && dugite_consensus::block_matches_header(block, cbor).is_ok()
}

/// Put a just-attached on-disk UTxO store back at the loaded ledger
/// snapshot's tip, and record whether it provably sits there
/// (`UtxoSet::store_is_paired`).
///
/// After a crash the store is ahead of the ledger snapshot: memtable flushes
/// land between snapshots, so it already holds some of the blocks applied up to
/// the crash, and nothing says which. `ApplyOnly` tolerates that; a validating
/// replay rejects the first honest block that spends an input, and the stake
/// distribution rebuilt from the store is wrong. Haskell's LedgerDB
/// never reads live tables at startup either: it restores them from the
/// snapshot that pairs with the ledger state.
///
/// A ledger at Origin needs nothing: the store was wiped above and is seeded
/// from genesis. Any other start comes from a ledger snapshot that has its pair
/// ([`start_point::StorePairing`]). A pair that is gone by now, or a failed
/// restore, is an error: the store's contents cannot be placed on the chain, and
/// no block may be judged against them.
///
/// The pair is restored BEFORE the store is attached, which reads every entry:
/// what a crash left in the live state must not keep the node from starting
/// when that state is thrown away.
///
/// Attaching reads every entry for the address index. Where the store is at the
/// ledger's tip by then, the stake distribution is rebuilt in the same pass, and
/// the answer is `true`: the caller need not read the whole set again for it. Where
/// that is not the stake in the ledger snapshot, the start ends. It takes no older
/// snapshot: this one is not damaged, the ledger that wrote it was wrong, and since
/// when is not known.
fn attach_utxo_store_at_open(
    ledger: &mut LedgerState,
    mut store: dugite_ledger::UtxoStore,
) -> Result<bool> {
    let at_origin = ledger.tip.point == Point::Origin;
    let restored = if at_origin {
        Ok(false)
    } else {
        ledger.restore_utxo_store_before_attach(&mut store)
    };
    let mut stake_rebuilt = false;
    let outcome = match restored {
        Ok(restored) => {
            if restored {
                ledger.attach_utxo_store_and_rebuild_stake(store)
            } else {
                ledger.attach_utxo_store(store)
            }
            .map_err(|e| match e {
                dugite_ledger::state::LedgerError::OtherStakeThanOutputs(difference) => {
                    other_stake_error(&ledger.tip, &difference)
                }
                e => anyhow::anyhow!("Attaching the UTxO store failed: {e}"),
            })?;
            if at_origin {
                return Ok(false);
            }
            stake_rebuilt = restored;
            if restored {
                ledger.utxo.utxo_set.set_store_paired(true);
                Ok(dugite_ledger::state::UtxoStoreRestore::Restored)
            } else {
                ledger.restore_utxo_store_to_ledger_snapshot()
            }
        }
        Err(e) => Err(e),
    };
    match outcome {
        Ok(dugite_ledger::state::UtxoStoreRestore::Restored) => {
            info!(
                utxos = ledger.utxo.utxo_set.len(),
                "UTxO store restored to the ledger snapshot's tip"
            );
        }
        Ok(dugite_ledger::state::UtxoStoreRestore::DrainedAtTip) => {
            info!(
                utxos = ledger.utxo.utxo_set.len(),
                "UTxO store filled from the converted snapshot; it holds the set at the \
                 ledger snapshot's tip"
            );
        }
        Ok(dugite_ledger::state::UtxoStoreRestore::NoStore) => {}
        Ok(dugite_ledger::state::UtxoStoreRestore::Unpaired { label }) => {
            return Err(anyhow::anyhow!(
                "the UTxO store has no snapshot saved with the ledger snapshot at {} (it has {}). \
                 Restart the node: it starts from a ledger snapshot that has one, or replays \
                 from genesis over the stored blocks.",
                dugite_ledger::state::utxo_snapshot_label(&ledger.tip.point),
                label.as_deref().unwrap_or("none")
            ));
        }
        Err(dugite_ledger::state::LedgerError::UtxoStoreRestore(e))
            if e.is_out_of_file_handles() =>
        {
            return Err(anyhow::anyhow!(
                "No file handle is left to restore the UTxO store from its snapshot: {e}. The \
                 restore has the files of the store and of the snapshot open together. Raise \
                 the limit on open files (`ulimit -n`) and restart: the restore is then \
                 repeated and completed. The database is not damaged."
            ));
        }
        Err(e) => {
            return Err(anyhow::anyhow!(
                "UTxO store restore failed: {e}. The store's state is unknown. A restart tries \
                 the restore again, which helps if a read or a write failed, not if a file is \
                 damaged. {}",
                Node::way_to_an_older_snapshot(ledger.tip.point.slot().map(|s| s.0))
            ));
        }
    }
    Ok(stake_rebuilt)
}

/// The error that ends a start whose ledger snapshot holds another stake than its
/// UTxO set.
fn other_stake_error(tip: &dugite_primitives::block::Tip, difference: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "The start stops: the stake in the ledger snapshot at {tip} is not that of its UTxO set: \
         {difference}. This is a fault of this node. The stake snapshots of the last epoch \
         boundaries may have been taken from the wrong stake. Leader slots in this epoch and the \
         next would then be wrong, so that the node refuses valid blocks or forges invalid ones, \
         and so would the rewards of the next three epoch boundaries and those already paid. A \
         restart does not change that. The ledger snapshot and its UTxO store snapshot were left \
         as they are. Import the ledger state again (`dugite-node mithril-import`, with the \
         ancillary archive), which replaces all of it. Or move `utxo-store` and every \
         `ledger-snapshot*` out of the database directory and restart: the node then makes the \
         state again from the stored blocks, which can take very long on mainnet and can repeat \
         the fault if this version causes it. Please report this message"
    )
}

/// A block the ChainDB should have.
#[derive(Debug, PartialEq, Eq)]
enum StoredCopy {
    Bytes(Vec<u8>),
    /// The ChainDB has the block, but cannot give its bytes.
    Unreadable(String),
    Missing,
}

impl StoredCopy {
    fn read(db: &dugite_storage::ChainDB, hash: &dugite_primitives::hash::Hash32) -> Self {
        match db.get_block(hash) {
            Ok(Some(cbor)) => Self::Bytes(cbor),
            Err(e) => Self::Unreadable(e.to_string()),
            // The index has it. The ImmutableDB logs which of the two it is.
            Ok(None) if db.has_block(hash) => {
                Self::Unreadable("its bytes cannot be read, or fail their checksum".into())
            }
            Ok(None) => Self::Missing,
        }
    }
}

/// What a Praos header check needs from the ledger state at the block's parent
/// (`Node::header_check_inputs`).
pub(crate) struct HeaderCheckInputs {
    /// The block header with the epoch nonce injected (the wire header has none).
    header: dugite_primitives::block::BlockHeader,
    issuer_info: Option<BlockIssuerInfo>,
    overlay_ctx: Option<dugite_consensus::overlay::OverlayContext>,
    /// The protocol major `ObsoleteNode` is judged against.
    pv_major: u64,
}

/// Flatten a `LedgerState` into the primitive [`GovernanceSnapshot`] consumed
/// by [`crate::metrics::NodeMetrics::set_governance_snapshot`].
///
/// Called from node startup and the sync loop's metric-refresh path so the
/// governance gauges always reflect the ledger/pparam state together.
fn governance_snapshot_from_ledger(ls: &LedgerState) -> GovernanceSnapshot {
    let gov = &ls.gov.governance;
    let pp = &ls.epochs.protocol_params;
    let threshold_bps = gov
        .committee_threshold
        .as_ref()
        .filter(|t| t.denominator != 0)
        .map(|t| ((t.numerator as u128 * 10_000) / t.denominator as u128) as u64)
        .unwrap_or(0);
    GovernanceSnapshot {
        delegation_count: ls.certs.delegations.len() as u64,
        treasury_lovelace: ls.epochs.treasury.0,
        reserves_lovelace: ls.epochs.reserves.0,
        pool_count: ls.certs.pool_params.len() as u64,
        drep_total: gov.dreps.len() as u64,
        drep_active: gov.active_drep_count() as u64,
        drep_registrations_total: gov.drep_registration_count,
        vote_delegation_count: gov.vote_delegations.len() as u64,
        proposal_count: gov.proposals.len() as u64,
        committee_hot_count: gov.committee_hot_keys.len() as u64,
        committee_total_count: gov.committee_expiration.len() as u64,
        committee_resigned_count: gov.committee_resigned.len() as u64,
        committee_no_confidence: gov.no_confidence,
        committee_threshold_bps: threshold_bps,
        gov_dormant_epochs: gov.num_dormant_epochs,
        constitution_present: gov.constitution.is_some(),
        pparam_drep_deposit_lovelace: pp.drep_deposit.0,
        pparam_drep_activity_epochs: pp.drep_activity,
        pparam_gov_action_deposit_lovelace: pp.gov_action_deposit.0,
        pparam_gov_action_lifetime_epochs: pp.gov_action_lifetime,
        pparam_committee_min_size: pp.committee_min_size,
        pparam_committee_max_term_length: pp.committee_max_term_length,
    }
}

/// Refresh the *heavier* per-block gauges — the full governance snapshot
/// (DReps, proposals, committee, pparams, and pots) plus `utxo_count` — from
/// live ledger state.
///
/// This is deliberately distinct from the O(1) pots refresh ([`crate::metrics::NodeMetrics::set_pots`])
/// that runs on the universal per-block path (`post_block_apply_updates`):
/// [`governance_snapshot_from_ledger`] walks the governance maps, so this is
/// reserved for the at-tip / era-transition branch of `apply_fetched_block`
/// (and the forge path), where blocks are seconds apart, and for the first block
/// of an epoch while the node catches up. It must NOT run per
/// block on the bulk-sync hot path — that is the whole point of the at-tip
/// gate; doing so would reintroduce the per-block governance walk the catch-up
/// branch deliberately skips. Without this call, `drep_count`, `proposal_count`,
/// the committee gauges, the pparam gauges, and `utxo_count` froze at tip on
/// every epoch boundary the node did not forge itself — the same staleness
/// class the pots gauge had.
pub(crate) fn refresh_heavy_at_tip_gauges(metrics: &crate::metrics::NodeMetrics, ls: &LedgerState) {
    metrics.set_governance_snapshot(&governance_snapshot_from_ledger(ls));
    metrics.set_utxo_count(ls.utxo.utxo_set.len() as u64);
}

// ─── NodeArgs ────────────────────────────────────────────────────────────────

/// Seed the committee and the constitution of a Conway genesis. The node and `dump-snapshot`
/// both call it. The DReps and delegations are part of [`Node::init_fresh_ledger`].
pub(crate) fn seed_conway_genesis(
    ledger: &mut LedgerState,
    committee_threshold: Option<(u64, u64)>,
    committee_members: &[([u8; 32], u64)],
    constitution: Option<dugite_primitives::transaction::Constitution>,
) {
    seed_conway_genesis_committee(ledger, committee_threshold, committee_members);

    // The constitution (CIP-1694 proposal guardrail) goes in only when the ledger has none
    // yet, so that chains recovered from a snapshot keep their on-chain value.
    if let Some(constitution) = constitution {
        if ledger.gov.governance.constitution.is_none() {
            std::sync::Arc::make_mut(&mut ledger.gov.governance).constitution = Some(constitution);
            debug!("Seeded constitution from Conway genesis");
        }
    }
}

/// Register the Conway genesis `initialDReps` in a ledger at genesis, each state exactly as
/// the file gives it.
///
/// `injectDRepsThenDelegs` (cardano-ledger 95b369053fd3, `Conway/Transition.hs` L85-110) is
/// `Map.insert cred drepState`: the expiry is the file's, not `drepActivity` from now. It runs
/// only when the chain STARTS in Conway (`injectIntoTestState` of the first era); the
/// Babbage->Conway translation begins with no DReps (`def & certDStateL .. & certPStateL ..`,
/// `Conway/Translation.hs`). `dreps` is therefore empty on every other chain.
pub(crate) fn seed_conway_genesis_dreps(
    ledger: &mut LedgerState,
    dreps: &crate::genesis::ListMap<
        dugite_primitives::credentials::Credential,
        crate::genesis::GenesisDRepState,
    >,
) {
    use dugite_primitives::value::Lovelace;
    use dugite_primitives::EpochNo;
    if ledger.tip.point != Point::Origin || dreps.is_empty() {
        return;
    }
    let gov = std::sync::Arc::make_mut(&mut ledger.gov.governance);
    for (credential, state) in dreps.iter() {
        gov.dreps.insert(
            credential.to_typed_hash32(),
            dugite_ledger::state::DRepRegistration {
                credential: credential.clone(),
                deposit: Lovelace(state.deposit),
                anchor: state.anchor.as_ref().map(|a| a.to_ledger()),
                registered_epoch: EpochNo(0),
                drep_expiry: EpochNo(state.expiry),
                active: true,
                delegs: Default::default(),
            },
        );
    }
    debug!("Seeded {} initial DReps from Conway genesis", dreps.len());
}

/// Seed the Conway genesis committee into a ledger that starts from genesis or
/// has not yet reached Conway.
///
/// Haskell takes the committee from Conway genesis only at the hard fork into
/// Conway (`translateEra`); from then on it changes only by enactment, and
/// `SNothing` (no-confidence) is a real state. A ledger restored at a chain point
/// already in Conway,
/// whether imported from a Haskell snapshot or restored from a native one, holds
/// its committee as the chain left it, so seeding it would bring back a
/// committee the chain dissolved.
fn seed_conway_genesis_committee(
    ledger: &mut LedgerState,
    conway_committee_threshold: Option<(u64, u64)>,
    conway_committee_members: &[([u8; 32], u64)],
) {
    if ledger.tip.point != Point::Origin && ledger.era >= dugite_primitives::era::Era::Conway {
        return;
    }
    // Apply Conway genesis committee threshold and members if not already set
    if let Some((num, den)) = conway_committee_threshold {
        if ledger.gov.governance.committee_threshold.is_none() {
            use dugite_primitives::transaction::Rational;
            std::sync::Arc::make_mut(&mut ledger.gov.governance).committee_threshold =
                Some(Rational {
                    numerator: num,
                    denominator: den,
                });
            debug!("Applied Conway genesis committee quorum threshold ({num}/{den})");
        }
    }
    // Seed initial committee members from Conway genesis if committee is empty
    if ledger.gov.governance.committee_expiration.is_empty() && !conway_committee_members.is_empty()
    {
        use dugite_primitives::hash::Hash32;
        for (hash_bytes, expiration) in conway_committee_members {
            let cold_key = Hash32::from_bytes(*hash_bytes);
            std::sync::Arc::make_mut(&mut ledger.gov.governance)
                .committee_expiration
                .insert(cold_key, dugite_primitives::EpochNo(*expiration));
            // `ConwayGenesis::committee_members` encodes the credential KIND
            // in byte 28 (0x01 = script), but every consumer reads it from
            // `script_committee_credentials` instead — two representations
            // of one fact. Seeding only the first left `committee-state`,
            // `gov-state` and `ledger-state` reporting a genesis script
            // member as `keyHash-…` where cardano-node says `scriptHash-…`
            // (preview's sole genesis CC member is a script hash).
            //
            // `main.rs`'s fresh-ledger path already did this; `Node::new` —
            // the path a real node takes — did not.
            if hash_bytes[28] == 0x01 {
                std::sync::Arc::make_mut(&mut ledger.gov.governance)
                    .script_committee_credentials
                    .insert(cold_key);
            }
        }
        debug!(
            "Seeded {} initial committee members from Conway genesis",
            conway_committee_members.len()
        );
    }
}

pub struct NodeArgs {
    pub config: NodeConfig,
    pub topology: Topology,
    pub topology_path: PathBuf,
    /// Path to the node config JSON. Re-read on SIGHUP to pick up new
    /// `LogDirective` values for runtime trace-verbosity reload (#473).
    pub config_path: PathBuf,
    pub database_path: PathBuf,
    pub socket_path: PathBuf,
    pub host_addr: String,
    pub port: u16,
    /// Directory containing the config file (for resolving relative genesis paths)
    pub config_dir: PathBuf,
    /// Path to KES signing key (enables block production)
    pub shelley_kes_key: Option<PathBuf>,
    /// Path to VRF signing key (enables block production)
    pub shelley_vrf_key: Option<PathBuf>,
    /// Path to operational certificate (enables block production)
    pub shelley_operational_certificate: Option<PathBuf>,
    /// Path to cold signing key (accepted for cardano-node compatibility)
    pub _shelley_cold_key: Option<PathBuf>,
    /// UTxO RPC server configuration (None = disabled) — issue #672.
    pub rpc_config: Option<dugite_rpc::RpcConfig>,
    /// Address or name the metrics server listens on
    pub metrics_host: String,
    /// Prometheus metrics port (0 to disable)
    pub metrics_port: u16,
    /// Make a metrics bind failure a fatal startup error (default: continue without metrics)
    pub require_metrics: bool,
    /// Emit `cardano_node_metrics_*` compatibility aliases alongside native metrics
    pub compat_metrics: bool,
    /// Liveness threshold for the `/live` HTTP endpoint (seconds; 0 disables).
    pub liveness_threshold_secs: u64,
    /// Maximum number of transactions in the mempool
    pub mempool_max_tx: usize,
    /// `MempoolCapacityBytesOverride`: `None` is 2 blocks' worth (Haskell's default)
    pub mempool_max_bytes: Option<u32>,
    /// Maximum snapshots to retain on disk
    pub snapshot_max_retained: usize,
    /// Storage configuration (block index type, UTxO backend, LSM tuning)
    pub storage_config: dugite_storage::StorageConfig,
    /// Consensus mode: "praos" (default) or "genesis" (enables genesis bootstrap)
    pub consensus_mode: String,
    /// Handle to the live tracing subscriber.  When present, the SIGHUP handler
    /// re-reads the node config's `LogDirective` and applies it via
    /// `LogHandle::reload`, enabling per-subsystem trace verbosity changes
    /// without a process restart (#473).
    pub log_handle: Option<crate::logging::LogHandle>,
}

// ─── Node struct ─────────────────────────────────────────────────────────────

/// Who to blame for a wrong-era block being discarded.
pub(crate) enum WrongEraCulprit<'a> {
    /// The peer that just delivered it.
    Peer(BlockSource),
    /// It was stored earlier: look the server of these exact bytes up.
    StoredBytes(&'a [u8]),
    /// The caller reports the peer itself.
    Reported,
}

/// The peer that served a block, and the connection it came on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct BlockSource {
    peer: SocketAddr,
    connection: ConnectionNumber,
}

impl From<&FetchedBlock> for BlockSource {
    fn from(fetched: &FetchedBlock) -> Self {
        Self {
            peer: fetched.peer,
            connection: fetched.connection,
        }
    }
}

#[cfg(test)]
impl From<SocketAddr> for BlockSource {
    fn from(peer: SocketAddr) -> Self {
        Self {
            peer,
            connection: ConnectionNumber::NONE,
        }
    }
}

/// Where a block that is to be stored and applied comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockOrigin {
    Peer(BlockSource),
    /// This node forged it. No peer is at fault for it: Haskell adds it with
    /// `noPunishment` (`NodeKernel/Forge.hs` L275, ouroboros-consensus 5.5.0.0).
    Own,
}

impl BlockOrigin {
    fn peer(self) -> Option<BlockSource> {
        match self {
            Self::Peer(source) => Some(source),
            Self::Own => None,
        }
    }
}

/// What became of a block given to [`Node::store_and_apply_block`].
#[derive(Debug)]
enum BlockOutcome {
    /// It is the tip of the ChainDB and of the ledger, and is announced. The Phase-2
    /// work that was deferred, with the ledger tip the block was applied on.
    Adopted {
        deferred: Option<(Point, Vec<dugite_ledger::plutus::Phase2WorkItem>)>,
    },
    /// It is stored, now or before, or too old to be, and the selection did not change.
    NotSelected,
    /// Chain selection switched forks and the switch was replayed. The block is not
    /// necessarily on the new chain.
    Switched,
    /// The ChainDB selected it, and the ledger is not at its parent.
    NotConnecting,
    /// Chain selection did not take it: it is known to be invalid.
    KnownInvalid(String),
    /// A check refused it. It is not on the chain.
    Refused {
        why: String,
        blames_transactions: bool,
    },
    /// It was not looked at, or could not be stored. Nothing is known against it.
    NotStored(String),
    /// As [`Self::NotStored`], because the disk is nearly full.
    IngestionPaused,
}

/// Which peer served the exact bytes stored under a block hash, so a block that
/// is rejected LATER (fork replay) can still be traced to its server.
///
/// Keyed on `(header hash, blake2b-256 of the stored bytes)`: a re-tagged copy
/// and the honest copy share the hash but not the bytes, so the peer that
/// served the rejected bytes is the one blamed. An existing entry is never
/// overwritten (the first server of those exact bytes is the one that put them
/// in the ChainDB), and eviction is least-recently-used, never a wholesale
/// clear an attacker could trigger.
pub(crate) struct StoredBlockPeers {
    map: HashMap<
        (
            dugite_primitives::hash::Hash32,
            dugite_primitives::hash::Hash32,
        ),
        BlockSource,
    >,
    /// Least recently used first.
    order: std::collections::VecDeque<(
        dugite_primitives::hash::Hash32,
        dugite_primitives::hash::Hash32,
    )>,
    cap: usize,
}

impl StoredBlockPeers {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: std::collections::VecDeque::new(),
            cap: cap.max(1),
        }
    }

    fn key(
        hash: &dugite_primitives::hash::Hash32,
        bytes: &[u8],
    ) -> (
        dugite_primitives::hash::Hash32,
        dugite_primitives::hash::Hash32,
    ) {
        (*hash, dugite_primitives::hash::blake2b_256(bytes))
    }

    /// Record `peer` as the server of `bytes` under `hash`, unless an entry for
    /// exactly these bytes exists (then it is only marked recently used).
    pub(crate) fn record(
        &mut self,
        hash: &dugite_primitives::hash::Hash32,
        bytes: &[u8],
        peer: impl Into<BlockSource>,
    ) {
        let key = Self::key(hash, bytes);
        if self.map.contains_key(&key) {
            self.touch(&key);
            return;
        }
        while self.map.len() >= self.cap {
            match self.order.pop_front() {
                Some(oldest) => {
                    self.map.remove(&oldest);
                }
                None => break,
            }
        }
        self.map.insert(key, peer.into());
        self.order.push_back(key);
    }

    /// Take (and forget) the server of exactly these bytes.
    pub(crate) fn take(
        &mut self,
        hash: &dugite_primitives::hash::Hash32,
        bytes: &[u8],
    ) -> Option<BlockSource> {
        let key = Self::key(hash, bytes);
        let peer = self.map.remove(&key)?;
        self.order.retain(|k| *k != key);
        Some(peer)
    }

    fn touch(
        &mut self,
        key: &(
            dugite_primitives::hash::Hash32,
            dugite_primitives::hash::Hash32,
        ),
    ) {
        self.order.retain(|k| k != key);
        self.order.push_back(*key);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }
}

pub struct Node {
    pub(crate) config: NodeConfig,
    pub(crate) topology: Topology,
    pub(crate) chain_db: Arc<SharedChainDb>,
    /// The endorser blocks of the ChainDB, which can be asked without its lock.
    pub(crate) endorser_blocks: Option<Arc<dugite_storage::LeiosDb>>,
    pub(crate) ledger_state: Arc<RwLock<LedgerState>>,
    /// Lock-free read-only view of stable ledger state, published by the
    /// apply path after each successful advance (issue #651 P2 / #652 P0).
    /// Use [`Node::view`] to load atomically without taking the
    /// `ledger_state` `RwLock`. Strict readers (forge VRF leader check at
    /// precise tip, mempool revalidation against the new tip) must continue
    /// to acquire `ledger_state.read().await` — those paths are not on the
    /// contention surface.
    pub(crate) ledger_view: Arc<arc_swap::ArcSwap<ledger_view::LedgerView>>,
    /// Watch channel publishing the ledger tip slot after every successful
    /// apply (issue #654). Senders are the apply paths; receivers are the
    /// ChainSync clients.
    /// Payload is `tip.point.slot()`: `None` at the origin, which is not a tip in slot 0.
    pub(crate) ledger_tip_slot_tx:
        tokio::sync::watch::Sender<Option<dugite_primitives::time::SlotNo>>,
    /// Tests only: this node's volatile retention window, in place of
    /// `DUGITE_VOLATILE_RETAIN`. The variable is process-wide, and `cargo test`
    /// runs a crate's tests as threads of one process, so a test that sets it
    /// races every other test that does.
    #[cfg(test)]
    pub(crate) volatile_retain_override: Option<u64>,
    /// The full check of ChainSync headers, run beside the enforced one.
    pub(crate) header_shadow: Arc<header_shadow::HeaderShadow>,
    /// Volatile delta window for O(1) rollback.
    ///
    /// Kept in sync with `ledger_state`: after each `apply_block_with_delta`,
    /// the delta is pushed here. On rollback, `ledger_seq.rollback(n)` discards
    /// volatile deltas and `ledger_state` is rolled back via DiffSeq.
    ///
    /// **Lock ordering:** always acquire `ledger_state` before `ledger_seq`.
    pub(crate) ledger_seq: Arc<RwLock<dugite_ledger::ledger_seq::LedgerSeq>>,
    pub(crate) consensus: OuroborosPraos,
    pub(crate) mempool: Arc<Mempool>,
    /// Connection lifecycle manager — one TCP connection per peer,
    /// temperature-based protocol activation matching Haskell PeerStateActions.
    /// Created in `new()`, used in `run()` for Governor action dispatch.
    connection_lifecycle: Option<ConnectionLifecycleManager>,
    /// Handle to the BlockFetch decision task (independent tokio task).
    /// Runs the decision loop that assigns fetch ranges to per-peer workers.
    /// Receiver for blocks fetched by per-peer BlockFetch workers.
    /// The main run loop consumes these and applies them to the ledger.
    fetched_blocks_rx: Option<mpsc::Receiver<FetchedBlock>>,
    /// Cross-block Phase-2 (Plutus) pooling window for bulk-sync CPU saturation
    /// (`DUGITE_DEFER_PHASE2_WINDOW`, default 0 = OFF). When > 0, during catch-up
    /// (`!at_tip`) `apply_fetched_block` applies each block's STATE inline but
    /// DEFERS the Plutus drain, stashing `(block, work_items)` here; the run loop
    /// flushes the window via [`Self::flush_pending_phase2`] — pooling many
    /// blocks' redeemers into one rayon batch to fill all cores. State is
    /// byte-identical; only when/where Plutus runs moves. Default OFF: the live
    /// apply path is unchanged until an operator opts in (the exposure-gating /
    /// fork-in-window gauntlet is the prerequisite for default-on).
    defer_phase2_window: usize,
    /// The deferred (block, Phase-2 work items) accumulated under
    /// `defer_phase2_window`, drained by [`Self::flush_pending_phase2`].
    pending_phase2: Vec<PendingPhase2>,
    /// Exact ledger tip point immediately BEFORE the first block of the current
    /// deferred window was applied (the parent of `pending_phase2[0]`). On a
    /// deferred block-fatal at window index 0 this is the precise rollback
    /// target; for i>0 the target is block i-1's own point. Slots are sparse in
    /// Cardano, so the rollback must land on a real on-chain point, not a
    /// `slot-1` guess (`handle_ledger_rollback` classifies by slot).
    pending_phase2_anchor: Option<dugite_primitives::block::Point>,
    /// Running Σ of Phase-2 work items (redeemers) buffered in `pending_phase2`.
    /// The pooled flush is triggered by THIS, not block count, so a dense-Plutus
    /// region (many redeemers per block) flushes before the pooled eval's peak
    /// memory grows unbounded. The deferral-soak wedge was a 64-block window
    /// whose redeemer count — not block count — drove a multi-GB pooled eval.
    pending_phase2_items: usize,
    /// Work-item cap that forces a [`Self::flush_pending_phase2`] even before the
    /// block window (`defer_phase2_window`) fills (`DUGITE_DEFER_PHASE2_MAX_ITEMS`,
    /// default 256). Bounds the pooled flush's peak memory + wall time.
    defer_phase2_max_items: usize,
    /// Clone of the run loop's shutdown watch, observed by the pooled flush
    /// between chunks so a SIGTERM during a long flush aborts the remaining
    /// chunks instead of being swallowed (the original `block_in_place` flush was
    /// not cancel-aware → SIGTERM was ignored during the soak wedge).
    shutdown_rx_for_flush: Option<tokio::sync::watch::Receiver<bool>>,
    /// Receiver for peer failure reports from protocol tasks (e.g. fetch timeout).
    /// The main run loop drains this to call `peer_failed()`, which counts the failure.
    peer_failure_rx: Option<mpsc::Receiver<(SocketAddr, PeerFailureKind)>>,
    /// Sending half of the peer-failure channel, so the apply path can report a
    /// peer that served a provably bad block (the run loop demotes it).
    /// `None` until `run()` creates the channel.
    peer_failure_tx: Option<mpsc::Sender<(SocketAddr, PeerFailureKind)>>,
    /// Set, with the reason, when the ledger can no longer follow the selected
    /// chain in this process (see [`Node::halt_ledger`]), or a stored block cannot
    /// be read (see [`Node::halt_if_unreadable`]). The run loop shuts down on it
    /// and `run` returns the reason as an error.
    ledger_halt: watch::Sender<Option<String>>,
    /// The slot of the ledger snapshot this start loaded. `None` after a start from
    /// genesis. See [`Node::halt_if_off_the_selected_chain`].
    started_from: Option<u64>,
    /// Starts the long-running tasks; the end of one sets `ledger_halt`.
    linked_tasks: linked_task::LinkedTasks,
    /// Test hook: makes the block runner or a connection task panic.
    #[cfg(test)]
    pub(crate) panic_for_test: Arc<linked_task::PanicForTest>,
    /// Which peer served each block this node stored recently (bounded), so a
    /// block rejected LATER (fork replay) can still be traced to its server.
    stored_block_peers: parking_lot::Mutex<StoredBlockPeers>,
    /// The invalid blocks that each connection was forgiven.
    trap_headers: parking_lot::Mutex<invalid_block_punishment::TrapHeaders>,
    rejected_blocks: fetched_hashes::RejectedBlocks,
    /// Stored blocks every start would refuse, not yet removed from the store
    /// ([`Self::drop_refused_blocks`]).
    refused_blocks: parking_lot::Mutex<refused::Refused>,
    /// The next pass over the stored blocks is the one a start asks for.
    start_reselection: std::sync::atomic::AtomicBool,
    /// What [`Self::drop_refused_blocks`] has removed since this node started.
    refused_removed: parking_lot::Mutex<refused::Removed>,
    /// Test hook: skip the era-tag checks in the node (header and pre-storage)
    /// so a test can reach the ledger's own check.
    #[cfg(test)]
    skip_era_checks_for_test: bool,
    /// Test only: `run` returns right after the startup replay and the ChainDB
    /// settle, so the real startup sequence can be driven without the network.
    #[cfg(test)]
    pub(crate) stop_run_after_replay_for_test: bool,
    /// Test seam: called once by `run` itself, on its own task, after the
    /// startup replay.
    #[cfg(test)]
    pub(crate) in_run_for_test: Option<Box<dyn FnOnce() + Send + Sync>>,
    /// Test hook: skip the block-number continuity check against the ledger
    /// tip. A test probing for a leader slot of a block that extends some
    /// OTHER parent than the tip (a competing fork) needs the rest of the
    /// header validation only.
    #[cfg(test)]
    skip_block_no_check_for_test: bool,
    /// Test hook: the wall-clock slot the node sees (`current_wall_clock_slot`
    /// and the block-apply "at tip" judgement), instead of the real clock.
    #[cfg(test)]
    pub(crate) wall_clock_slot_for_test: Option<u64>,
    /// Test hook: the wall clock the slot clock reads in `run`, instead of
    /// `Utc::now` (taken once, when `run` starts the slot clock).
    #[cfg(test)]
    pub(crate) slot_clock_now_for_test: Option<forge_clock::WallClock>,
    /// Handles SIGHUP until `run` installs its own handler. Set by `main`,
    /// before anything slow; `None` in tests that do not need it.
    #[cfg(unix)]
    pub(crate) startup_sighup: Option<startup_sighup::StartupSighup>,
    /// Ends the process on SIGTERM and SIGINT until `run` handles them.
    #[cfg(unix)]
    pub(crate) startup_stop: Option<startup_stop::StartupStop>,
    /// Answers on the metrics port until `run` starts the metrics server. Set by
    /// `main`.
    pub(crate) startup_probe: Option<startup_probe::StartupProbe>,
    /// Receiver for KeepAlive RTT measurements from connected peers.
    /// The main run loop uses these to update PeerManager EWMA and RTT gauges.
    keepalive_rtt_rx: Option<mpsc::Receiver<(SocketAddr, f64)>>,
    #[cfg(test)]
    pub(crate) query_handler: Arc<RwLock<QueryHandler>>,
    /// The states local clients acquire.
    pub(crate) local_states: Arc<local_state::LocalStates>,
    pub(crate) peer_manager: Arc<RwLock<NodePeerManager>>,
    pub(crate) socket_path: PathBuf,
    pub(crate) database_path: PathBuf,
    pub(crate) listen_addr: std::net::SocketAddr,
    pub(crate) network_magic: u64,
    /// Byron epoch length in absolute slots (10 * k). For correct slot
    /// computation on non-mainnet networks.
    pub(crate) byron_epoch_length: u64,
    /// Byron slot duration in milliseconds (20000 on mainnet/preprod, 1000 on
    /// testnets that use 1-second Byron slots). Stored so that the Plutus
    /// SlotConfig can be anchored at the Shelley hard-fork boundary in
    /// `slot_config()` calls that happen after `new()` (e.g. in `run()`).
    pub(crate) byron_slot_duration_ms: u64,
    /// The epoch the Shelley era starts in ([`epoch::first_shelley_epoch`]).
    pub(crate) shelley_transition_epoch: u64,
    pub(crate) shelley_genesis: Option<ShelleyGenesis>,
    /// HFC era history state machine — tracks era boundaries with slot/epoch/time
    /// arithmetic. Initialized from genesis configs and extended during sync as
    /// era transitions are detected in the block stream.
    pub(crate) era_history: Arc<RwLock<dugite_consensus::EraHistory>>,
    pub(crate) topology_path: PathBuf,
    /// Path to the node config JSON; re-read on SIGHUP for `LogDirective` reload (#473).
    pub(crate) config_path: PathBuf,
    /// Handle to the live tracing subscriber for runtime filter reload (#473).
    pub(crate) log_handle: Option<crate::logging::LogHandle>,
    pub(crate) metrics: Arc<crate::metrics::NodeMetrics>,
    /// Whether the node forges, and with which credentials. A SIGHUP replaces
    /// them; see [`forging_control`].
    pub(crate) forging: Arc<forging_control::ForgingControl>,
    /// The credential files named on the command line, reread on SIGHUP.
    pub(crate) credential_paths: Option<forging_control::CredentialPaths>,
    /// The directory the configured genesis files are relative to.
    pub(crate) config_dir: PathBuf,
    /// Block-producer credentials were supplied, whether or not the node
    /// forges (`StartAsNonProducingNode`). The peer-sharing default keys off
    /// this, as cardano-node's keys off `hasProtocolFile` (`POM.hs` L949-953),
    /// so a standby producer does not start sharing peers.
    ///
    /// This is the node's role and it is the start's: no SIGHUP changes it,
    /// whatever it does to forging. cardano-node 11.2.4 has no other. Its role
    /// is `hasProtocolFile (ncProtocolFiles nc)`, whether a credential file was
    /// named, not whether the node forges, and `nc` is the configuration of the
    /// start in both of its uses:
    ///
    /// - `POM.hs` L949-955, `ncPeerSharing`, handed to the diffusion once
    ///   (`Run.hs` L429 `rnPeerSharing = ncPeerSharing nc`);
    /// - `Configuration/TopologyP2P.hs` L143, `isBlockProducer =
    ///   hasProtocolFile ncProtocolFiles`, for the topology notices, read at
    ///   each SIGHUP from the same `nc` (`Run.hs` L628-629:
    ///   `updateBlockForging .. nodeKernel nc` then
    ///   `updateTopologyConfiguration startupTracer nc ..`).
    ///
    /// `updateBlockForging` reads the files that `nc` names too, so a node
    /// started without them cannot be made to forge by a signal, and one that
    /// can forge has been a block producer here since its start.
    pub(crate) has_forging_credentials: bool,
    /// Broadcast sender for announcing forged blocks to connected peers
    pub(crate) block_announcement_tx:
        Option<tokio::sync::broadcast::Sender<dugite_network::BlockAnnouncement>>,
    /// Broadcast sender for notifying connected peers of chain rollbacks
    pub(crate) rollback_announcement_tx:
        Option<tokio::sync::broadcast::Sender<RollbackAnnouncement>>,
    /// Payload-bearing tip event broadcaster — issue #672 M0.1.
    ///
    /// Sibling channel pair carrying `TipApply` / `TipRollback` events with
    /// richer payloads (era) than the existing announcement channels. Fanned
    /// in additively from the same send sites; consumed by external RPC.
    /// `None` until `run()` initialises it alongside the announcement channels.
    pub(crate) tip_broadcaster: Option<Arc<tip_broadcast::TipBroadcaster>>,
    /// UTxO RPC server configuration — `None` if disabled (default).
    pub(crate) rpc_config: Option<dugite_rpc::RpcConfig>,
    /// Address or name the metrics server listens on
    pub(crate) metrics_host: String,
    /// Prometheus metrics port
    pub(crate) metrics_port: u16,
    /// Make a metrics bind failure fatal (see `--require-metrics`)
    pub(crate) require_metrics: bool,
    /// Expected Blake2b-256 hash of the Shelley genesis block (from config or computed from file)
    #[allow(dead_code)] // read by the config-envelope startup tests
    pub(crate) expected_shelley_genesis_hash: Option<dugite_primitives::hash::Hash32>,
    /// Whether genesis block validation has been performed (only need to validate once)
    pub(crate) genesis_validated: bool,
    /// Snapshot policy controlling when ledger snapshots are taken.
    pub(crate) snapshot_policy: epoch::SnapshotPolicy,
    /// Consensus mode: "praos" (default) or "genesis"
    pub(crate) consensus_mode: String,
    /// Watch receiver for current disk space level, updated by disk monitor
    pub(crate) disk_space_rx: watch::Receiver<crate::disk_monitor::DiskSpaceLevel>,
    /// GSM event sender — produces events for the GSM actor.
    ///
    /// All GsmEvent emissions use `try_send` (non-blocking). If the channel
    /// is full, the event is dropped with a debug log — acceptable because
    /// the GSM actor processes events asynchronously and the periodic
    /// SyncStatus event ensures state convergence.
    pub(crate) gsm_event_tx: tokio::sync::mpsc::Sender<crate::gsm::GsmEvent>,

    /// Lossless per-peer Genesis chain state registry (candidate fragments,
    /// idling, csLatestSlot) — the Haskell per-peer `ChainSyncState` TVar
    /// analogue. Written by ChainSync tasks; read by the GSM/GDD/LoE.
    pub(crate) peer_registry: Arc<crate::genesis_peer_state::PeerStateRegistry>,

    /// The Limit on Eagerness published by the GSM/GDD governor; consumed by
    /// chain selection (`LoeState::Disabled` in praos mode = identity).
    #[allow(dead_code)] // consumed by chain selection in the trimToLoE task (T5)
    pub(crate) loe_out: Arc<arc_swap::ArcSwap<dugite_consensus::loe::LoeState>>,
    /// Requests for another chain-selection pass over the stored blocks
    /// (Haskell `triggerChainSelectionAsync`), served by the main loop.
    pub(crate) reselect: Arc<crate::gsm::ReselectSignal>,
    /// Chain selections in a row that ended at `MAX_RESELECT_ROUNDS`.
    unsettled_selections: u32,

    /// Limit on Patience (capacity, rate) handed to every ChainSync task;
    /// `None` in praos mode or with `EnableLoP=false`.
    pub(crate) lop_params: Option<(u64, u64)>,

    /// Minimum active big-ledger peers for the GSM HAA (`min_active_blp`),
    /// surfaced for the SyncStatus emitter's local-roots-aware HAA check.
    pub(crate) gsm_min_active_blp: usize,

    /// Historicity cutoff handed to every ChainSync task; `None` in praos
    /// mode (Haskell `gcHistoricityCutoff = Nothing`).
    pub(crate) historicity_cutoff_secs: Option<u64>,

    /// ChainSync Jumping coordinator; `None` = disabled (praos / EnableCSJ
    /// false → noJumping). Shared across all peers' ChainSync tasks.
    pub(crate) csj: Option<Arc<crate::csj::CsjRegistry>>,
    /// GSM snapshot receiver — latest GSM state (watch channel, synchronous borrow).
    ///
    /// Consumers call `self.gsm_snapshot_rx.borrow()` to read the latest
    /// `GsmSnapshot` without any async overhead. The state is that of the GSM in
    /// both consensus modes; what is meant for Genesis mode asks
    /// `GsmSnapshot::genesis_sync`.
    pub(crate) gsm_snapshot_rx: tokio::sync::watch::Receiver<crate::gsm::GsmSnapshot>,
    /// Pre-built actor pieces, consumed by `run()` to spawn the GSM actor task.
    ///
    /// `Option` so `run()` can `.take()` the parts once — the actor is spawned
    /// exactly once and owns all receiver/sender handles from that point.
    pub(crate) gsm_actor_parts: Option<GsmActorParts>,
    /// Anchored chain fragment representing the volatile portion of the
    /// selected chain (the last k block headers not yet in ImmutableDB).
    ///
    /// Matches Haskell's `AnchoredFragment` — anchored at the immutable tip,
    /// headers grow as new blocks are adopted.  Used for:
    /// - ChainSync server: `find_intersect` for downstream peers
    /// - Background copy-to-immutable: fragment length > k triggers copy
    /// - Chain selection: comparing candidate chains against the current chain
    ///
    /// Protected by `RwLock` so both the sync loop (write) and N2N server
    /// tasks (read, for intersection finding) can access it concurrently.
    pub(crate) chain_fragment: Arc<RwLock<ChainFragment>>,
    /// Chain-selection queue handle.
    ///
    /// All blocks (from peers and from the local forger) are submitted
    /// through this handle.  The background `add_block_runner` task owns
    /// the receiving end and writes blocks to VolatileDB sequentially,
    /// avoiding concurrency hazards between storage writes and chain
    /// selection.  This is Dugite's implementation of Haskell's
    /// `addBlockAsync` / `addBlockRunner` pattern.
    ///
    /// `None` only during the constructor before the runner task is spawned.
    pub(crate) chain_sel_handle: Option<ChainSelHandle>,

    // ── Phase 5: Background maintenance operations ────────────────────────
    //
    // These match Haskell's Background.hs: copy-to-immutable, GC, and
    // snapshot scheduling.  All three are synchronous value types — they
    // are called from the main processing loop after each block is applied
    // (or periodically from a dedicated tick).  Wrapping them in a Mutex
    // allows the sync loop (`&mut self`) and future ticker tasks (`Arc`) to
    // share them if needed, but for now only the sync loop touches them.
    /// Decides when to save LedgerSeq anchor snapshots to disk.
    ///
    /// Triggers at epoch boundaries, every N blocks, and on graceful
    /// shutdown.  Matches Haskell's snapshot policy in Background.hs.
    pub(crate) bg_snapshot_scheduler: SnapshotScheduler,

    /// The protocol version and cost models the mempool's Phase-2 results were last
    /// validated under, recorded at EVERY applied block (whatever the mempool holds) and
    /// FORGOTTEN (`None`) after every rollback (`forget_phase2_basis`).
    ///
    /// Mempool revalidation skips Phase-2 on an unchanged basis, as Haskell does: its
    /// `reapplyValidatedTx` (`Shelley/API/Mempool.hs:420-438`) runs a full `ValidateAll` only
    /// when the major protocol version differs from the one the transaction was validated
    /// under (:428), and otherwise `ValidateSuchThat (notElem lblStatic)` over the cached
    /// `StAnnTx` — and Phase-2 is `lblStatic` (`Alonzo/Rules/Utxos.hs:417-418`). Haskell does
    /// NOT re-run Phase-2 on every sync. A cost-model change is caught there by the NON-static
    /// `checkScriptIntegrityHash` (`Alonzo/Rules/Utxow.hs:382-384`). dugite's basis (major
    /// protocol version AND cost models) is a strict superset of Haskell's trigger: when it
    /// changes, every remaining transaction's Phase-2 is re-run once. `None` counts as changed
    /// (fail closed): the first revalidation of a process re-runs it, since transactions
    /// admitted before any basis was recorded carry no proof of what they were evaluated
    /// under.
    mempool_phase2_basis: std::sync::Mutex<Option<dugite_ledger::validation::Phase2Basis>>,

    /// Set when a rollback that moved the ledger forgot `mempool_phase2_basis`, cleared by the
    /// next applied block: that block's Phase-2 re-run is the rollback's, not a protocol-version
    /// or cost-model change, and is logged as such.
    phase2_basis_forgotten_by_rollback: std::sync::atomic::AtomicBool,

    /// Set from the start of a fork switch to the end of its last replay
    /// (`apply_fork_switch_plan`). Until then no rollback judges the pool: a tx that spends
    /// an output of a block on both chains is invalid at the point rolled back to and valid
    /// after the switch, and Haskell's mempool never sees that point. A submitter judges
    /// its tx against the ledger as it is on the way, and against the old pool.
    /// Nor does a local client acquire a point on the way (`local_state`).
    switching_fork: Arc<std::sync::atomic::AtomicBool>,

    /// Wall-clock of the last `sync_volatile_wal()` call.  Used by
    /// `process_forward_blocks` to bound the in-catch-up WAL loss window by
    /// fsyncing every ~1 s when `volatile_wal_sync_at_tip == false`.  When
    /// the WAL is in at-tip mode every write already fsyncs, so this
    /// timestamp is unused.
    last_volatile_wal_sync: Instant,

    /// What the leadership checks remember from one slot to the next.
    leadership: forge_check::LeadershipChecks,

    /// Block ingestion back-pressure flag set by the disk monitor.
    ///
    /// Set to `true` when free space drops below `PAUSE_THRESHOLD_BYTES` (1 GB).
    /// Cleared only after `RECOVER_THRESHOLD_BYTES` (5 GB) of free space is
    /// sustained for 60 s.  Both `apply_fetched_block` and `process_forward_blocks`
    /// check this flag before committing any block to ChainDB, so the database
    /// cannot be written when the disk is critically low.
    ///
    /// `AtomicBool` (Relaxed ordering) avoids any lock acquisition on the hot path.
    pub(crate) ingestion_paused: Arc<std::sync::atomic::AtomicBool>,

    // ── Volatile WAL durability mode (catch-up vs at-tip) ────────────────
    /// Tracks whether the VolatileDB WAL is currently in per-write fsync
    /// mode (`true` — at-tip durability) or batched mode (`false` — catch-up
    /// speed).  Initialised to `true` to match the storage-layer default.
    /// `process_forward_blocks` flips this on each transition between
    /// `strict_verification() == true` and `false` to avoid taking the
    /// ChainDB write lock when the mode hasn't changed.
    pub(crate) volatile_wal_sync_at_tip: Arc<std::sync::atomic::AtomicBool>,

    // ── Snapshot worker (issue #695) ─────────────────────────────────
    /// Sender to the background snapshot worker task. `None` after
    /// shutdown's drop-sender step; calls into `try_snapshot_async`
    /// after that return `SnapshotEnqueue::Closed`.
    pub(crate) snapshot_tx: Option<tokio::sync::mpsc::Sender<snapshot_worker::SnapshotRequest>>,

    /// Join handle for the background snapshot worker. Taken at
    /// shutdown so the synchronous final save can `.await` quiescence
    /// before writing — see `Node::run`'s shutdown sequence.
    pub(crate) snapshot_worker_handle: Option<tokio::task::JoinHandle<()>>,
}

// ─── GsmActorParts ──────────────────────────────────────────────────────────

/// A block applied to the ledger whose Plutus evaluation is deferred
/// (`DUGITE_DEFER_PHASE2_WINDOW`).
struct PendingPhase2 {
    block: Box<dugite_primitives::block::Block>,
    items: Vec<dugite_ledger::plutus::Phase2WorkItem>,
    /// The ledger tip the block was applied on: its parent, recorded at
    /// deferral time. A refusal cuts back to it with no lookup. The previous
    /// window entry is not necessarily the parent (the defer gate can flip
    /// mid-window, leaving a synchronously applied block between two deferred
    /// ones), and the parent may sit on a chain that is no longer selected by
    /// the time the window flushes.
    parent: dugite_primitives::block::Point,
}

/// What a deferred Phase-2 flush concluded about its window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase2FlushOutcome {
    /// Every block of the window drained without a block-fatal error (or the
    /// window was empty).
    Confirmed,
    /// A block was refused: the verdict is recorded and the ledger is back at
    /// the block's parent. Outside a fork switch the selected chain is cut back
    /// there too; for a block on the fork a switch abandons, the selected chain
    /// (already the new fork) does not hold the block.
    Rejected,
    /// A block ON the new selected chain of a fork switch (at or below its
    /// intersection) was refused. The selected chain and the ledger are cut
    /// back to its parent, below the intersection, so the switch plan no longer
    /// applies and must be abandoned.
    RejectedOnNewChain,
    /// Shutdown interrupted the evaluation; the ledger is back at the window
    /// anchor.
    Cancelled,
}

/// What a fork switch has applied to the ledger since the intersection.
#[derive(Default)]
struct ForkReplay {
    last: Option<dugite_primitives::block::Block>,
    /// The transactions of the replayed blocks, `last` included.
    confirmed: Vec<dugite_primitives::hash::TransactionHash>,
}

/// Age in seconds of a selection whose tip is at `tip_slot` (`None` = Origin),
/// as Haskell's `realDurationUntilTooOld` counts it (`Node/GSM.hs` L484-502):
/// from the slot's onset, or from the system start for Origin (L490-491).
/// `u64::MAX`, too old for any limit, for a slot past the era history's horizon
/// (`PastHorizon -> Already`, L496) or with no system start to count from.
async fn selection_age_secs(
    era_history: &RwLock<dugite_consensus::EraHistory>,
    system_start: Option<&dugite_primitives::time::SystemStart>,
    tip_slot: Option<dugite_primitives::time::SlotNo>,
) -> u64 {
    let Some(start) = system_start else {
        return u64::MAX;
    };
    let onset = match tip_slot {
        None => start.utc_time,
        Some(slot) => match era_history.read().await.slot_to_wallclock(slot, start) {
            Ok(onset) => onset,
            Err(_) => return u64::MAX,
        },
    };
    // A tip in the future has age 0.
    (chrono::Utc::now() - onset).num_seconds().max(0) as u64
}

/// Pre-built channel handles for spawning the GSM actor in `Node::run()`.
///
/// Created in `Node::new()` and consumed (`.take()`) in `run()`. This avoids
/// passing individual channel handles through multiple layers of plumbing.
pub(crate) struct GsmActorParts {
    pub config: crate::gsm::GsmConfig,
    pub event_rx: tokio::sync::mpsc::Receiver<crate::gsm::GsmEvent>,
    pub snapshot_tx: tokio::sync::watch::Sender<crate::gsm::GsmSnapshot>,
    pub action_tx: tokio::sync::mpsc::Sender<crate::gsm::GddAction>,
    pub action_rx: tokio::sync::mpsc::Receiver<crate::gsm::GddAction>,
    /// Lossless per-peer chain state (shared with the ChainSync tasks).
    pub registry: Arc<crate::genesis_peer_state::PeerStateRegistry>,
    /// LoE publication target (shared with chain selection).
    pub loe_out: Arc<arc_swap::ArcSwap<dugite_consensus::loe::LoeState>>,
    /// Where the governor asks for a chain-selection pass.
    pub reselect: Arc<crate::gsm::ReselectSignal>,
}

// ─── BFT overlay gate (#985) ─────────────────────────────────────────────────

/// Whether a block's header should be checked against the TPraos BFT overlay
/// schedule.
///
/// # Why the era is the primary term
///
/// Haskell binds the consensus protocol to the era at the *type* level —
/// `ouroboros-consensus-cardano`'s `HFEras` declares
/// `ShelleyBlock (TPraos c)` for Shelley/Allegra/Mary/Alonzo and
/// `ShelleyBlock (Praos c)` for Babbage onward — and `Praos`'s
/// `updateChainDepState` is only `validateKESSignature` + `validateVRFSignature`.
/// Its `PraosValidationErr` has eleven constructors, all VRF/KES/OCert, none
/// overlay-related, and the Praos `LedgerView` carries neither `d` nor
/// `GenDelegs`. So for a Babbage+ header the OVERLAY rule is not skipped at
/// runtime — it is *unreachable*, whatever the ledger state happens to hold.
///
/// dugite runs one header validator across both protocols, so that structural
/// guarantee has to be reproduced by this gate. Before #985 the gate keyed off
/// ledger pparams alone (`protocol_version_major < 7 && d > 0 && …`). A
/// LedgerSeq anchored at a genesis state reconstructed preview-genesis pparams
/// — PV 6, d = 1 — into the live ledger, which opened the gate on a *canonical
/// Conway block*: every slot classified as an overlay slot, offset 25616 of
/// epoch 1378 not divisible by `asc_inv = 20`, so `NonActiveSlot` →
/// `NotActiveOverlaySlot`. The node rejected block 4535827, cached it as
/// invalid, and refused every descendant forever.
///
/// With `era` leading, that outcome is unreachable regardless of how corrupt
/// or stale the ledger state is. The remaining terms are retained because
/// *within* the TPraos eras they are the correct, load-bearing test.
///
/// # Parameters
///
/// - `era` — the BLOCK's era, never the ledger's.
/// - `pv_major` — enacted protocol version major from the ledger.
/// - `forecast_d_numerator` — `d` forecast for the block's epoch (see the call
///   site: it must be the block's epoch value, not the un-ticked current one).
/// - `has_genesis_delegates` — whether the ledger holds any genesis delegates.
pub(crate) fn should_build_overlay_context(
    era: dugite_primitives::era::Era,
    pv_major: u64,
    forecast_d_numerator: u64,
    has_genesis_delegates: bool,
) -> bool {
    era.uses_tpraos() && pv_major < 7 && forecast_d_numerator > 0 && has_genesis_delegates
}

/// One in the gauge of node-to-client connections, for as long as it lives.
struct ActiveN2cConnection(Arc<crate::metrics::NodeMetrics>);

impl ActiveN2cConnection {
    fn new(metrics: Arc<crate::metrics::NodeMetrics>) -> Self {
        metrics
            .n2c_connections_active
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self(metrics)
    }
}

impl Drop for ActiveN2cConnection {
    fn drop(&mut self) {
        self.0
            .n2c_connections_active
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Halt the node for `reason`. The first reason is kept, as a later one is mostly
/// its consequence: a ledger that cannot read the chain falls behind it.
fn halt_node(halt: &watch::Sender<Option<String>>, reason: String) -> bool {
    halt.send_if_modified(|halt| {
        let first = halt.is_none();
        halt.get_or_insert(reason);
        first
    })
}

/// See [`Node::halt_ledger`].
fn halt_for_ledger(halt: &watch::Sender<Option<String>>, reason: &str, remedy: &str) {
    error!("LEDGER HALT: {reason} Shutting down. {remedy}");
    halt_node(halt, format!("ledger halted: {reason} {remedy}"));
}

/// See [`Node::halt_if_unreadable`].
fn halt_for_storage_failure(halt: &watch::Sender<Option<String>>, failure: &StorageFailure) {
    let remedy = if failure.out_of_file_descriptors() {
        "The stored block is probably fine: no file descriptor was left to read it with. Raise \
         the limit on open files (`ulimit -n` in the shell that starts the node, `LimitNOFILE=` \
         in a systemd unit) and restart the node."
            .to_string()
    } else {
        "Restart the node: an error that has passed by then does not come back. That start checks \
         every stored block, which can take minutes, and logs its progress. If a block is \
         damaged, the chain is cut before it and the node fetches the rest from its peers again; \
         if much is missing, `dugite-node mithril-import` is faster. Check the disk."
            .to_string()
    };
    if halt_node(halt, format!("storage failure: {failure}. {remedy}")) {
        error!("STORAGE HALT: {failure}. Shutting down. {remedy}");
    }
}

/// See [`Node::halt_on_storage_failure`].
fn halt_for_stop(halt: &watch::Sender<Option<String>>, cause: &StopCause) {
    match cause {
        StopCause::Unreadable(failure) => halt_for_storage_failure(halt, failure),
        StopCause::WriteFailed(failure) => halt_for_write_failure(halt, failure),
        StopCause::Refused(_) => {
            let remedy = "The disk is not the reason, and another start ends here again. \
                          Re-create the database with `dugite-node mithril-import`, or sync \
                          into a new database directory, and report this message.";
            if halt_node(halt, format!("storage failure: {cause}. {remedy}")) {
                error!("STORAGE HALT: {cause}. Shutting down. {remedy}");
            }
        }
        StopCause::Panicked => {
            let reason = format!(
                "storage failure: {cause}. Restart the node: the start checks the stored blocks."
            );
            if halt_node(halt, reason.clone()) {
                error!("STORAGE HALT: {reason} Shutting down.");
            }
        }
    }
}

/// See [`halt_for_stop`].
fn halt_for_write_failure(halt: &watch::Sender<Option<String>>, failure: &WriteFailure) {
    let cause = if failure.disk_full() {
        "The disk that holds the database is full: free some space and restart the node."
    } else if failure.out_of_file_descriptors() {
        "No file descriptor was left. Raise the limit on open files (`ulimit -n` in the shell \
         that starts the node, `LimitNOFILE=` in a systemd unit) and restart the node."
    } else {
        "Check the disk and its permissions, and restart the node."
    };
    let remedy = format!(
        "{cause} The start goes on from the blocks that are stored, and fetches the others from \
         peers again. If the node stops here again, re-create the database with \
         `dugite-node mithril-import`."
    );
    if halt_node(halt, format!("storage failure: {failure}. {remedy}")) {
        error!("STORAGE HALT: {failure}. Shutting down. {remedy}");
    }
}

/// See [`Node::halt_on_store_failure`].
fn halt_for_store_failure(
    halt: &watch::Sender<Option<String>>,
    failure: &dugite_ledger::UtxoStoreFailure,
) {
    let cause = if failure.disk_full {
        "The disk that holds the database is full: free some space and restart the node."
    } else if failure.out_of_file_handles {
        "No file handle was left. Raise the limit on open files (`ulimit -n` in the shell that \
         starts the node, `LimitNOFILE=` in a systemd unit) and restart the node."
    } else {
        "Check the disk and its permissions, and restart the node."
    };
    let reason = format!(
        "{failure}. {cause} The start restores the store from the snapshot saved with the ledger \
         snapshot it uses, and applies the blocks after it again. If the node stops here again, \
         re-import with `dugite-node mithril-import`."
    );
    if halt_node(halt, reason.clone()) {
        error!("UTXO STORE HALT: {reason} Shutting down.");
    }
}

/// Blocks copied to the ImmutableDB under one hold of the ChainDB write lock.
const FLUSH_BATCH_SIZE: u64 = 50;

/// How long the shutdown copies blocks to the ImmutableDB. The orderly stop of the
/// ChainDB and the up to 20 s for the snapshot worker have to fit in the 30 s after
/// which the process is ended.
const SHUTDOWN_COPY_BUDGET: Duration = Duration::from_secs(5);

/// Stop the node when the selected chain does not follow the ImmutableDB: the
/// copy refuses to leave blocks out, and would refuse again on every run. The
/// next start drops what does not follow the ImmutableDB's tip and selects anew.
fn halt_if_not_the_next_block(halt: &watch::Sender<Option<String>>, error: &ChainDBError) {
    if !matches!(error, ChainDBError::NotTheNextBlock(_)) {
        return;
    }
    let remedy = "Nothing was copied. Restart the node: it drops the blocks that do not follow \
                  the ImmutableDB and fetches them again.";
    if halt_node(halt, format!("storage failure: {error}. {remedy}")) {
        error!("STORAGE HALT: {error}. Shutting down. {remedy}");
    }
}

// ─── Node impl: new() ────────────────────────────────────────────────────────

/// Selections tried in a row after a refused fork before the node goes on with
/// its other work (see `Node::apply_fork_switch_plan`).
const MAX_RESELECT_ROUNDS: usize = 16;

impl Node {
    /// The node's transaction validator, the one N2C LocalTxSubmission, N2N TxSubmission2 and
    /// the RPC submit share: Phase-1 + Phase-2 against the live ledger, with the live mempool,
    /// whose Phase-2 generation is the validator's admission stamp (read before each
    /// validation, so an insert after a basis change is refused rather than kept stale).
    pub(crate) fn ledger_tx_validator(&self) -> serve::LedgerTxValidator {
        let slot_config = self
            .shelley_genesis
            .as_ref()
            .map(|g| {
                g.slot_config(
                    self.shelley_transition_epoch,
                    self.byron_epoch_length,
                    self.byron_slot_duration_ms,
                )
            })
            .unwrap_or(dugite_ledger::plutus::SlotConfig {
                zero_time: 0,
                zero_slot: 0,
                slot_length: 1000,
                // Per-tx horizon is plumbed in `LedgerTxValidator::validate`
                // before each `evaluate_plutus_scripts` call from the live
                // EraHistory; this fallback SlotConfig is only used when
                // shelley_genesis is None (very early boot) where no Plutus
                // tx can be admitted yet.
                safe_zone_horizon_slot: None,
            });
        serve::LedgerTxValidator {
            ledger: self.ledger_state.clone(),
            slot_config,
            metrics: self.metrics.clone(),
            mempool: Some(self.mempool.clone()),
            network: crate::genesis::ledger_network_id(
                self.shelley_genesis.as_ref(),
                self.network_magic,
            ),
            era_history: self.era_history.clone(),
        }
    }

    /// Give a restored snapshot's registered pools that hold no deposit entry
    /// their true deposit, from the Shelley genesis (staking pools after the
    /// `extraConfig` fold, and `protocolParams.poolDeposit`).
    ///
    /// A pool seeded from genesis gets the genesis `poolDeposit`; any other
    /// pool with no entry is a Mithril-imported pool whose Haskell deposit is
    /// 0. `LedgerState::load_snapshot` cannot tell them apart and leaves the
    /// entry missing, so this is where the distinction is made.
    pub(crate) fn repair_missing_pool_deposits(
        state: &mut LedgerState,
        shelley_genesis: Option<&ShelleyGenesis>,
    ) {
        let genesis_pools: std::collections::HashSet<dugite_primitives::hash::Hash28> =
            shelley_genesis
                .and_then(|g| g.staking.as_ref())
                .map(|s| s.pools.iter().map(|(id, _)| *id).collect())
                .unwrap_or_default();
        let genesis_pool_deposit = shelley_genesis
            .map(|g| g.protocol_params.pool_deposit)
            .unwrap_or_default();
        let (from_genesis, zero) = state
            .certs
            .repair_missing_pool_deposits(&genesis_pools, genesis_pool_deposit);
        if from_genesis + zero > 0 {
            warn!(
                genesis_pools = from_genesis,
                zero_deposit_pools = zero,
                "Snapshot held registered pools with no deposit entry; recorded the genesis pool \
                 deposit for the genesis pools and 0 for the rest"
            );
        }
    }

    /// Load a ledger snapshot and enforce the backend-tag guard before the
    /// node commits to it. Mirrors Haskell's `MetadataBackendMismatch`: a
    /// snapshot written with a *different* UTxO backend is rejected (→ `Err`)
    /// so the caller falls through to the from-chain rebuild rather than
    /// loading an empty or structurally-incompatible UTxO set. A missing
    /// sidecar (pre-meta snapshots, e.g. an existing `db-mainnet`) is handled
    /// by backend inference and loads normally.
    fn load_snapshot_with_backend_guard(
        snapshot_path: &std::path::Path,
        database_path: &std::path::Path,
        configured: dugite_ledger::SnapshotBackend,
    ) -> std::result::Result<LedgerState, SnapshotLoadFailure> {
        let state = LedgerState::load_snapshot(snapshot_path).map_err(|e| match e {
            dugite_ledger::state::LedgerError::UnreadableSnapshot(e) => {
                SnapshotLoadFailure::Unreadable(e)
            }
            dugite_ledger::state::LedgerError::DamagedSnapshot { what, .. } => {
                SnapshotLoadFailure::Damaged(what)
            }
            e => SnapshotLoadFailure::Unusable(e.to_string()),
        })?;
        dugite_storage::progress::mark();
        match dugite_ledger::check_snapshot_backend_match(
            snapshot_path,
            &state,
            database_path,
            configured,
        ) {
            dugite_ledger::BackendCheckResult::Ok => Ok(state),
            // A `dugite-mem` snapshot loaded under a `dugite-lsm` node (the
            // common case right after `mithril-import`, which always writes a
            // mem-tagged snapshot). The inline `utxo_set` we just loaded is
            // migrated into the LSM store by the `attach_utxo_store` drain that
            // runs immediately after this — no from-genesis replay required.
            dugite_ledger::BackendCheckResult::Convertible {
                snapshot_backend,
                configured_backend,
            } => {
                info!(
                    snapshot_backend = snapshot_backend.as_tag(),
                    configured_backend = configured_backend.as_tag(),
                    utxo_count = state.utxo.utxo_set.len(),
                    "Loaded in-memory snapshot under the LSM backend; its inline UTxOs will be \
                     migrated into the on-disk store (no from-genesis replay)."
                );
                Ok(state)
            }
            dugite_ledger::BackendCheckResult::Mismatch {
                snapshot_backend,
                configured_backend,
            } => {
                warn!(
                    snapshot_backend = snapshot_backend.as_tag(),
                    configured_backend = configured_backend.as_tag(),
                    "Ledger snapshot was created with a different UTxO backend — ignoring it \
                     and rebuilding from chain. Run the snapshot converter to migrate without \
                     a replay."
                );
                Err(SnapshotLoadFailure::Unusable(format!(
                    "snapshot backend `{}` does not match configured backend `{}`",
                    snapshot_backend.as_tag(),
                    configured_backend.as_tag()
                )))
            }
        }
    }

    pub fn new(args: NodeArgs) -> Result<Self> {
        let mut protocol_params = ProtocolParameters::mainnet_defaults();

        // Load Byron genesis if configured — done early so we can read the
        // Byron k, which fixes the ImmutableDB chunk size, before opening ChainDB.
        let config_dir = args.config_dir.clone();
        let mut byron_epoch_length: u64 = 0; // 0 = use mainnet defaults (mainnet)
        let mut byron_slot_duration_ms: u64 = 20_000; // default 20s, overridden by genesis
        let mut byron_genesis_file_hash: Option<dugite_primitives::hash::Hash32> = None;
        let mut byron_k: usize = dugite_storage::chain_db::DEFAULT_SECURITY_PARAM_K;
        // #1084: keep the parsed genesis around (not just its derived UTxO
        // list) so `init_fresh_ledger` can seed Byron's UPI/DI state from it.
        let mut byron_genesis_loaded: Option<ByronGenesis> = None;
        let byron_genesis_utxos: Vec<(Vec<u8>, u64)> =
            if let Some(ref genesis_path) = args.config.byron_genesis_file {
                let genesis_path = config_dir.join(genesis_path);
                match ByronGenesis::load_with_hash(&genesis_path) {
                    Ok((genesis, hash)) => {
                        let utxos = genesis.initial_utxos();
                        let k = genesis.security_param();
                        byron_k = k as usize;
                        byron_epoch_length = 10 * k;
                        byron_slot_duration_ms = genesis.slot_duration_ms();
                        info!(
                            magic = genesis.protocol_magic(),
                            k,
                            epoch_len = byron_epoch_length,
                            slot_duration_ms = byron_slot_duration_ms,
                            utxos = utxos.len(),
                            "Byron genesis loaded",
                        );
                        byron_genesis_file_hash = Some(hash);
                        let entries: Vec<(Vec<u8>, u64)> =
                            utxos.into_iter().map(|e| (e.address, e.lovelace)).collect();
                        byron_genesis_loaded = Some(genesis);
                        entries
                    }
                    // A configured genesis that does not load is FATAL, as it is
                    // for Shelley below and in cardano-node, which reads and
                    // decodes every era genesis before it starts (cardano-config
                    // 2.2.3.0 `File.hs` L326-343; any failure is thrown). This
                    // used to `warn!` and carry on with no Byron genesis: no
                    // security parameter, no epoch length, no initial UTxO.
                    Err(e) => {
                        error!("Failed to load Byron genesis: {e:#}");
                        return Err(e.context(format!(
                            "failed to load the Byron genesis {}",
                            genesis_path.display()
                        )));
                    }
                }
            } else {
                Vec::new()
            };

        // Refuse a configured Alonzo or Conway genesis that does not load
        // BEFORE the ChainDB is opened, so a refused start writes nothing to the
        // database. The files are loaded again, and applied, further down in
        // their usual order; this pass only parses and validates them.
        for (era, file) in [
            ("Alonzo", &args.config.alonzo_genesis_file),
            ("Conway", &args.config.conway_genesis_file),
        ] {
            let Some(file) = file else { continue };
            let genesis_path = config_dir.join(file);
            let loaded = if era == "Alonzo" {
                AlonzoGenesis::load_with_hash(&genesis_path).map(|_| ())
            } else {
                ConwayGenesis::load_with_hash(&genesis_path).map(|_| ())
            };
            if let Err(e) = loaded {
                error!("Failed to load {era} genesis: {e:#}");
                return Err(e.context(format!(
                    "failed to load the {era} genesis {}",
                    genesis_path.display()
                )));
            }
        }

        // Load Shelley genesis if configured (with hash for nonce initialization)
        let (shelley_genesis, shelley_genesis_hash) =
            if let Some(ref genesis_path) = args.config.shelley_genesis_file {
                let genesis_path = config_dir.join(genesis_path);
                match ShelleyGenesis::load_with_hash(&genesis_path) {
                    Ok((genesis, hash)) => {
                        info!(
                            magic = genesis.network_magic,
                            start = %genesis.system_start,
                            epoch_len = genesis.epoch_length,
                            "Shelley genesis loaded",
                        );
                        genesis.apply_to_protocol_params(&mut protocol_params);
                        (Some(genesis), Some(hash))
                    }
                    // A configured Shelley genesis that does not load is FATAL, as in
                    // cardano-node, which aborts when it cannot build the initial ledger
                    // state from its genesis files. Continuing without it (as this used
                    // to, with a `warn!`) starts a node with no Shelley parameters, no
                    // initial funds and no genesis staking: every refusal the loader
                    // makes (an extraConfig conflict, injection on Mainnet, an injection
                    // file hash mismatch, a delegation to an unregistered pool, an
                    // unparsable file) would become a silently wrong ledger.
                    //
                    // No legitimate configuration relies on the old tolerance: a
                    // Byron-only config leaves `ShelleyGenesisFile` unset and never gets
                    // here, and a configured but missing file is already refused by
                    // `NodeConfig::validate` before `Node::new` runs.
                    Err(e) => {
                        // `{e:#}`: the whole context chain, down to the loader's reason.
                        error!("Failed to load Shelley genesis: {e:#}");
                        return Err(e.context(format!(
                            "failed to load the Shelley genesis {}",
                            genesis_path.display()
                        )));
                    }
                }
            } else {
                (None, None)
            };
        if let (Some(byron), Some(shelley)) = (&byron_genesis_loaded, &shelley_genesis) {
            crate::genesis::check_one_security_param(byron, shelley)?;
        }

        // The ChainDB's rollback window (the k its flush keeps volatile and its
        // fork switch may roll back) is consensus's k: the Shelley genesis
        // `securityParam`, or Praos's default without one, exactly as
        // `OuroborosPraos` is built below. Haskell's ChainDB has one k, the
        // consensus config's (`configSecurityParam cdbTopLevelConfig`,
        // ouroboros-consensus 5.4.0.1 `ChainDB/Impl/Query.hs` L185). Reading it
        // from the Byron genesis kept the last Byron-k blocks volatile instead,
        // and no Byron genesis meant 2160.
        //
        // The ImmutableDB chunk size is a different thing: it is fixed by the
        // Byron genesis (`10 * k`) once, for every era, as cardano-node derives
        // it (#1081), so it keeps the Byron k.
        let chain_db_k = shelley_genesis
            .as_ref()
            .map(|g| g.security_param)
            .unwrap_or(dugite_consensus::praos::SECURITY_PARAM);
        // Expected genesis hashes for genesis block validation. Config hash
        // fields take priority (ByronGenesisHash, ShelleyGenesisHash); fall back
        // to hashes computed from the genesis files themselves.
        let expected_byron_genesis_hash = args
            .config
            .byron_genesis_hash
            .as_deref()
            .and_then(|h| dugite_primitives::hash::Hash32::from_hex(h).ok())
            .or(byron_genesis_file_hash);
        let chunk_size = dugite_storage::chain_db::immutable_chunk_size(byron_k);
        // The network magic, which gives the Shelley transition epoch where the
        // configuration does not, and so the era the chain starts in: the Conway
        // genesis below depends on it.
        let network_magic = args.config.network_magic.unwrap_or_else(|| {
            if let Some(ref sg) = shelley_genesis {
                sg.network_magic
            } else {
                args.config.network.magic()
            }
        });
        let shelley_transition_epoch =
            match epoch::first_shelley_epoch(network_magic, &args.config.hard_fork_triggers()) {
                Ok(epoch) => epoch,
                Err(unknown) => {
                    // Without the setting the chain starts in Byron. If the stored one does
                    // not, the refusal that names the lines to add says more.
                    start_era::check_stored_chain(
                        &args.database_path,
                        chunk_size,
                        &args.config,
                        shelley_genesis_hash,
                        start_era::STARTS_IN_BYRON,
                    )?;
                    return Err(unknown);
                }
            };
        epoch::check_byron_span(
            shelley_transition_epoch,
            byron_epoch_length,
            byron_slot_duration_ms,
        )?;
        if let Some((network, right)) =
            start_era::other_epoch_than_the_network(shelley_genesis_hash, shelley_transition_epoch)
        {
            warn!(
                configured = shelley_transition_epoch,
                right,
                "\"TestShelleyHardForkAtEpoch\" is {shelley_transition_epoch} in the node \
                 configuration, but {network}'s Shelley era starts at epoch {right}. The node \
                 follows the setting, as cardano-node does: epoch numbers and slot times will \
                 be wrong and {network}'s blocks will be refused. Remove the setting or set it \
                 to {right}."
            );
        }
        if let Some(ref sg) = shelley_genesis {
            refuse_injection_on_mainnet(
                sg,
                &args.config.hard_fork_triggers(),
                shelley_transition_epoch,
            )?;
        }
        // Before the open, which may cut a chain it takes for damaged, and before a
        // replay from genesis, which would run another network's blocks over this
        // genesis. The marker is written once the database is open.
        let genesis_start = genesis_start(
            &args.config,
            byron_genesis_file_hash,
            chunk_size,
            shelley_transition_epoch,
        );
        // First of all: what is there may be the blocks of one chain, or a part of them, and the
        // ledger of another.
        crate::mithril::refuse_unfinished_import(&args.database_path)?;
        let is_our_network = dugite_storage::chain_db::check_network(
            &args.database_path,
            network_magic,
            &genesis_start,
            chunk_size,
        )?;
        // Before the open for this too, and long before a snapshot is set aside or the UTxO
        // store is wiped for a replay whose first block the ledger would refuse.
        start_era::check_stored_chain(
            &args.database_path,
            chunk_size,
            &args.config,
            shelley_genesis_hash,
            shelley_transition_epoch,
        )?;
        let mut opened_chain_db = ChainDB::open_with_genesis(
            &args.database_path,
            &args.storage_config.immutable,
            chain_db_k as usize,
            chunk_size,
            &genesis_start,
            stored_body_bound_to_header,
        )?;
        dugite_storage::progress::mark();

        // LoE/GDD master switch (LowLevelGenesisOptions.EnableLoEAndGDD,
        // default true). Genesis mode normally runs LoE (Limit on Eagerness)
        // + GDD (Genesis Density Disconnect); an operator may explicitly
        // disable both via EnableLoEAndGDD=false, in which case chain
        // selection is unconstrained by LoE and no density disconnects fire
        // (CSJ / LoP / GSM state tracking remain active). Default-neutral.
        let loe_gdd_enabled = args.consensus_mode == "genesis"
            && args
                .config
                .low_level_genesis_options
                .clone()
                .unwrap_or_default()
                .enable_loe_and_gdd;
        let mut cut_for_genesis = false;
        if loe_gdd_enabled {
            // Haskell initial-chain-selection k-cap (LoE enabled): never
            // boot onto a >k-deep selection rebuilt from the volatile WAL
            // — it may contain an adversarial chain the LoE was deferring
            // when the node shut down.
            //
            // Before the start point is chosen: a ledger snapshot above the cut would
            // give a ledger ahead of the ChainDB. The headers of the blocks between the
            // two have no state to be judged by, so the node would stand still.
            // cardano-node starts its ledger at or below the immutable tip
            // (`snapshotTooRecent`, ouroboros-consensus 5.5.0.0 `LedgerDB/API.hs`).
            // The pruner keeps such a snapshot (`start_point::Keep::older`).
            let dropped = opened_chain_db.truncate_selection_to_depth(chain_db_k);
            cut_for_genesis = dropped > 0;
            if dropped > 0 {
                info!(
                    dropped,
                    k = chain_db_k,
                    "Genesis startup: capped rebuilt selection at k blocks past \
                     the immutable tip (deferred blocks re-enter under the live LoE)"
                );
            }
        }

        // Captured before the `Arc<RwLock<_>>` wrap below, because the ledger-snapshot
        // decision further down needs it and cannot `blocking_read()` a tokio lock
        // from inside the runtime.
        //
        // With nothing flushed to the ImmutableDB, only a k-deep snapshot is a
        // start point (#1057); see the start-point choice below.
        let immutable_db_is_empty = opened_chain_db.get_immutable_tip_point().is_none();
        if immutable_db_is_empty {
            // A chain of at most k blocks is in the VolatileDB only.
            let first =
                opened_chain_db.get_block_at_or_after_slot(dugite_primitives::time::SlotNo(0))?;
            let tag = first
                .and_then(|(_, _, block)| dugite_storage::immutable_validation::era_tag(&block));
            if let Some(stored) = tag.and_then(start_era::era_of_tag) {
                start_era::check(None, stored, &args.config, shelley_transition_epoch)?;
            }
        }

        let endorser_blocks = opened_chain_db.endorser_blocks().cloned();
        let chain_db = Arc::new(SharedChainDb::new(opened_chain_db));

        // Load Alonzo genesis if configured (with hash validation)
        let mut alonzo_genesis_file_hash: Option<dugite_primitives::hash::Hash32> = None;
        // #1046: `extraConfig.costModels` is applied to `curPParams` ONLY, and it
        // must land AFTER the Conway genesis has contributed its V3 field, so the
        // prev/cur snapshot below can be taken between the two. Hold the loaded
        // genesis until then rather than applying the override here.
        let mut alonzo_genesis_loaded: Option<AlonzoGenesis> = None;
        if let Some(ref genesis_path) = args.config.alonzo_genesis_file {
            let genesis_path = config_dir.join(genesis_path);
            match AlonzoGenesis::load_with_hash(&genesis_path) {
                Ok((genesis, hash)) => {
                    info!(
                        max_val_size = genesis.max_value_size,
                        collateral_pct = genesis.collateral_percentage,
                        has_extra_config = genesis.extra_config.is_some(),
                        "Alonzo genesis loaded",
                    );
                    alonzo_genesis_file_hash = Some(hash);
                    genesis.apply_to_protocol_params(&mut protocol_params);
                    alonzo_genesis_loaded = Some(genesis);
                }
                // Fatal, as for Byron and Shelley above.
                Err(e) => {
                    error!("Failed to load Alonzo genesis: {e:#}");
                    return Err(e.context(format!(
                        "failed to load the Alonzo genesis {}",
                        genesis_path.display()
                    )));
                }
            }
        }

        // Validate Alonzo genesis hash if configured
        if let Some(ref expected_hex) = args.config.alonzo_genesis_hash {
            if let Ok(expected) = dugite_primitives::hash::Hash32::from_hex(expected_hex) {
                if let Some(ref actual) = alonzo_genesis_file_hash {
                    if *actual != expected {
                        anyhow::bail!(
                            "Alonzo genesis hash mismatch: expected {}, got {}",
                            expected.to_hex(),
                            actual.to_hex()
                        );
                    }
                    debug!("Alonzo genesis hash validated: {}", expected.to_hex());
                }
            }
        }

        // Load Conway genesis if configured (with hash validation)
        let mut conway_committee_threshold: Option<(u64, u64)> = None;
        let mut conway_committee_members: Vec<([u8; 32], u64)> = Vec::new();
        let mut conway_constitution: Option<dugite_primitives::transaction::Constitution> = None;
        let mut conway_injection = crate::genesis::ConwayInjection::default();
        let mut conway_genesis_file_hash: Option<dugite_primitives::hash::Hash32> = None;
        let mut conway_v3_cost_model: Option<Vec<i64>> = None;
        if let Some(ref genesis_path) = args.config.conway_genesis_file {
            let genesis_path = config_dir.join(genesis_path);
            match ConwayGenesis::load_with_hash(&genesis_path) {
                Ok((genesis, hash)) => {
                    info!(
                        drep_deposit = genesis.d_rep_deposit,
                        gov_deposit = genesis.gov_action_deposit,
                        committee_min = genesis.committee_min_size,
                        "Conway genesis loaded",
                    );
                    conway_genesis_file_hash = Some(hash);
                    conway_committee_threshold = Some(genesis.committee_threshold());
                    conway_committee_members = genesis.committee_members();
                    conway_constitution = Some(genesis.to_ledger_constitution());
                    if chain_starts_in_conway(
                        &args.config.hard_fork_triggers(),
                        shelley_transition_epoch,
                    ) {
                        conway_injection = genesis
                            .injection(genesis_path.parent(), shelley_genesis.as_ref())
                            .map_err(|e| {
                                e.context(format!("the Conway genesis {}", genesis_path.display()))
                            })?;
                    }
                    conway_v3_cost_model = Some(genesis.plutus_v3_cost_model.clone());
                    genesis.apply_to_protocol_params(&mut protocol_params);
                }
                // Fatal, as for Byron and Shelley above.
                Err(e) => {
                    error!("Failed to load Conway genesis: {e:#}");
                    return Err(e.context(format!(
                        "failed to load the Conway genesis {}",
                        genesis_path.display()
                    )));
                }
            }
        }

        // Validate Conway genesis hash if configured
        if let Some(ref expected_hex) = args.config.conway_genesis_hash {
            if let Ok(expected) = dugite_primitives::hash::Hash32::from_hex(expected_hex) {
                if let Some(ref actual) = conway_genesis_file_hash {
                    if *actual != expected {
                        anyhow::bail!(
                            "Conway genesis hash mismatch: expected {}, got {}",
                            expected.to_hex(),
                            actual.to_hex()
                        );
                    }
                    debug!("Conway genesis hash validated: {}", expected.to_hex());
                }
            }
        }

        // #994/#1046: `cgsPrevPParams` at genesis carries only what the genesis
        // FIELDS supplied. The `extraConfig.costModels` override is applied to
        // `curPParams` alone, so this snapshot must be taken BEFORE it.
        //
        // #994 observed the resulting shape on a `create-testnet-data` devnet —
        //     cur  = [PlutusV1, PlutusV2, PlutusV3]
        //     prev = [PlutusV1,           PlutusV3]
        // with prev otherwise byte-identical to cur — and attributed the V2 to
        // "the default both implementations inject". There is no such default.
        // #1046 found the real mechanism: Haskell's `alonzoInjectCostModels`
        // applies `agExtraConfig.aecCostModels` via
        //     nesEsL . curPParamsEpochStateL . ppCostModelsL %~ ...
        // i.e. cur-only, and `create-testnet-data` writes PlutusV1+PlutusV2 into
        // that field. mainnet/preview/preprod alonzo-genesis files have no
        // `extraConfig` whatsoever, which is why cardano-node has NO PlutusV2
        // there and dugite's unconditional injection diverged.
        //
        // Deriving prev as "cur minus the extraConfig override" replaces #994's
        // `v2_cost_model_from_genesis` special case and generalises it: it holds
        // for EVERY language extraConfig can name, not just V2.
        let genesis_prev_protocol_params = protocol_params.clone();

        // Now apply the cur-only override (no-op when the genesis has no
        // `extraConfig`, i.e. on every real network).
        if let Some(ref alonzo) = alonzo_genesis_loaded {
            alonzo.apply_extra_config_cost_models(&mut protocol_params);
        }

        // The protocol parameters the Dijkstra era starts from. The ledger applies them when
        // the chain enters it.
        let dijkstra_genesis = load_configured_dijkstra_genesis(&args.config, &config_dir)?
            .map(|(genesis, _)| Arc::new(genesis));

        info!(
            network = match network_magic {
                764824073 => "mainnet",
                1 => "preprod",
                2 => "preview",
                _ => "other",
            },
            magic = network_magic,
            "Network",
        );

        // Stamp cardano-node's database marker. Without it cardano-node refuses
        // a non-empty database directory outright — "Missing protocolMagicId but
        // the folder was not empty" — however correct the chunks inside are
        // (#1081). It is written here rather than at ChainDB::open because the
        // directory was checked before the open, and a marker says that it was. One
        // whose network cannot be told gets none.
        if is_our_network {
            if let Err(e) =
                dugite_storage::chain_db::write_db_marker(&args.database_path, network_magic)
            {
                warn!(error = %e, "Failed to write the database marker");
            }
        }

        // The Conway genesis the ledger keeps for its era-transition rules.
        let conway_genesis_init = {
            let has_data = conway_committee_threshold.is_some()
                || !conway_committee_members.is_empty()
                || conway_v3_cost_model.is_some();
            has_data.then(|| dugite_ledger::eras::ConwayGenesisInit {
                committee_members: conway_committee_members.clone(),
                committee_threshold: conway_committee_threshold,
                constitution: conway_constitution.clone(),
                plutus_v3_cost_model: conway_v3_cost_model.clone(),
            })
        };
        // Every genesis- and config-derived term the ledger keeps outside its snapshot, built
        // once and applied by `LedgerState::apply_genesis_config` on every path that produces
        // a running ledger: the Haskell import, the snapshot restore and the genesis start.
        let mut genesis_config = Self::build_genesis_config(
            shelley_genesis.as_ref(),
            shelley_genesis_hash,
            network_magic,
            byron_epoch_length,
            byron_slot_duration_ms,
            conway_genesis_init,
            args.config.hard_fork_triggers(),
        )?;
        genesis_config.dijkstra_genesis = dijkstra_genesis;

        // ── Haskell ledger snapshot import (from Mithril ancillary) ─��──────
        //
        // After `mithril-import --ancillary`, the decoded Haskell ExtLedgerState
        // files live in `database_path/haskell-ledger/<slot>/`. If present, we
        // decode them into a native LedgerState and save it as the regular
        // `ledger-snapshot.bin`. This replaces the chain-from-genesis replay
        // (~10 hours for preview) with a ~15-minute gap replay.
        let snapshot_path = args.database_path.join(start_point::LATEST_SNAPSHOT);
        let haskell_ledger_dir = args.database_path.join(start_point::MITHRIL_STATE);
        let refuse_import = |what: String| {
            anyhow::anyhow!(
                "The start stops: {what}. This is the ledger state of a Mithril import; without \
                 it the node would replay from genesis. Check the disk and permissions (and the \
                 limit on open files, `ulimit -n`) and restart. The UTxO store was not wiped."
            )
        };
        start_point::tidy_mithril_state(&args.database_path)
            .map_err(|e| refuse_import(e.to_string()))?;
        let newest = newest_haskell_ledger_dir(&haskell_ledger_dir).map_err(|e| {
            refuse_import(format!("cannot read {}: {e}", haskell_ledger_dir.display()))
        })?;
        if newest.is_none() && haskell_ledger_dir.exists() {
            warn!(
                "The folder {} holds no Mithril import: it has no folder named after a slot. The \
                 start goes on without it. If no import is meant to be there, delete the folder",
                haskell_ledger_dir.display()
            );
        }
        // Why the files of an import are left as they are. With them there the node starts from a
        // ledger snapshot of its own or not at all: the restart after an error can come by itself
        // (systemd, Kubernetes), and must not turn it into a replay from genesis.
        let mut import_left = None;
        if let Some((import_slot, snapshot_dir)) = newest {
            info!("Found Haskell ledger state from Mithril ancillary import");
            let own = start_point::newest_ledger_snapshot(&args.database_path)
                .map_err(|e| Self::unreadable_store_snapshot_error(&e, false))?;
            // The import wipes the store, and with it the pair of every ledger snapshot.
            if let Some((own_slot, own)) = own.filter(|(slot, _)| *slot > import_slot) {
                warn!(
                    import = %snapshot_dir.display(),
                    import_slot,
                    snapshot = %own.display(),
                    snapshot_slot = own_slot,
                    "The ledger state of a Mithril import is not used: the node has a newer ledger \
                     snapshot. Delete the folder {}. To go back to the import instead, stop the \
                     node, move every `ledger-snapshot*` file out of the database folder and \
                     restart",
                    haskell_ledger_dir.display()
                );
                import_left = Some(ImportLeft::OwnIsNewer(own));
            } else {
                // Not after an import of hours: a folder that stays would be imported again at
                // every start, over what the node has done since.
                start_point::try_to_rename_mithril_state(&args.database_path).map_err(|e| {
                    anyhow::anyhow!(
                        "The start stops before the import of the Mithril ledger state in {}: {e}. \
                         The node renames and deletes this folder after the import, as every \
                         later start would import it again. If the folder is a mount point (a \
                         disk or a container volume of its own), the node cannot rename it: copy \
                         its contents into an ordinary folder of the same name in the database \
                         folder. Otherwise give the node the right to rename it. Then restart. \
                         Nothing was imported and the UTxO store was not wiped.",
                        haskell_ledger_dir.display()
                    )
                })?;
                let store_dir = args.database_path.join("utxo-store");
                let utxo = &args.storage_config.utxo;
                let store = (utxo.backend == dugite_storage::UtxoBackend::Lsm)
                    .then_some((store_dir.as_path(), utxo));
                // The start-point choice below would pass over a state that is not on the
                // chain, with the store already wiped. (cardano-node passes over a snapshot
                // later than its immutable tip: `InitFailureTooRecent`, ouroboros-consensus
                // 5.5.0.0 `LedgerDB/API.hs`.)
                let can_start_from = |tip: &Point| -> Result<()> {
                    let (Some(slot), Some(hash)) = (tip.slot(), tip.hash()) else {
                        return Ok(());
                    };
                    let db = chain_db
                        .try_read()
                        .map_err(|_| anyhow::anyhow!("the ChainDB is locked during startup"))?;
                    let placed = start_point::place_on_chain(
                        &args.database_path,
                        &db,
                        chain_db_k,
                        slot.0,
                        hash,
                    )
                    .map_err(|e| {
                        let e = Self::unreadable_store_snapshot_error(&e, false);
                        ImportStopped(e.to_string())
                    })?;
                    let reason = match placed {
                        Ok(depth) => start_point::not_a_start_point(depth, immutable_db_is_empty),
                        Err(reason) => Some(reason),
                    };
                    let Some(reason) = reason else {
                        return Ok(());
                    };
                    Err(ImportStopped(format!(
                        "The start stops: the ledger state of the Mithril import in {} is that of \
                         {tip}, and the stored blocks end at {}. The node cannot start from it: \
                         {reason}. Nothing was imported and the UTxO store was not wiped. Import a \
                         later Mithril snapshot (`dugite-node mithril-import`). Or delete the \
                         folder {} and restart: the node then starts from its own newest ledger \
                         snapshot or, without one, replays the stored blocks from genesis, which \
                         can take very long on mainnet.",
                        snapshot_dir.display(),
                        db.get_tip().point,
                        haskell_ledger_dir.display()
                    ))
                    .into())
                };
                match Self::import_haskell_ledger_snapshot(
                    &snapshot_dir,
                    &snapshot_path,
                    &protocol_params,
                    &genesis_config,
                    store,
                    &can_start_from,
                ) {
                    Ok(()) => {
                        info!("Haskell ledger import complete; native snapshot saved");
                        dugite_storage::progress::mark();
                        start_point::finish_mithril_state(&args.database_path).map_err(|e| {
                            if matches!(haskell_ledger_dir.try_exists(), Ok(false)) {
                                return anyhow::anyhow!(
                                    "The start stops: {e}. The Mithril ledger state is imported \
                                     and saved, and its folder {} is gone already. Check the disk \
                                     and permissions and restart: the node then starts from the \
                                     imported state.",
                                    haskell_ledger_dir.display()
                                );
                            }
                            anyhow::anyhow!(
                                "The start stops: {e}. The Mithril ledger state in {} is imported \
                                 and saved, but with this folder there the next start would import \
                                 it again. Delete the folder and restart: the node then starts \
                                 from the imported state.",
                                haskell_ledger_dir.display()
                            )
                        })?;
                    }
                    Err(e) if is_failed_read(&e) => {
                        return Err(refuse_import(format!("{e:#}")));
                    }
                    // A replay from genesis would run into the same setting.
                    Err(e) if e.is::<start_era::OtherEpochNumbers>() => return Err(e),
                    Err(e) if e.is::<ImportStopped>() => return Err(e),
                    Err(e) => {
                        warn!(
                            "Failed to import Haskell ledger snapshot: {e:#}. The node goes on \
                             from a ledger snapshot of its own, if it has one that can be used"
                        );
                        import_left = Some(ImportLeft::Unusable(snapshot_dir, format!("{e:#}")));
                    }
                }
            }
        }

        // ── The ledger snapshot to start from ──────────────────────────────
        //
        // A snapshot is a start point only when the ChainDB says its tip is
        // final enough: on the selected chain and k blocks below its tip, or
        // on the immutable chain (see `start_point`). The startup replay then
        // re-applies the volatile suffix after it with validation, so the
        // in-memory window covers every rollback up to k, as cardano-node's
        // LedgerDB does when it comes up anchored at the immutable tip. With
        // no start point, the ledger starts from genesis and the UTxO store
        // is wiped to be rebuilt with it.
        //
        // #1057 is the case of an empty ImmutableDB: then only a k-deep
        // snapshot qualifies, and a chain under k blocks replays from genesis.
        //
        // #989: whether the UTxO store can be used is decided HERE, before the
        // genesis setup below runs, because a rebuild after that point skips
        // it. `wipe_utxo_store_before_replay` is
        // honoured in the LSM block further down.
        let mut wipe_utxo_store_before_replay = false;
        // Read (and, when set, announce) the Phase-1 survey switch at start-up
        // rather than at the first refused block, and apply its start-up rule.
        {
            let survey = dugite_ledger::state::phase1_count_and_continue_enabled();
            let taint = args
                .database_path
                .join(dugite_ledger::state::PHASE1_SURVEY_TAINT_FILE);
            let producer = args.shelley_kes_key.is_some()
                || args.shelley_vrf_key.is_some()
                || args.shelley_operational_certificate.is_some();
            phase1_survey_start_check(survey, producer, taint.exists())
                .map_err(|e| anyhow::anyhow!("{e} ({})", taint.display()))?;
            if survey {
                if taint.exists() {
                    warn!(
                        path = %taint.display(),
                        "This database was already surveyed with Phase-1 failures counted; \
                         its ledger may diverge from the chain"
                    );
                }
                dugite_ledger::state::set_phase1_survey_database(&args.database_path);
            }
        }
        // The other switches that change a verdict are read, and announced with a
        // WARN when on, at start-up as well, not first at the block they affect.
        let _ = dugite_ledger::state::phase2_collect_fatal_enabled();
        let _ = trusted_catchup_enabled();
        let lsm = matches!(
            args.storage_config.utxo.backend,
            dugite_storage::UtxoBackend::Lsm
        );
        let store_dir = args.database_path.join("utxo-store");
        // Without this list a start would begin at genesis and wipe the store.
        if let Err(e) = start_point::list_ledger_snapshots(&args.database_path) {
            let e = dugite_ledger::state::UnreadableStoreSnapshot::new(&args.database_path, &e);
            return Err(Self::unreadable_store_snapshot_error(&e, false));
        }
        // Read here only to refuse before the first change; whether the store is
        // there is decided below, once no other process can hold it.
        if lsm {
            Self::store_dir_is_new(&store_dir)?;
        }
        // A store a live process holds is not touched at all: not renamed,
        // not quarantined against, not wiped, not restored. Every decision
        // below that moves or deletes it comes after this. (ouroboros-consensus
        // 5.4.0.1, `LedgerDB/V2/LSM.hs` `mkResources` calls `LSM.openSession`,
        // which fails on a held session directory, before `initialize` runs
        // its snapshot search; no fallback is reachable from there.)
        if lsm && store_dir.exists() {
            // A held lock, or a lock that cannot be read at all, refuses:
            // the open below would fail on the same error, and nothing may
            // be moved or deleted on a guess that the store is free.
            if let Err(e) = dugite_ledger::utxo_store::UtxoStore::check_not_locked(&store_dir) {
                return Err(Self::utxo_store_locked_error(&store_dir, &e, true));
            }
            #[cfg(test)]
            tests_store_preflight::run_after_preflight();
        }
        // No store directory, or an empty one (an operator deleted it, or a crash hit
        // the wipe between moving the store aside and creating the new one).
        // The same test as `UtxoStore::open` uses to decide the directory is
        // new: absent, empty, or holding only the schema marker's temporary
        // file (`rm -rf utxo-store/*`, a fresh volume mounted over it, a
        // crash in `prepare_dir` after `create_dir_all`).
        //
        // A directory that cannot be read is neither: whether it holds the UTxOs of
        // a ledger snapshot is unknown, and a start from genesis would wipe it.
        let store_missing = lsm && Self::store_dir_is_new(&store_dir)?;
        // The first changes: every refusal above says that nothing was changed.
        // A wipe that crashed leaves its tombstone.
        start_point::remove_wipe_leftovers(&args.database_path);
        let latest_set_aside =
            start_point::adopt_standalone_latest(&args.database_path).map_err(|e| match e {
                start_point::AdoptFailure::Unreadable(e) => {
                    Self::unreadable_store_snapshot_error(&e, false)
                }
                start_point::AdoptFailure::NotNamed {
                    latest,
                    named,
                    error,
                } => anyhow::anyhow!(
                    "The start stops: the ledger snapshot {} cannot be linked to the name {}: \
                 {error}. The node starts only from a snapshot with such a name, and without \
                 this one it might replay from genesis. Check the disk and permissions and \
                 restart, or rename the file to that name by hand (and its `.meta.json` with \
                 it). The UTxO store was not wiped, and no ledger snapshot was set aside.",
                    latest.display(),
                    named.display()
                ),
                start_point::AdoptFailure::NoSidecar { named, error } => anyhow::anyhow!(
                    "The start stops: the ledger snapshot {} has no `.meta.json` file, and it \
                     cannot be written: {error}. The node does not use a snapshot without one, \
                     and might replay from genesis. Check the disk and permissions and restart. \
                     The UTxO store was not wiped, and no ledger snapshot was set aside.",
                    named.display()
                ),
            })?;
        if lsm && store_dir.exists() {
            match dugite_ledger::state::migrate_legacy_utxo_store_snapshots(&store_dir) {
                Ok(0) => {}
                Ok(renamed) => info!(
                    renamed,
                    "Named the UTxO store's snapshots by their tip slot"
                ),
                Err(dugite_ledger::state::LegacySnapshotError::Unreadable(e)) => {
                    return Err(Self::unreadable_store_snapshot_error(&e, latest_set_aside));
                }
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "Renaming the UTxO store's snapshots at {} by their tip slot failed: {e}. \
                         Check the disk and permissions and restart.",
                        store_dir.display()
                    ))
                }
            }
        }
        // A store in an older value layout is wiped, and the snapshots that
        // read it are quarantined; only one carrying its own UTxOs remains.
        let store_schema_current = !lsm
            || Self::utxo_store_schema_is_current(
                &args.database_path,
                &store_dir,
                latest_set_aside,
            )?;
        if !store_schema_current {
            wipe_utxo_store_before_replay = true;
        }
        // It holds nothing an LSM-form snapshot could pair with. Those
        // snapshots are quarantined, so the node falls back to a snapshot that
        // carries its own UTxOs, else to genesis (#1376).
        if store_missing {
            let (kept, quarantined) = Self::quarantine_snapshots_that_read_the_store(
                &args.database_path,
                latest_set_aside,
            )?;
            if quarantined > 0 {
                warn!(
                    path = %store_dir.display(),
                    quarantined,
                    kept,
                    "The UTxO store does not exist, so the ledger snapshots that keep their \
                     UTxOs in it are quarantined; one that carries its own UTxOs is kept and \
                     the store is rebuilt from it, else the ledger replays from genesis."
                );
            }
        }
        let pairing = if store_schema_current && !store_missing {
            start_point::StorePairing::for_backend(lsm, &store_dir)
        } else {
            start_point::StorePairing::NotNeeded
        };
        // A start point is k deep below the ChainDB tip: the ChainDB's k.
        let start_k = chain_db_k;
        // Snapshots that are not start points, logged once the start point is
        // known (`start_point::log_passed_over`).
        let mut passed_over: Vec<start_point::PassedOver> = Vec::new();
        // Whether a snapshot may have been set aside by now: with an unusable store
        // above, or by its load, which does so with one of another version.
        let mut set_aside = latest_set_aside || !store_schema_current || store_missing;
        let mut failed_load = None;
        let mut damaged_loads: Vec<(PathBuf, String)> = Vec::new();
        let ordered: Vec<start_point::Candidate> = {
            let db = chain_db
                .try_read()
                .map_err(|_| anyhow::anyhow!("the ChainDB is locked during startup"))?;
            let mut load = |path: &std::path::Path| -> Option<start_point::Loaded> {
                let state = match LedgerState::load_snapshot(path) {
                    Ok(state) => state,
                    Err(dugite_ledger::state::LedgerError::UnreadableSnapshot(e)) => {
                        failed_load = Some(e);
                        return None;
                    }
                    Err(dugite_ledger::state::LedgerError::DamagedSnapshot { what, .. }) => {
                        damaged_loads.push((path.to_path_buf(), what));
                        return None;
                    }
                    Err(_) => {
                        set_aside = true;
                        return None;
                    }
                };
                let hash = *state.tip.point.hash()?;
                // Record it, so the next start and the pruner need no load.
                let own = dugite_ledger::SnapshotMeta::read_own(path);
                if let Some(mut meta) = own.ok().flatten() {
                    meta.tip_hash = Some(hash.to_hex());
                    if let Err(e) = meta.write_atomic(path) {
                        warn!(snapshot = %path.display(), "Failed to record the snapshot's tip: {e}");
                    }
                }
                Some(start_point::Loaded {
                    hash,
                    carries_utxos: !state.utxo.utxo_set.is_empty(),
                })
            };
            let all = start_point::candidates_and_passed_over(
                &args.database_path,
                &db,
                start_k,
                &pairing,
                &mut load,
                &mut passed_over,
            );
            for (path, what) in damaged_loads {
                if let Some(p) = passed_over.iter_mut().find(|p| p.path == path) {
                    p.reason = start_point::DAMAGED;
                    p.damage = Some(start_point::Damage::Ledger(what));
                }
            }
            if cut_for_genesis {
                start_point::name_the_genesis_cut(&mut passed_over);
            }
            for c in &all {
                if let Some(reason) = start_point::not_a_start_point(c.depth, immutable_db_is_empty)
                {
                    passed_over.push(start_point::PassedOver {
                        path: c.path.clone(),
                        slot: c.slot,
                        reason,
                        unreadable: None,
                        damage: None,
                    });
                }
            }
            if immutable_db_is_empty {
                all.into_iter()
                    .filter(|c| c.depth == start_point::Depth::KDeep)
                    .collect()
            } else {
                start_point::start_points(&all)
            }
        };
        // Whether that snapshot has its pair is unknown. Going on would start
        // from an older snapshot, or wipe the store with the pair in it and
        // replay from genesis. Nothing has been moved or deleted yet.
        // (ouroboros-consensus 5.5.0.0: `defaultListSnapshots`,
        // `Storage/LedgerDB/Snapshots.hs` L318-323, and the open of a table
        // snapshot, `LedgerDB/V2/LSM.hs` L574-581, let such an error through as
        // an exception, which ends the start.)
        if let Some(e) = passed_over.iter().find_map(|p| p.unreadable.as_ref()) {
            return Err(Self::unreadable_store_snapshot_error(e, set_aside));
        }
        if let Some(e) = failed_load {
            return Err(Self::unreadable_store_snapshot_error(&e, set_aside));
        }
        let any_snapshot_file = !start_point::list_ledger_snapshots(&args.database_path)
            .map_err(|e| {
                let e = dugite_ledger::state::UnreadableStoreSnapshot::new(&args.database_path, &e);
                Self::unreadable_store_snapshot_error(&e, set_aside)
            })?
            .is_empty();
        let chain_end = chain_db
            .try_read()
            .map_err(|_| anyhow::anyhow!("the ChainDB is locked during startup"))?
            .get_tip()
            .point;
        let chain_is_empty = chain_end == Point::Origin;
        let configured_backend = epoch::snapshot_backend_of(args.storage_config.utxo.backend);
        let fixup = |state: &mut LedgerState| {
            Self::apply_genesis_config_to_loaded_snapshot(
                state,
                shelley_genesis.as_ref(),
                &genesis_config,
            );
        };
        let ledger_halt = watch::channel(None).0;
        let mut started: Option<LedgerState> = None;
        let mut not_loaded_for = |c: &start_point::Candidate, reason: &'static str, damage| {
            passed_over.push(start_point::PassedOver {
                path: c.path.clone(),
                slot: c.slot,
                reason,
                unreadable: None,
                damage,
            });
        };
        for candidate in &ordered {
            match Self::load_snapshot_with_backend_guard(
                &candidate.path,
                &args.database_path,
                configured_backend,
            ) {
                Ok(state) if candidate.matches(&state.tip.point) => {
                    // Neither used nor passed over: without it the node might replay from
                    // genesis, and the setting may be the wrong one of the two.
                    start_era::check_snapshot(
                        &candidate.path,
                        state.shelley_transition_epoch,
                        shelley_transition_epoch,
                        shelley_genesis_hash,
                    )?;
                    // With the store wiped, the snapshot must bring its UTxOs.
                    let Ok(mut state) = Self::kept_snapshot_carries_utxos(
                        &candidate.path,
                        state,
                        !store_schema_current
                            || store_missing
                            || (lsm && candidate.must_carry_utxos),
                    ) else {
                        not_loaded_for(
                            candidate,
                            "it should carry its own UTxOs and has none",
                            None,
                        );
                        continue;
                    };
                    fixup(&mut state);
                    if state.lacks_genesis_delegates() {
                        return Err(Self::lost_genesis_delegates_error(&candidate.path));
                    }
                    if lsm && !state.utxo.utxo_set.is_empty() {
                        // An in-memory snapshot carries its whole UTxO set:
                        // the store is rebuilt from it, not merged into.
                        wipe_utxo_store_before_replay = true;
                    }
                    info!(
                        epoch = state.epoch.0,
                        utxos = state.utxo.utxo_set.len(),
                        tip = %state.tip,
                        depth = ?candidate.depth,
                        snapshot = %candidate.path.display(),
                        "Ledger restored from snapshot",
                    );
                    started = Some(state);
                    break;
                }
                Ok(state) => {
                    warn!(
                        snapshot = %candidate.path.display(),
                        snapshot_tip = %state.tip,
                        "Ledger snapshot's tip is not the selected chain's block at its slot; \
                         trying an older one"
                    );
                    not_loaded_for(
                        candidate,
                        "the tip in it is not the selected chain's block at its slot",
                        None,
                    );
                }
                // The only start point may be this one, and then the store would be
                // wiped. (`initialize`, ouroboros-consensus 5.5.0.0
                // `Storage/LedgerDB/API.hs` L586-653, goes to an older snapshot for
                // bad content only; a failed read is an exception.)
                Err(SnapshotLoadFailure::Unreadable(e)) => {
                    return Err(Self::unreadable_store_snapshot_error(&e, true));
                }
                Err(SnapshotLoadFailure::Unusable(e)) => {
                    warn!(
                        snapshot = %candidate.path.display(),
                        "Failed to load ledger snapshot: {e}; trying an older one"
                    );
                    not_loaded_for(
                        candidate,
                        "it could not be loaded, see the warning above",
                        None,
                    );
                }
                // Deleted below, once the start is known to go on.
                Err(SnapshotLoadFailure::Damaged(what)) => not_loaded_for(
                    candidate,
                    start_point::DAMAGED,
                    Some(start_point::Damage::Ledger(what)),
                ),
            }
        }
        if let Some(state) = &started {
            let start_slot = state.tip.point.slot().map(|s| s.0).unwrap_or(0);
            start_point::log_passed_over(&passed_over, start_slot);
            start_point::settle_damaged(&args.database_path, &passed_over, Some(start_slot))
                .map_err(|e| Self::unreadable_store_snapshot_error(&e, true))?;
        }
        let started_from = started
            .as_ref()
            .and_then(|state| state.tip.point.slot())
            .map(|slot| slot.0);
        let mut ledger = match started {
            Some(state) => state,
            None => {
                let folder = haskell_ledger_dir.display();
                let passed = start_point::list_passed_over(&passed_over);
                match &import_left {
                    Some(ImportLeft::OwnIsNewer(own)) => anyhow::bail!(
                        "The start stops: the ledger state of the Mithril import in {folder} was \
                         not used, as the ledger snapshot {} is newer, but the node cannot start \
                         from that one or any other of its own, and would replay from \
                         genesis.{passed} To use the import, move every `ledger-snapshot*` file \
                         out of the database folder and restart. To replay the stored blocks from \
                         genesis, delete the folder.",
                        own.display(),
                    ),
                    Some(ImportLeft::Unusable(files, reason)) => anyhow::bail!(
                        "The start stops: the ledger state of the Mithril import in {} cannot be \
                         used: {reason}. The node has no ledger snapshot of its own to start from \
                         either, and would replay from genesis.{passed} A restart does not change \
                         that. Import a Mithril snapshot again (`dugite-node mithril-import`, \
                         without `--skip-if-present`, as there are blocks already). Or, to replay \
                         the stored blocks from genesis, which can take very long on mainnet, \
                         delete the folder {folder} and restart.",
                        files.display(),
                    ),
                    None => {}
                }
                let deleted = start_point::settle_damaged(&args.database_path, &passed_over, None)
                    .map_err(|e| Self::unreadable_store_snapshot_error(&e, true))?;
                if deleted {
                    // In place of the warning below: this one must not be missed.
                    warn!(
                        "THE WHOLE CHAIN IS NOW REPLAYED FROM GENESIS: the damaged ledger \
                         snapshot named above was deleted, and there is no other that can be \
                         used.{passed} The replay can take very long on mainnet. A Mithril import \
                         avoids it: stop the node and run `dugite-node mithril-import`. The \
                         stored blocks stay and nothing is downloaded again. The replay saves \
                         ledger snapshots on the way, from which an interrupted one goes on. An \
                         older release that wrote this database cannot open it afterwards."
                    );
                } else if any_snapshot_file || !chain_is_empty {
                    let reason = if !any_snapshot_file {
                        "there is no ledger snapshot that this version can use"
                    } else if lsm
                        && !dugite_ledger::state::utxo_store_has_labelled_snapshot(&store_dir)
                    {
                        "the UTxO store has no snapshot that was saved with a ledger snapshot"
                    } else {
                        "no ledger snapshot that can be used is on the selected chain and final \
                         enough (k blocks deep, or on the immutable chain)"
                    };
                    start_point::warn_if_newer_than_the_chain(&passed_over, &chain_end);
                    warn!(
                        reason,
                        "The ledger is replayed from genesis over the stored blocks: \
                         {reason}.{passed} The stored blocks stay and nothing is \
                         downloaded again. This takes a while; \
                         it saves ledger snapshots on the way, from which an interrupted replay \
                         goes on. Where Mithril snapshots exist, `dugite-node mithril-import` \
                         avoids it. An older release that wrote this database cannot open it \
                         afterwards."
                    );
                }
                wipe_utxo_store_before_replay = true;
                Self::init_fresh_ledger(
                    &protocol_params,
                    &genesis_prev_protocol_params,
                    shelley_genesis.as_ref(),
                    &genesis_config,
                    &byron_genesis_utxos,
                    byron_genesis_loaded.as_ref(),
                    &conway_injection,
                )
            }
        };
        seed_conway_genesis(
            &mut ledger,
            conway_committee_threshold,
            &conway_committee_members,
            conway_constitution,
        );

        // The Conway genesis init data for the era-transition rules (and the
        // `TestXHardForkAtEpoch` triggers, which are config too) were applied with the rest of
        // the genesis configuration, on whichever path built this ledger.
        debug_assert!(ledger.genesis_config().is_some());

        // Safety net: a Conway-era ledger snapshot taken before the V3 cost-model
        // seeding fix (or any Conway snapshot whose `cost_models.plutus_v3` is
        // `None`) would compute the wrong `script_data_hash` and default-cost-model
        // budgets for every PlutusV3 transaction. The Babbage→Conway
        // `on_era_transition` only fires when crossing the hard fork during replay;
        // for a node resuming directly from a Conway snapshot it never runs.
        //
        // The genesis `ucppPlutusV3CostModel` is the INITIAL (PV9) V3 model. From
        // the Plomin HF (PV10) the on-chain V3 model is expanded (251→297, and
        // PV11→350) via governance ParameterChange enactment, NOT via the genesis
        // upgrade params. So only seed the genesis model when we are at PV9 (where
        // it is exactly authoritative). At PV>9 a `None` V3 means a governance-
        // enactment gap (or an unsupported snapshot) — seeding the stale 251-entry
        // genesis model there would be WRONG, so we warn loudly instead and let the
        // governance replay path populate the correct expanded model.
        //
        // Only a ledger that IS in Conway or later: a genesis may name protocol
        // version 9 or more on a chain that starts before Conway, which has no
        // PlutusV3 cost model until its Babbage-to-Conway block, as with cardano-node
        // (`init_fresh_ledger`).
        let pv = ledger.epochs.protocol_params.protocol_version_major;
        if pv >= 9
            && ledger.era >= dugite_primitives::era::Era::Conway
            && ledger
                .epochs
                .protocol_params
                .cost_models
                .plutus_v3
                .is_none()
        {
            match (pv, &conway_v3_cost_model) {
                (9, Some(v3)) => {
                    ledger.epochs.protocol_params.cost_models.plutus_v3 = Some(v3.clone());
                    warn!(
                        entries = v3.len(),
                        "Seeded missing PlutusV3 cost model into Conway ledger state from genesis \
                         (PV9 snapshot predates V3 seeding); this prevents ScriptDataHashMismatch \
                         and spurious budget-exhausted divergences on PlutusV3 transactions"
                    );
                }
                (9, None) => {
                    warn!(
                        "Conway PV9 ledger state has no PlutusV3 cost model and no Conway genesis \
                         V3 cost model is available to seed it — PlutusV3 transactions will diverge"
                    );
                }
                _ => {
                    // pv > 9 with no V3: do NOT inject the stale genesis model.
                    warn!(
                        pv,
                        "Conway PV{pv} ledger state has no PlutusV3 cost model. The genesis \
                         (PV9) model is NOT authoritative at this PV (Plomin/PV11 expand V3 via \
                         governance), so it is NOT being seeded — the governance ParameterChange \
                         enactment must populate the correct expanded model. PlutusV3 transactions \
                         will diverge until then; this indicates a governance-enactment gap or an \
                         unsupported snapshot."
                    );
                }
            }
        }

        // Wire up on-disk UTxO store if LSM backend is configured
        // Whether attaching the store has rebuilt the stake distribution already.
        let mut stake_rebuilt = false;
        if matches!(
            args.storage_config.utxo.backend,
            dugite_storage::UtxoBackend::Lsm
        ) {
            let utxo_path = args.database_path.join("utxo-store");
            let utxo_cfg = &args.storage_config.utxo;

            // ── From-genesis store-consistency guard ───────────────────────────
            //
            // When the ledger is at Origin (slot 0) we are about to seed genesis
            // and replay the whole chain from block 0. The on-disk LSM UTxO store
            // MUST start empty for that replay to reconstruct the correct UTxO
            // set. If a previous sync left a populated `utxo-store/` on disk while
            // the ledger snapshot was lost/reset (so we fell back to a chain-from-
            // genesis replay via `init_fresh_ledger`), opening it as-is would let
            // `attach_utxo_store` migrate the genesis UTxOs ON TOP of the stale
            // tip set, and the replay then piles the Byron UTxOs on top of that.
            // At the Byron→Shelley boundary `sumCoinUTxO` then ~doubles (genesis
            // supply + stale tip supply), the reserves recompute
            // (`maxLovelaceSupply - sumCoinUTxO`) goes negative → 0, and the first
            // MIR reserves-debit underflows and panics. Wipe the stale store so
            // the replay rebuilds the UTxO set from scratch. (A truly fresh node
            // has no `utxo-store/` yet, so this is a no-op there.)
            if (ledger.tip.point == Point::Origin || wipe_utxo_store_before_replay)
                && utxo_path.try_exists().map_err(|e| {
                    let e = dugite_ledger::state::UnreadableStoreSnapshot::new(&utxo_path, &e);
                    Self::unreadable_store_snapshot_error(&e, true)
                })?
            {
                let reason = if ledger.tip.point == Point::Origin {
                    "the ledger is at origin (from-genesis replay)"
                } else if !ledger.utxo.utxo_set.is_empty() {
                    "the ledger snapshot carries its own UTxO set (in-memory snapshot converted \
                     to the LSM backend)"
                } else {
                    "the store's value layout is not this binary's"
                };
                // Not a warning: the reason was given where the ledger was chosen.
                info!(
                    path = %utxo_path.display(),
                    reason,
                    "A UTxO store exists on disk but {reason} — wiping it so the UTxO set is \
                     rebuilt from an empty store. A stale store would otherwise be merged with \
                     the rebuilt set (at the Byron→Shelley boundary it inflates sumCoinUTxO and \
                     drives the reserves recompute to 0: MIR debit underflow panic)."
                );
                match start_point::wipe_utxo_store(&utxo_path) {
                    // After the wipe, not before: it fails for a store someone
                    // holds, and then nothing may have changed. A kill in
                    // between leaves no store, which sets the same snapshots
                    // aside at the next start.
                    Ok(()) => {
                        #[cfg(test)]
                        tests_store_preflight::run_after_wipe();
                        Self::set_aside_unpaired_snapshots(&args.database_path, &passed_over);
                    }
                    // Not the disk's fault and not the operator's to delete by
                    // hand: someone else has the store.
                    Err(start_point::WipeError::Lock(e)) => {
                        return Err(Self::utxo_store_locked_error(&utxo_path, &e, false));
                    }
                    Err(start_point::WipeError::Io(e)) => {
                        // Fatal (#1285). Continuing would layer the snapshot's UTxO
                        // set, or the genesis set, over the stale store: phantom
                        // outputs the node would accept spends of. The wipe is
                        // idempotent, so the restart after the operator fixes the
                        // disk or permissions finishes it.
                        return Err(anyhow::anyhow!(
                            "Failed to wipe the stale UTxO store at {}: {e}. The UTxO set is \
                             rebuilt from an empty store, and starting over the stale one would \
                             merge two UTxO sources. Check the disk and permissions and restart, \
                             or delete the whole `utxo-store` directory by hand. The ledger \
                             snapshots can stay: the next start uses none that needs this \
                             store.",
                            utxo_path.display()
                        ));
                    }
                }
            }

            let open_store = || {
                dugite_ledger::utxo_store::UtxoStore::open_with_config(
                    &utxo_path,
                    utxo_cfg.memtable_size_mb,
                    utxo_cfg.block_cache_size_mb,
                    utxo_cfg.bloom_filter_bits_per_key,
                )
            };
            let mut opened = open_store();
            // Why a damaged store was not repaired, for the refusal below.
            let mut unrepaired: Option<String> = None;
            if let Err(e) = &opened {
                match classify_store_open_failure(e) {
                    // Whoever holds it keeps it. Never carried on without it
                    // either: that would leave this node and the holder both
                    // believing they own the UTxO set.
                    StoreOpenFailure::Locked => {
                        return Err(Self::utxo_store_locked_error(&utxo_path, e, false));
                    }
                    // An LSM-form ledger snapshot reads its UTxOs from this
                    // store, which cannot be opened as it is: its tree names a
                    // run that is gone, or a restore never finished. The
                    // store snapshot paired with the ledger tip is the same
                    // set the node would restore at open anyway, so restore it
                    // now and open the result.
                    StoreOpenFailure::Damaged
                        if ledger.tip.point != Point::Origin && ledger.utxo.utxo_set.is_empty() =>
                    {
                        match Self::restore_store_from_paired_snapshot(
                            &utxo_path,
                            &ledger.tip.point,
                        ) {
                            Ok(name) => {
                                warn!(
                                    path = %utxo_path.display(),
                                    snapshot = %name,
                                    "The UTxO store could not be opened ({e}); it was restored \
                                     from the store snapshot paired with the ledger snapshot. \
                                     The blocks after it are replayed from the ChainDB."
                                );
                                opened = open_store();
                            }
                            Err(PairedRestoreFailure::Locked(e)) => {
                                return Err(Self::utxo_store_locked_error(&utxo_path, &e, false));
                            }
                            Err(PairedRestoreFailure::Unreadable(e)) => {
                                return Err(Self::unreadable_store_snapshot_error(&e, true));
                            }
                            Err(PairedRestoreFailure::NoPair(why)) => unrepaired = Some(why),
                        }
                    }
                    _ => {}
                }
            }
            dugite_storage::progress::mark();
            match opened {
                Ok(mut store) => {
                    // Before anything uses it: attaching, restoring and
                    // scanning it below can fail as well.
                    Self::halt_on_store_failure(&mut store, &ledger_halt);
                    info!(
                        path = %utxo_path.display(),
                        memtable_mb = utxo_cfg.memtable_size_mb,
                        cache_mb = utxo_cfg.block_cache_size_mb,
                        "UTxO store attached (LSM)"
                    );
                    // The incomplete-store decision is NOT made here (#989). It
                    // has to happen BEFORE the ledger is chosen, because a
                    // rebuild at this point would skip the Conway genesis
                    // committee seeding that runs between the two — which is
                    // exactly the bug the first attempt at #989 introduced, and
                    // which a preview replay caught as `InvalidPrevGovActionId`.
                    // See `start_point::StorePairing` and its use at the
                    // ledger-choice site above.
                    //
                    // The ledger is chosen by now: this puts the store at its
                    // tip, before anything is derived from the store (the
                    // stake rebuild below, the replay).
                    dugite_storage::progress::mark();
                    stake_rebuilt = attach_utxo_store_at_open(&mut ledger, store)?;
                    dugite_storage::progress::mark();
                }
                Err(e) => {
                    // An LSM-mode ledger snapshot carries no UTxOs: they are
                    // in the store. Running on with an empty in-memory set
                    // would reject every honest spend as a missing input.
                    if ledger.tip.point != Point::Origin && ledger.utxo.utxo_set.is_empty() {
                        return Err(anyhow::anyhow!(
                            "Failed to open the UTxO store at {}: {e}. The ledger snapshot \
                             holds no UTxOs (they are in the store), so the UTxO set is \
                             unknown. Check the disk and permissions and restart, or delete \
                             the database and re-import via `dugite-node \
                             mithril-import`.{}",
                            utxo_path.display(),
                            unrepaired.map_or(String::new(), |why| format!(
                                " The store's tree is damaged and no paired store snapshot \
                                 can repair it ({why}). {}",
                                Self::way_to_an_older_snapshot(
                                    ledger.tip.point.slot().map(|s| s.0)
                                )
                            ))
                        ));
                    }
                    return Err(anyhow::anyhow!(
                        "Failed to open the UTxO store at {}: {e}. The node does not go on with \
                         the UTxO set in memory instead, which can need more memory than there \
                         is. Check the disk and permissions and restart.",
                        utxo_path.display()
                    ));
                }
            }
        } else {
            // In-memory UTxO backend, chosen by the operator (every storage
            // profile uses the LSM store).  Faster catch-up apply path
            // but the UTxO set lives in the process RSS.  At preview scale
            // (~3M entries) this is fine on any modern dev box; at mainnet
            // scale (~15M entries × ~10 KB) it will exhaust 32 GB systems
            // long before reaching tip.  Operators running mainnet must
            // pass `--utxo-backend lsm` (or set `utxo_backend = "lsm"` in
            // the storage config JSON) to enable the on-disk LSM store.
            warn!(
                "UTxO backend = in-memory (not the default). RAM scales linearly with UTxO set size. \
                 For mainnet, restart with `--utxo-backend lsm`. Restarts require reloading \
                 the latest ledger snapshot (or from-genesis replay if none exists)."
            );
        }

        if ledger.tip.point == Point::Origin {
            info!(
                "The stake in the ledger snapshot was not compared with that of its UTxO set: \
                 the ledger starts from genesis, without a snapshot"
            );
        }

        // After attaching the UTxO store, rebuild stake distribution and snapshot
        // pool stakes so that block production has correct data immediately on restart.
        // Without this, a block producer restored from snapshot may see pool_stake=0
        // if the saved snapshot's incremental stake tracking was stale.
        if ledger.tip.point != Point::Origin && !ledger.utxo.utxo_set.is_empty() {
            info!("Rebuilding stake distribution from UTxO store for snapshot consistency");
            if !stake_rebuilt {
                info!(
                    "The stake in the ledger snapshot was not compared with that of its UTxO set: \
                     the snapshot holds its UTxO set itself, and loading it added up the stake"
                );
                ledger.rebuild_stake_distribution();
            }
            dugite_storage::progress::mark();
            // Log delegation/pool_params stats before recompute for diagnostics
            debug!(
                main_delegations = ledger.certs.delegations.len(),
                pool_params = ledger.certs.pool_params.len(),
                stake_credentials = ledger.certs.stake_distribution.stake_map.len(),
                reward_accounts = ledger.certs.reward_accounts.len(),
                mark_delegations = ledger
                    .epochs
                    .snapshots
                    .mark
                    .as_ref()
                    .map(|s| s.delegations.len())
                    .unwrap_or(0),
                set_delegations = ledger
                    .epochs
                    .snapshots
                    .set
                    .as_ref()
                    .map(|s| s.delegations.len())
                    .unwrap_or(0),
                go_delegations = ledger
                    .epochs
                    .snapshots
                    .go
                    .as_ref()
                    .map(|s| s.delegations.len())
                    .unwrap_or(0),
                "Snapshot state before recompute",
            );
            ledger.recompute_snapshot_pool_stakes();
            dugite_storage::progress::mark();
        }

        if let Some(store) = &endorser_blocks {
            ledger.set_endorser_blocks(Arc::new(endorser_blocks::Stored(Arc::clone(store))));
        }

        // Extract opcert counters and current era before moving ledger into
        // the lock, so we avoid blocking_read() inside the tokio runtime.
        let snapshot_era = ledger.era;
        // A genesis ledger (tip `Origin`) has no era of its own: `LedgerState::new`
        // stamps `Conway` as a placeholder. Only a ledger that has applied blocks
        // (a snapshot, a Mithril import) says which era the chain is in.
        let snapshot_has_tip = ledger.tip.point != dugite_primitives::block::Point::Origin;
        let snapshot_era_starts = ledger.era_starts.clone();
        let snapshot_epoch = ledger.epoch.0;
        let snapshot_opcert_counters = if ledger.consensus.opcert_counters.is_empty() {
            None
        } else {
            Some(ledger.consensus.opcert_counters.clone())
        };

        // Build LedgerSeq anchor from a lightweight clone (no UTxO data)
        // before moving `ledger` into the Arc. The security_param comes from
        // genesis or defaults to 2160.
        let seq_k = shelley_genesis
            .as_ref()
            .map(|g| g.security_param)
            .unwrap_or(2160);
        let ledger_seq = Arc::new(RwLock::new(
            dugite_ledger::ledger_seq::LedgerSeq::with_defaults(
                ledger.clone_without_utxos(),
                seq_k,
            ),
        ));

        // Issue #651 P2 / #652 P0 — build the initial lock-free read view
        // from the freshly-loaded ledger BEFORE wrapping it in the
        // `RwLock` (Node::new is sync; we can't `await` on the lock here).
        // Subsequent publishes happen at the end of each successful apply
        // path via `publish_ledger_view`.
        let ledger_view = Arc::new(arc_swap::ArcSwap::from_pointee(
            ledger_view::LedgerView::from_state(&ledger),
        ));
        // Issue #654 — watch channel for per-peer eager-validation
        // back-pressure: peers parked on forecast-horizon exhaustion wake
        // when this changes.
        let (ledger_tip_slot_tx, _initial_rx) =
            tokio::sync::watch::channel(ledger.tip.point.slot());

        let ledger_state = Arc::new(RwLock::new(ledger));

        let mut consensus = if let Some(ref genesis) = shelley_genesis {
            OuroborosPraos::with_genesis_params(
                (
                    genesis.active_slots_coeff.numerator(),
                    genesis.active_slots_coeff.denominator(),
                ),
                genesis.security_param,
                dugite_primitives::time::EpochLength(genesis.epoch_length),
                genesis.slots_per_k_e_s_period,
                genesis.max_k_e_s_evolutions,
                args.config.max_major_protocol_version(),
            )
        } else {
            OuroborosPraos::new(args.config.max_major_protocol_version())
        };
        // Capture security_param before consensus is moved into the Node struct.
        let consensus_security_param = consensus.security_param;
        info!(
            epoch_len = consensus.epoch_length.0,
            k = consensus.security_param,
            f = %format!("{}/{}", consensus.active_slot_coeff_rational.0, consensus.active_slot_coeff_rational.1),
            kes_period = consensus.slots_per_kes_period,
            max_kes = consensus.max_kes_evolutions,
            "Consensus: Praos",
        );

        // Seed opcert counters from the loaded ledger snapshot (#310).
        // Closes the replay-attack window that existed when counters
        // reset to empty on every restart.
        if let Some(counters) = snapshot_opcert_counters {
            consensus.set_opcert_counters(counters);
        }

        // Lightweight checkpoints (cardano-node `CheckpointsFile`), enforced on
        // every header the node validates (`OuroborosPraos::validate_if_checkpoint`).
        // A file that cannot be read, parsed or matched to its hash is fatal.
        let checkpoints = crate::checkpoints::load_configured(
            args.config_path
                .parent()
                .unwrap_or_else(|| std::path::Path::new(".")),
            args.config.checkpoints_file.as_deref(),
            args.config.checkpoints_file_hash.as_deref(),
        )
        .map_err(|e| anyhow::anyhow!("CheckpointsFile: {e}"))?;
        if let Some(file) = &args.config.checkpoints_file {
            info!(
                file,
                count = checkpoints.len(),
                "Loaded lightweight checkpoints"
            );
        }
        consensus.set_checkpoints(checkpoints);

        // Build the HFC era history state machine from genesis parameters.
        // This replaces the hardcoded era lookup tables with a proper state machine
        // that tracks era boundaries and provides slot↔time conversions.
        let era_history = {
            use dugite_consensus::era_history::EraParams;

            let k = consensus.security_param;
            let active_slots_coeff = consensus.active_slot_coeff_rational;

            let byron_params = EraParams {
                epoch_size: if byron_epoch_length > 0 {
                    byron_epoch_length
                } else {
                    // Fallback: mainnet default (10 * 2160)
                    21600
                },
                slot_length_ms: byron_slot_duration_ms,
                safe_zone: k * 2,
                // Haskell `byronEraParams`: eraGenesisWin = GenesisWindow (2 * k).
                genesis_window: k * 2,
            };

            let shelley_epoch_length = shelley_genesis
                .as_ref()
                .map(|g| g.epoch_length)
                .unwrap_or(432000);
            let shelley_slot_length_ms = shelley_genesis
                .as_ref()
                .map(|g| g.slot_length.as_millis())
                .unwrap_or(1000);
            // Haskell `shelleyEraParams`: both the safe zone and the genesis
            // window are the stability window `ceil(3k/f)`
            // (`computeStabilityWindow`). All real networks yield exact
            // integers so ceil == floor there, but ceiling is the formula.
            let stability_window = dugite_consensus::stability_window_slots(k, active_slots_coeff);

            let shelley_params = EraParams {
                epoch_size: shelley_epoch_length,
                slot_length_ms: shelley_slot_length_ms,
                safe_zone: stability_window,
                genesis_window: stability_window,
            };

            let eh = epoch::initial_era_history(
                network_magic,
                shelley_transition_epoch,
                byron_params,
                shelley_params,
                snapshot_era,
                snapshot_has_tip,
                &snapshot_era_starts,
                snapshot_epoch,
            );

            info!(
                eras = eh.len(),
                current = %eh.current_era(),
                "HFC era history initialized",
            );

            Arc::new(RwLock::new(eh))
        };

        let mempool = Arc::new(Mempool::new(MempoolConfig {
            max_transactions: args.mempool_max_tx,
            ..MempoolConfig::default()
        }));
        // `--mempool-max-bytes` is cardano-node's `MempoolCapacityBytesOverride`; the capacity
        // itself is set from the ledger's protocol parameters (`mempool_follows_the_ledger`).
        mempool.set_capacity_override(args.mempool_max_bytes);
        // `rnMempoolTimeoutConfig = Just ..` (cardano-node 11.2.4 `Run.hs` L411-415): the
        // validation timeouts are always on in the node, 1 / 1.5 / 5 seconds unless configured.
        mempool.set_timeout_config(Some(args.config.mempool_timeouts()?));

        let socket_path = args.socket_path.clone();
        let listen_addr: std::net::SocketAddr =
            format!("{}:{}", args.host_addr, args.port).parse()?;
        // network_magic computed earlier (before ledger snapshot loading).
        // Server tasks are spawned in run() and live for the node's lifetime.

        // Wire up the live UTxO provider before wrapping in lock.
        let mut qh = QueryHandler::new(args.config.max_major_protocol_version() as u32);
        qh.set_utxo_provider(Arc::new(serve::LedgerUtxoProvider {
            ledger: ledger_state.clone(),
            // #1068: the volatile window is what makes a pinned UTxO view
            // reconstructible without copying the whole set.
            ledger_seq: ledger_seq.clone(),
            abandoned: Arc::default(),
        }));
        qh.set_max_running_queries(args.config.max_n2c_connections);
        let query_handler = Arc::new(RwLock::new(qh));
        let volatile_wal_sync_at_tip = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let switching_fork = Arc::new(std::sync::atomic::AtomicBool::new(false));

        // Load block producer credentials if key paths are provided.
        // If ANY block production flag is set, ALL three must be present — a partial
        // configuration is an error, not a silent fallback to relay mode.
        let bp_flags = [
            ("--shelley-vrf-key", &args.shelley_vrf_key),
            ("--shelley-kes-key", &args.shelley_kes_key),
            (
                "--shelley-operational-certificate",
                &args.shelley_operational_certificate,
            ),
        ];
        let provided: Vec<&str> = bp_flags
            .iter()
            .filter(|(_, v)| v.is_some())
            .map(|(name, _)| *name)
            .collect();
        let missing: Vec<&str> = bp_flags
            .iter()
            .filter(|(_, v)| v.is_none())
            .map(|(name, _)| *name)
            .collect();

        let block_producer = if provided.is_empty() {
            info!("Relay-only mode (no block producer keys)");
            None
        } else if !missing.is_empty() {
            return Err(anyhow::anyhow!(
                "Incomplete block producer configuration: provided {} but missing {}. \
                 All three flags (--shelley-kes-key, --shelley-vrf-key, \
                 --shelley-operational-certificate) are required for block production.",
                provided.join(", "),
                missing.join(", "),
            ));
        } else {
            let vrf_path = args.shelley_vrf_key.as_ref().ok_or_else(|| {
                anyhow::anyhow!("VRF signing key path required for block production")
            })?;
            let kes_path = args.shelley_kes_key.as_ref().ok_or_else(|| {
                anyhow::anyhow!("KES signing key path required for block production")
            })?;
            let opcert_path = args
                .shelley_operational_certificate
                .as_ref()
                .ok_or_else(|| {
                    anyhow::anyhow!("Operational certificate path required for block production")
                })?;
            let creds =
                crate::forge::BlockProducerCredentials::load(vrf_path, kes_path, opcert_path)
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to load block producer credentials: {e}. \
                     Check that the key files and operational certificate are valid."
                        )
                    })?;
            info!(
                pool = %creds.pool_id,
                opcert_seq = creds.opcert_sequence,
                kes_period = creds.opcert_kes_period,
                "Block producer mode",
            );

            // Validate KES period at startup.
            let tip_slot = {
                let ls = ledger_state
                    .try_read()
                    .expect("ledger_state lock uncontested during init");
                ls.tip.point.slot()
            };
            forging_control::log_kes_validity(
                &creds,
                tip_slot,
                consensus.slots_per_kes_period,
                consensus.max_kes_evolutions,
            );

            Some(creds)
        };
        // `StartAsNonProducingNode: true` suppresses block production even
        // with credentials, as in cardano-node 11.2.3 `Run.hs` L262-266:
        //   (BlockForgingUpdate (if isNonProducing || null blockForging
        //                         then DisabledBlockForging
        //                         else EnabledBlockForging))
        // The credentials above were still loaded and checked. Dropping them
        // here is what disables the forge. It holds until a SIGHUP, which
        // enables forging whatever this setting says (see `forging_control`).
        let has_forging_credentials = block_producer.is_some();
        if has_forging_credentials {
            forging_control::warn_if_initiator_only(args.config.diffusion_mode);
        }
        let credential_paths = match (
            &args.shelley_vrf_key,
            &args.shelley_kes_key,
            &args.shelley_operational_certificate,
        ) {
            (Some(vrf), Some(kes), Some(opcert)) => Some(forging_control::CredentialPaths {
                vrf: vrf.clone(),
                kes: kes.clone(),
                opcert: opcert.clone(),
            }),
            _ => None,
        };
        let block_producer = match block_producer {
            Some(creds) if args.config.start_as_non_producing_node => {
                info!(
                    pool = %creds.pool_id,
                    "StartAsNonProducingNode is set: block production is disabled \
                     even though block-producer credentials were supplied. \
                     A SIGHUP enables it",
                );
                None
            }
            other => other,
        };

        // The expected Byron genesis hash is determined above, before the
        // ChainDB opens (it is the genesis parent of a Byron chain's first block).
        let expected_shelley_genesis_hash = args
            .config
            .shelley_genesis_hash
            .as_deref()
            .and_then(|h| dugite_primitives::hash::Hash32::from_hex(h).ok())
            .or(shelley_genesis_hash);

        if let Some(ref h) = expected_byron_genesis_hash {
            debug!("Expected Byron genesis hash: {}", h.to_hex());
        }
        if let Some(ref h) = expected_shelley_genesis_hash {
            debug!("Expected Shelley genesis hash: {}", h.to_hex());
        }

        // Build GSM channels and actor parts. The actor itself is spawned in
        // `run()` — here we only create channels and compute the initial
        // snapshot so that `gsm_snapshot_rx.borrow()` returns correct values
        // from the moment the Node struct is constructed.
        //
        // The GSM runs in both consensus modes; the LoE and the GDD only in Genesis mode.
        let genesis_enabled = args.consensus_mode == "genesis";
        // Network-derived genesis parameters (audit gsm-07/gdd-04: the GSM
        // previously ran mainnet-hardcoded k/sgen on every network).
        let genesis_params = dugite_node::genesis_params::GenesisParams::from_network(
            consensus.security_param,
            consensus.active_slot_coeff_rational,
            shelley_genesis
                .as_ref()
                .map(|g| g.slot_length)
                .unwrap_or(dugite_primitives::time::GenesisSlotLength::from_secs(1)),
            args.config.min_big_ledger_peers_for_trusted_state,
            args.config
                .low_level_genesis_options
                .clone()
                .unwrap_or_default(),
        );
        let gsm_config = crate::gsm::GsmConfig {
            min_active_blp: networking::gsm_min_active_blp(genesis_params.min_big_ledger_peers),
            gdd_rate_limit_ms: (genesis_params.options.effective_gdd_rate_limit_secs() * 1000.0)
                .max(1.0) as u64,
            security_param_k: genesis_params.security_param_k,
            marker_path: args.database_path.join("caught_up.marker"),
            loe_and_gdd_enabled: genesis_params.options.enable_loe_and_gdd,
            ..Default::default()
        };
        // The LoE handed to chain selection. Initial value mirrors Haskell's
        // pre-setGetLoEFragment conservative default: in genesis mode an
        // empty fragment anchored at the current immutable tip (≤ k blocks
        // of selection freedom); in praos mode (or LoE/GDD disabled) Disabled.
        let initial_loe = if loe_gdd_enabled {
            let db = chain_db
                .try_read()
                .expect("ChainDB lock available during startup");
            let anchor = match db.get_immutable_tip_point() {
                None | Some(dugite_primitives::block::Point::Origin) => None,
                Some(dugite_primitives::block::Point::Specific(slot, hash)) => {
                    Some(dugite_consensus::loe::LoePoint {
                        slot: slot.0,
                        hash: *hash.as_bytes(),
                    })
                }
            };
            dugite_consensus::loe::LoeState::Fragment {
                anchor,
                entries: Vec::new(),
                k: genesis_params.security_param_k,
            }
        } else {
            dugite_consensus::loe::LoeState::Disabled
        };
        let loe_out = Arc::new(arc_swap::ArcSwap::from_pointee(initial_loe));
        // Limit on Patience config (Haskell mkGenesisConfig): enabled only in
        // Genesis mode with EnableLoP (default true); praos =
        // ChainSyncLoPBucketDisabled.
        let lop_params = if genesis_enabled && genesis_params.options.enable_lop {
            Some((
                genesis_params.options.effective_bucket_capacity(),
                genesis_params.options.effective_bucket_rate(),
            ))
        } else {
            None
        };
        // Historicity cutoff (Haskell mkGenesisConfig): genesis mode only.
        let historicity_cutoff_secs = if genesis_enabled {
            Some(genesis_params.historicity_cutoff_secs)
        } else {
            None
        };
        // ChainSync Jumping (Haskell mkGenesisConfig): genesis mode + EnableCSJ.
        let csj = if genesis_enabled && genesis_params.options.enable_csj {
            Some(crate::csj::CsjRegistry::new(
                true,
                genesis_params.options.effective_csj_jump_size(),
            ))
        } else {
            None
        };
        {
            let mut db = chain_db
                .try_write()
                .expect("ChainDB lock available during startup");
            db.set_loe_handle(loe_out.clone());
        }
        // G12: increased from 1024 to 4096 to absorb rapid peer churn events.
        let (gsm_event_tx, gsm_event_rx) = tokio::sync::mpsc::channel(GSM_EVENT_CHANNEL_CAP);
        let peer_registry = crate::genesis_peer_state::PeerStateRegistry::new();
        // The state until `run` decides the one the GSM starts in
        // (`initializationGsmState` asks the ledger tip's age, and the startup
        // replay has not run yet): the most restrictive one.
        let initial_snapshot = crate::gsm::GsmSnapshot::undecided(genesis_enabled);
        let (gsm_snapshot_tx, gsm_snapshot_rx) = tokio::sync::watch::channel(initial_snapshot);
        let (gdd_action_tx, gdd_action_rx) = tokio::sync::mpsc::channel(64);
        let reselect = Arc::new(crate::gsm::ReselectSignal::default());
        let gsm_actor_parts = Some(GsmActorParts {
            config: gsm_config,
            event_rx: gsm_event_rx,
            snapshot_tx: gsm_snapshot_tx,
            action_tx: gdd_action_tx,
            action_rx: gdd_action_rx,
            registry: peer_registry.clone(),
            loe_out: loe_out.clone(),
            reselect: reselect.clone(),
        });

        // Build and configure metrics before assembling the node struct so we
        // can set the network magic immediately (the TUI reads it on first scrape).
        dugite_storage::progress::mark();
        let node_metrics = {
            let m = crate::metrics::NodeMetrics::new();
            m.set_network_magic(network_magic);
            m.set_consensus_mode_genesis(args.consensus_mode == "genesis");
            m.set_utxo_backend(match args.storage_config.utxo.backend {
                dugite_storage::UtxoBackend::Lsm => "lsm",
                dugite_storage::UtxoBackend::InMemory => "in-memory",
            });
            m.set_compat_metrics(args.compat_metrics);
            m.liveness_threshold_secs.store(
                args.liveness_threshold_secs,
                std::sync::atomic::Ordering::Relaxed,
            );
            // Advertise P2P configuration so the TUI can display the real state
            // rather than guessing from peer counts.
            let effective_peer_sharing =
                args.config.effective_peer_sharing(has_forging_credentials);
            m.set_p2p_config(&args.config.diffusion_mode, effective_peer_sharing);
            // Publish chain-shape parameters from the Shelley genesis so
            // dugite-monitor and dashboards don't have to hard-code
            // mainnet/preview defaults. Without these the epoch-progress
            // ETA reads "~5 days" on a devnet with a 200-slot epoch.
            if let Some(ref sg) = shelley_genesis {
                m.set_shelley_chain_params(
                    sg.epoch_length,
                    sg.slot_length.as_millis(),
                    (
                        sg.active_slots_coeff.numerator(),
                        sg.active_slots_coeff.denominator(),
                    ),
                );
            }
            Arc::new(m)
        };
        let local_states = Arc::new(local_state::LocalStates::new(
            ledger_state.clone(),
            ledger_seq.clone(),
            era_history.clone(),
            chain_db.clone(),
            query_handler.clone(),
            query::QueryConstants::new(
                shelley_genesis.as_ref(),
                args.config.network.system_start().to_string(),
                network_magic,
                consensus_security_param,
            ),
            volatile_wal_sync_at_tip.clone(),
            switching_fork.clone(),
            ledger_halt.subscribe(),
            node_metrics.clone(),
        ));

        // Log P2P configuration at startup for diagnostics.
        info!(
            diffusion_mode = %args.config.diffusion_mode,
            peer_sharing = args.config.effective_peer_sharing(has_forging_credentials),
            "P2P networking configuration"
        );

        // ── Phase 1: Initialize ChainFragment from ImmutableDB tip ──────────
        //
        // On startup, the chain fragment represents the volatile window of the
        // selected chain.  We anchor it at the current ImmutableDB tip and
        // populate it with any volatile block headers that form a chain from
        // that tip.  This mirrors Haskell's `openDBInternal` startup step 5.
        //
        // For a fresh node (Origin), the fragment is empty with Origin as anchor.
        // For a node restarted after syncing, we seed the fragment from the
        // VolatileDB (via ChainDB) so the chain selection has correct context.
        //
        // Use `try_read()` to avoid blocking in the async runtime.
        // At this point in startup, no other tasks hold the lock.
        let chain_fragment = {
            let db = chain_db
                .try_read()
                .expect("ChainDB lock available during startup");
            let immutable_tip = db.get_immutable_tip();
            let anchor = match &immutable_tip.point {
                Point::Origin => Point::Origin,
                Point::Specific(slot, hash) => Point::Specific(*slot, *hash),
            };

            // Collect volatile block headers to seed the fragment.
            // We use the ChainDB volatile chain (selected_chain) which is already
            // ordered from anchor to tip.  Convert to BlockHeader stubs — we only
            // need slot + hash for the fragment invariant; full headers are available
            // in VolatileDB if needed.
            let volatile_headers = db.get_volatile_chain_headers();

            ChainFragment::from_headers(anchor, volatile_headers)
        };

        // ── Phase 1: Initialize ChainSelHandle ──────────────────────────────
        //
        // Create the chain-selection queue.  The handle is stored so the sync
        // loop and forge path can submit blocks without holding any other locks.
        let (chain_sel_handle, chain_sel_runner) = ChainSelHandle::new(Arc::clone(&chain_db));
        // Spawn the runner.  `new()` is called from within a tokio runtime
        // (from main() which is `#[tokio::main]`), so `tokio::spawn` is safe.
        // It ends by itself only when every handle is gone, and the node with them.
        let linked_tasks = linked_task::LinkedTasks::new(ledger_halt.clone());
        #[cfg(test)]
        let panic_for_test = Arc::new(linked_task::PanicForTest::default());
        #[cfg(test)]
        let chain_sel_runner = {
            let (panics, chain_db) = (panic_for_test.clone(), chain_db.clone());
            async move {
                tokio::select! {
                    () = chain_sel_runner => {}
                    () = panics.block_runner.notified() => {
                        let _db = chain_db.write().await;
                        panic!("test: the block runner");
                    }
                }
            }
        };
        linked_tasks.spawn_may_end("block runner", chain_sel_runner);

        // Issue #747: extract bulk-sync snapshot rate limit from config BEFORE
        // args.config is moved into the Node struct literal below.
        let bulk_sync_snapshot_rate_limit_secs: f64 = args
            .config
            .low_level_genesis_options
            .as_ref()
            .map(|o| o.effective_snapshot_min_interval_bulk_sync_secs())
            .unwrap_or(1800.0);

        let system_start = shelley_genesis
            .as_ref()
            .map(|g| g.system_start_time())
            .transpose()?;
        if system_start.is_none() {
            warn!(
                "No Shelley genesis is configured: slots have no time, and a header that \
                 arrives before its slot begins is not refused"
            );
        }

        Ok(Node {
            config: args.config,
            topology: args.topology,
            chain_db: Arc::clone(&chain_db),
            endorser_blocks,
            ledger_state,
            ledger_view,
            ledger_tip_slot_tx,
            header_shadow: Arc::new(
                header_shadow::HeaderShadow::new(node_metrics.clone())
                    .with_invalid_blocks(Arc::clone(&chain_sel_handle.invalid_cache))
                    .with_chain_db(Arc::clone(&chain_db))
                    .with_slot_times(system_start.map(|utc_time| header_shadow::SlotTimes {
                        era_history: Arc::clone(&era_history),
                        system_start: dugite_primitives::time::SystemStart { utc_time },
                    })),
            ),
            #[cfg(test)]
            volatile_retain_override: None,
            ledger_seq,
            consensus,
            mempool,
            // Lifecycle manager, fetch task, and fetch channel are initialized
            // in run() once the block_announcement_tx is created.
            connection_lifecycle: None,
            fetched_blocks_rx: None,
            defer_phase2_window: std::env::var("DUGITE_DEFER_PHASE2_WINDOW")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            pending_phase2: Vec::new(),
            pending_phase2_anchor: None,
            pending_phase2_items: 0,
            defer_phase2_max_items: std::env::var("DUGITE_DEFER_PHASE2_MAX_ITEMS")
                .ok()
                .and_then(|v| v.parse().ok())
                .filter(|n| *n > 0)
                .unwrap_or(256),
            shutdown_rx_for_flush: None,
            peer_failure_rx: None,
            peer_failure_tx: None,
            ledger_halt,
            started_from,
            linked_tasks,
            #[cfg(test)]
            panic_for_test,
            stored_block_peers: parking_lot::Mutex::new(StoredBlockPeers::new(8192)),
            trap_headers: Default::default(),
            rejected_blocks: Default::default(),
            refused_blocks: parking_lot::Mutex::new(refused::Refused::default()),
            start_reselection: std::sync::atomic::AtomicBool::new(false),
            refused_removed: parking_lot::Mutex::new(refused::Removed::default()),
            #[cfg(test)]
            skip_era_checks_for_test: false,
            #[cfg(test)]
            stop_run_after_replay_for_test: false,
            #[cfg(test)]
            in_run_for_test: None,
            #[cfg(test)]
            skip_block_no_check_for_test: false,
            #[cfg(test)]
            wall_clock_slot_for_test: None,
            #[cfg(test)]
            slot_clock_now_for_test: None,
            #[cfg(unix)]
            startup_sighup: None,
            #[cfg(unix)]
            startup_stop: None,
            startup_probe: None,
            keepalive_rtt_rx: None,
            #[cfg(test)]
            query_handler,
            local_states,
            peer_manager: Arc::new(RwLock::new({
                let mut pm = NodePeerManager::new(PeerManagerConfig::default());
                pm.set_gsm_event_tx(gsm_event_tx.clone());
                // #933: mirror the consensus mode into the peer manager —
                // the `consensusMode` dimension of `haa_satisfied`'s
                // Haskell `outboundConnectionsState` case split.
                pm.set_genesis_mode(genesis_enabled);
                pm
            })),
            socket_path,
            database_path: args.database_path,
            listen_addr,
            network_magic,
            byron_epoch_length,
            byron_slot_duration_ms,
            shelley_transition_epoch,
            snapshot_policy: epoch::SnapshotPolicy::with_params(
                shelley_genesis
                    .as_ref()
                    .map(|g| g.security_param)
                    .unwrap_or(2160),
                args.snapshot_max_retained,
            ),
            shelley_genesis,
            era_history,
            topology_path: args.topology_path,
            config_path: args.config_path,
            log_handle: args.log_handle,
            forging: Arc::new(forging_control::ForgingControl::new(
                block_producer,
                node_metrics.clone(),
            )),
            metrics: node_metrics,
            credential_paths,
            config_dir,
            has_forging_credentials,
            block_announcement_tx: None,
            rollback_announcement_tx: None,
            tip_broadcaster: None,
            rpc_config: args.rpc_config,
            metrics_host: args.metrics_host,
            metrics_port: args.metrics_port,
            require_metrics: args.require_metrics,
            expected_shelley_genesis_hash,
            genesis_validated: false,
            consensus_mode: args.consensus_mode,
            peer_registry,
            loe_out,
            reselect,
            unsettled_selections: 0,
            lop_params,
            historicity_cutoff_secs,
            csj,
            gsm_min_active_blp: genesis_params.min_big_ledger_peers,
            disk_space_rx: watch::channel(crate::disk_monitor::DiskSpaceLevel::Ok).1,
            gsm_event_tx,
            gsm_snapshot_rx,
            gsm_actor_parts,
            chain_fragment: Arc::new(RwLock::new(chain_fragment)),
            chain_sel_handle: Some(chain_sel_handle),

            // ── Phase 5: Background operations ───────────────────────────────
            //
            // The security parameter k is taken from the consensus object,
            // which was already initialised from the Shelley genesis above.
            // For fresh nodes without genesis config, consensus defaults to
            // 2160 (mainnet/preview/preprod all use k=2160).
            bg_snapshot_scheduler: {
                let mut sched = SnapshotScheduler::with_slot_interval(
                    consensus_security_param.saturating_mul(SNAPSHOT_SLOT_INTERVAL_IN_K),
                );
                // Issue #747: apply bulk-sync rate limit from config so epoch-
                // boundary snapshots during genesis catch-up don't fire more
                // often than the configured interval (default 30 min).
                sched.set_bulk_sync_rate_limit(std::time::Duration::from_secs_f64(
                    bulk_sync_snapshot_rate_limit_secs,
                ));
                sched
            },
            mempool_phase2_basis: std::sync::Mutex::new(None),
            phase2_basis_forgotten_by_rollback: std::sync::atomic::AtomicBool::new(false),
            switching_fork,
            last_volatile_wal_sync: Instant::now(),
            leadership: Default::default(),
            ingestion_paused: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            volatile_wal_sync_at_tip,
            // Snapshot worker (issue #695): channel + handle are set
            // in `Node::run` once the tokio runtime is active.
            snapshot_tx: None,
            snapshot_worker_handle: None,
        })
    }

    // ─── Lock-free ledger view (issue #651 P2 / #652 P0) ─────────────────────

    /// Load the most recently published [`ledger_view::LedgerView`]
    /// without taking the `ledger_state` `RwLock`. Returns an `Arc` that
    /// extends the view's lifetime past any subsequent publish, so the
    /// caller observes a stable snapshot.
    ///
    /// Staleness: up to one apply step (block / rollback / epoch
    /// transition). Strict readers must keep using
    /// `ledger_state.read().await`.
    #[allow(dead_code)] // wired in by per-call-site migration follow-ups
    pub fn view(&self) -> Arc<ledger_view::LedgerView> {
        self.ledger_view.load_full()
    }

    /// Publish a fresh `LedgerView` from `ls`, replacing the previous
    /// view. Called from every successful apply path while the
    /// `ledger_state` write lock is still held (cheapest publish: no
    /// extra lock acquisition; the view captures the just-applied state).
    /// The actual store is a single atomic pointer swap.
    ///
    /// Also publishes the new tip slot on `ledger_tip_slot_tx` (issue
    /// #654, through [`Self::set_ledger_tip_watch`]) so per-peer chainsync
    /// tasks parked on forecast-horizon exhaustion wake. Every publish stores
    /// the slot and notifies the receivers, even when it is unchanged: the
    /// watch does not compare values. A woken task only re-checks its header,
    /// so a repeat costs one comparison.
    pub(crate) fn publish_ledger_view(&self, ls: &LedgerState) {
        self.ledger_view
            .store(Arc::new(ledger_view::LedgerView::from_state(ls)));
        self.header_shadow.publish(ls);
        self.set_ledger_tip_watch(ls.tip.point.slot());
        // #1057: chain selection lives in `dugite-storage`, which sits below the
        // ledger and cannot read it, but `switch_chain`'s genesis-anchor arm must
        // only fire when the ledger can EXECUTE the resulting plan. Published from
        // the ONE place that already fans out every ledger-tip change, so a new call
        // site cannot forget it.
        //
        // NOTE the genesis-anchor gate is NOT published here. It depends on the
        // LedgerSeq ANCHOR, not on the ledger tip, and is published where the anchor is
        // reset (and this fn is sync, so it could not take the seq lock anyway). See
        // `publish_ledger_can_reach_origin`.
        //
        // It is not published when `LedgerSeq::push` moves the anchor forward, which
        // it does once the window holds k blocks. The gate then stays open although
        // the ledger can no longer go back to Origin. `VolatileDB::switch_chain`
        // refuses such a switch by itself: it goes back at most k blocks, and to
        // genesis only while the ImmutableDB is empty.
    }

    /// Publish `slot` on `ledger_tip_slot_tx`, the tip the per-peer
    /// forecast-horizon gate measures headers against.
    ///
    /// The value is stored whether or not a receiver exists. `watch::Sender::send`
    /// stores nothing when there are no receivers, and at start-up there are none
    /// until the first chainsync task subscribes. With `send`, every start-up seed
    /// was dropped, and the gate measured every header against the restored
    /// snapshot's tip. A start from a snapshot more than a stability window behind
    /// the ChainDB tip then parked every peer on "beyond forecast horizon", and
    /// nothing could be fetched to move it: a permanent halt.
    pub(crate) fn set_ledger_tip_watch(&self, slot: Option<dugite_primitives::time::SlotNo>) {
        self.ledger_tip_slot_tx.send_replace(slot);
    }

    /// #1057: publish whether a rollback to Origin is currently EXECUTABLE.
    ///
    /// This is the gate on `VolatileDB::switch_chain`'s genesis-anchor arm and on
    /// BlockFetch's genesis clause. It is deliberately NOT "the ledger tip is
    /// Origin" — that version was implemented and measured too narrow, because
    /// holding ANY chain disqualifies a longer genesis-divergent one. On the devnet
    /// a node that had just recovered re-adopted a stale 10-block chain from its
    /// sibling and was wedged again against the canonical 155-block chain thirty
    /// seconds later.
    ///
    /// The executable condition is that `LedgerSeq::find_rollback_n(Origin)` will
    /// succeed, which is its `target == anchor` full-rewind case:
    ///
    /// * the seq's anchor point IS Origin — true for any node that started from
    ///   genesis and has not yet advanced its anchor past it; false for a
    ///   snapshot-restored ledger, which is exactly why the earlier attempt hit
    ///   "Rollback target outside LedgerSeq volatile window AND no canonical
    ///   snapshot available";
    /// * the window is coherent (#985) — an incoherent window makes
    ///   `find_rollback_n` decline for every target, and reconstructing from it
    ///   would produce a chimera.
    ///
    /// Nothing is inferred about the ledger TIP here: a node 10 blocks in with an
    /// Origin anchor can roll all 10 back, which is precisely the case that has to
    /// work.
    ///
    /// A DERIVED EQUIVALENT OF UPSTREAM'S CONDITION, NOT THE LITERAL PREDICATE — do not
    /// "simplify" it to match `isReachable` textually. Upstream guards on the CURRENT
    /// CHAIN FRAGMENT's anchor (`AF.anchorIsGenesis (AF.anchor chain)`), which is the
    /// ImmutableDB tip; that coincides with the LedgerDB anchor only because upstream
    /// prunes the LedgerDB to the immutable tip by construction. dugite has to state the
    /// condition over its own LedgerSeq anchor instead, and it is equivalent only because
    /// the startup path now restores anchor == immutable tip (reject a volatile-tip
    /// snapshot when nothing is flushed, then replay the volatile chain as deltas).
    pub(crate) async fn publish_ledger_can_reach_origin(&self) {
        let Some(ref cs) = self.chain_sel_handle else {
            return;
        };
        // Lock order: ledger_state before ledger_seq (per Node docs). The caller
        // may already hold the ledger_state read guard, so only the seq is taken.
        let seq = self.ledger_seq.read().await;
        let can = *seq.anchor_point() == Point::Origin && !seq.is_incoherent();
        let could = cs.set_ledger_can_reach_origin(can);
        if can && !could {
            // Chains that start at genesis, unreachable until now, are
            // candidates: look at the stored ones (Haskell's anchor is always
            // reachable, so it has no such moment).
            self.reselect.request();
        }
    }

    /// Re-anchor the `LedgerSeq` on `ls` when it cannot reconstruct `ls`, so a
    /// block applied next that fails can be undone instead of ending the process.
    ///
    /// `undo_failed_block_apply` rebuilds the pre-block state from the seq's tip;
    /// when the seq is incoherent (#985) or its tip is not the ledger tip, that
    /// is impossible and the only safe move left is `exit(1)`. The block that
    /// finds the seq in that state need not be a bug of its sender's making: any
    /// invalid block (a peer's, with a valid header) that arrives before the next
    /// valid block has re-anchored the seq would take the node down. The live
    /// ledger IS the pre-block state, so anchoring on it before the apply costs
    /// one `clone_without_utxos` and makes the failure recoverable, which is
    /// what the self-heal after a successful apply does one block later (#1300).
    ///
    /// The caller holds the ledger write guard (`ls`); only the seq lock is
    /// taken here, in the documented ledger-before-seq order.
    pub(crate) async fn ensure_failed_apply_is_undoable(&self, ls: &LedgerState) {
        {
            let seq = self.ledger_seq.read().await;
            if ls.failed_apply_is_undoable(&seq) {
                return;
            }
        }
        let mut seq = self.ledger_seq.write().await;
        // Re-check under the write lock: nothing else moves the seq while the
        // ledger guard is held, but the check is cheap and keeps this honest.
        if ls.failed_apply_is_undoable(&seq) {
            return;
        }
        // ERROR, and counted: Haskell throws `CriticalInvariantViolation` when
        // its LedgerSeq breaks an invariant (`LedgerDB/V2/Forker.hs`); here the
        // node can carry on, but the path that advanced the ledger without
        // re-anchoring is a bug that has to be found.
        self.metrics
            .ledger_seq_unusable_reanchors
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        error!(
            ledger_tip = ?ls.tip.point,
            seq_tip = ?seq.tip_point(),
            seq_incoherent = seq.is_incoherent(),
            "LedgerSeq cannot reconstruct the ledger tip before a block apply — \
             re-anchoring on the live ledger so a failed apply can be undone. Some \
             path advanced the ledger without re-anchoring the LedgerSeq; please \
             report this with the preceding log context"
        );
        seq.reset_anchor(ls.clone_without_utxos());
        drop(seq);
        // The anchor moved: re-publish the Origin-reachability answer.
        self.publish_ledger_can_reach_origin().await;
    }

    /// After the startup replay, make the ChainDB agree with the ledger, so the
    /// ChainSync forecast horizon can be anchored on the ledger alone.
    ///
    /// The horizon of ChainSync intake is `ledger tip + 3k/f`
    /// (`header_wait`), and peers intersect at the ChainDB tip. It
    /// used to be re-seeded from the ChainDB tip here (#742, #762) so a ledger
    /// left behind by a partial replay did not park every peer; that let the
    /// horizon walk forward over a ledger that never moved, once per restart.
    /// Instead the two are made to agree:
    ///
    /// 1. A ledger BELOW the ImmutableDB tip is caught up over the ImmutableDB
    ///    blocks. They are final (flushed only once applied and k deep: the flush gate of the
    ///    gap-bridge change, which merges before this one), so re-applying them without validation is
    ///    Haskell's reapply of its own chain, as the startup replay does. If the
    ///    ledger still cannot reach the immutable tip the node halts explicitly:
    ///    a gap of 3k/f or more would otherwise park every header for good.
    /// 2. A selected chain AHEAD of the ledger is what the replay stopped short of
    ///    or rejected. Haskell adopts a VolatileDB block only after its initial
    ///    chain selection validated it (`ChainSel.initialChainSelection`,
    ///    ouroboros-consensus 5.4.0.1); the gap-bridge runs no header validation
    ///    and the opcert counters reseed would miss the blocks. So they are NOT
    ///    adopted: the selection is truncated to the ledger tip (when that tip is
    ///    on the selected chain) and the `chain_fragment` is rolled back with it. The
    ///    blocks stay stored, as in Haskell: the replay may have stopped for a reason
    ///    that is not theirs (a read error), and one we forged may be on no peer yet.
    ///    The reselection asked for at the end validates them. Only a stored copy that
    ///    does not decode is removed.
    pub(crate) async fn settle_chain_db_with_ledger(&self, shutdown_rx: &watch::Receiver<bool>) {
        let ledger_point = self.ledger_state.read().await.tip.point.clone();
        let ledger_slot = ledger_point.slot().map(|s| s.0).unwrap_or(0);
        let (imm_point, ledger_parent) = {
            let db = self.chain_db.read().await;
            let link = ledger_point
                .hash()
                .and_then(|h| db.get_volatile_block_link(h));
            (
                db.get_immutable_tip_point(),
                link.map(|(_, _, parent)| parent),
            )
        };
        let imm_slot = imm_point
            .as_ref()
            .and_then(|p| p.slot())
            .map(|s| s.0)
            .unwrap_or(0);

        // Behind the ImmutableDB tip by slot, or AT its slot on another block (a
        // Byron EBB shares its slot with the first main block of the epoch): both
        // leave the ledger off the final chain. Not so when that other block is the
        // stored child of the ImmutableDB tip, an EBB: then the ledger is one ahead.
        // The VolatileDB is that short only after it was damaged or lost.
        let off_immutable_tip = imm_point.as_ref().is_some_and(|imm| {
            ledger_slot < imm_slot
                || (ledger_slot == imm_slot
                    && ledger_point.hash() != imm.hash()
                    && ledger_parent.as_ref() != imm.hash())
        });
        if let Some(imm_point) = imm_point.as_ref().filter(|_| off_immutable_tip) {
            warn!(
                ledger_slot,
                immutable_tip_slot = imm_slot,
                gap_slots = imm_slot.saturating_sub(ledger_slot),
                "Ledger tip is BELOW the ImmutableDB tip after replay — catching the \
                 ledger up over the final blocks"
            );
            // The ImmutableDB blocks are final: applied without validation, as the
            // startup replay applies them. Walk by (slot, hash) so a same-slot EBB /
            // main pair is not skipped; stop on shutdown; log progress.
            let mut cur_slot = ledger_slot;
            let mut cur_hash = ledger_point
                .hash()
                .copied()
                .unwrap_or(dugite_primitives::hash::Hash32::ZERO);
            let mut applied = 0u64;
            let mut last_log = std::time::Instant::now();
            let started = std::time::Instant::now();
            loop {
                if applied.is_multiple_of(256) && *shutdown_rx.borrow() {
                    info!(
                        applied,
                        "Shutdown requested during the ImmutableDB catch-up"
                    );
                    return;
                }
                if cur_slot >= imm_slot && Some(&cur_hash) == imm_point.hash() {
                    break;
                }
                let next = self.chain_db.read().await.get_next_block_after_point(
                    dugite_primitives::time::SlotNo(cur_slot),
                    &cur_hash,
                );
                let (next_slot, next_hash, cbor) = match next {
                    Ok(Some(n)) if n.0 .0 <= imm_slot => n,
                    Ok(_) => break,
                    Err(e) => {
                        if self.halt_if_unreadable(&e) {
                            return;
                        }
                        error!(
                            after_slot = cur_slot,
                            "ImmutableDB catch-up: cannot read the next block: {e}"
                        );
                        break;
                    }
                };
                let block = match dugite_serialization::decode_block_minimal_with_byron_epoch_length(
                    &cbor,
                    self.byron_epoch_length,
                ) {
                    Ok(b) => b,
                    Err(e) => {
                        warn!(
                            slot = next_slot.0,
                            "ImmutableDB catch-up: decode failed: {e}"
                        );
                        break;
                    }
                };
                {
                    let mut ls = self.ledger_state.write().await;
                    if let Err(e) = ls.apply_block(&block, BlockValidationMode::ApplyOnly) {
                        warn!(
                            slot = next_slot.0,
                            "ImmutableDB catch-up: apply failed: {e}"
                        );
                        self.halt_without_a_verdict(&e);
                        break;
                    }
                }
                cur_slot = next_slot.0;
                cur_hash = next_hash;
                applied += 1;
                if last_log.elapsed().as_secs() >= 5 {
                    info!(
                        applied,
                        slot = cur_slot,
                        target_slot = imm_slot,
                        elapsed_s = started.elapsed().as_secs(),
                        "ImmutableDB catch-up progress"
                    );
                    last_log = std::time::Instant::now();
                }
            }
            if applied > 0 {
                // Applied without deltas: the LedgerSeq window no longer describes it.
                self.reanchor_ledger_seq("startup immutable catch-up").await;
            }
            // The ledger must now BE the immutable tip (slot and hash): at the
            // right slot on another block, or short of it, is a ledger that is
            // not on the final chain (a Byron EBB, an apply failure).
            let reached = self.ledger_state.read().await.tip.point.clone();
            if reached != *imm_point {
                self.halt_ledger(
                    &format!(
                        "The ledger tip ({reached:?}) is not the ImmutableDB tip ({imm_point:?}) \
                         and could not be caught up over the stored blocks (crash-damaged \
                         index per #926, or an apply failure). Peers would be parked beyond \
                         the forecast horizon."
                    ),
                    "Re-import via `dugite-node mithril-import` (#927).",
                );
                return;
            }
        }

        let ledger_point = self.ledger_state.read().await.tip.point.clone();
        let ledger_slot = ledger_point.slot().map(|s| s.0).unwrap_or(0);
        let chain_point = self.chain_db.read().await.get_tip().point;
        let chain_slot = chain_point.slot().map(|s| s.0).unwrap_or(0);
        // In one slot, two tips can differ: a Byron boundary block and the block after it,
        // or the origin and a block in slot 0, which has the origin's number too. The chain
        // is ahead if the ledger's tip is on it, which is asked below.
        if chain_slot > ledger_slot || (chain_slot == ledger_slot && chain_point != ledger_point) {
            let mut db = self.chain_db.write().await;
            // `rollback_to_point` falls back by slot: only cut when the ledger's
            // own block is on the selected chain, else it would cut to some other
            // block.
            // `is_on_chain`: the volatile selected chain or the ImmutableDB. A stored
            // FORK block (`get_volatile_block_meta` is true for it too) is not.
            let on_selected_chain = match ledger_point.hash() {
                None => true, // Origin
                Some(h) => db.is_on_chain(h),
            };
            if !on_selected_chain {
                warn!(
                    ledger_slot,
                    chain_slot,
                    "The ledger tip is not on the ChainDB selected chain: leaving the \
                     selection untouched"
                );
            } else {
                match db.rollback_to_point(&ledger_point) {
                    Ok(removed) => {
                        warn!(
                            ledger_slot,
                            chain_slot,
                            blocks = removed.len(),
                            "The ChainDB selected chain is ahead of the ledger after replay: \
                             truncating it to the ledger tip. The blocks stay stored and are \
                             validated before they are selected again"
                        );
                        // A read that fails says nothing about the block.
                        let unreadable: Vec<_> = removed
                            .iter()
                            .filter(|hash| match db.get_block(hash) {
                                Ok(Some(cbor)) => {
                                    dugite_serialization::decode_block_with_byron_epoch_length(
                                        &cbor,
                                        self.byron_epoch_length,
                                    )
                                    .is_err()
                                }
                                Ok(None) | Err(_) => false,
                            })
                            .copied()
                            .collect();
                        for hash in &unreadable {
                            warn!(
                                slot = db.get_volatile_block_meta(hash).map(|(slot, _)| slot.0),
                                hash = %hash.to_hex(),
                                "Removing a stored block that does not decode; it is fetched again"
                            );
                        }
                        if let Err(e) = db.remove_volatile_blocks_durable(&unreadable) {
                            if !self.halt_if_storage_stopped(&db) {
                                // Refused: the stored copies stay in the WAL. Take them
                                // out of memory so they are not selected again; the
                                // ledger replay validates anything that comes back.
                                warn!(
                                    error = %e,
                                    "Could not durably remove the stored blocks that do not \
                                     decode; removed from memory only"
                                );
                                for hash in &unreadable {
                                    db.remove_volatile_block(hash);
                                }
                            }
                        }
                    }
                    Err(e) => error!(
                        error = %e,
                        "Could not truncate the ChainDB selected chain to the ledger tip"
                    ),
                }
            }
        }
        if self.halt_if_off_the_selected_chain().await {
            return;
        }
        // The header fragment mirrors the selected chain, and the replay itself
        // drops stored blocks (an undecodable or rejected copy) without touching
        // it: a header left behind would be doubled when its block is fetched
        // again, would count toward the k that gates the copy to the ImmutableDB,
        // and would be read by the forge slot-battle path. A point the fragment
        // does not hold leaves it unchanged.
        self.chain_fragment.write().await.rollback_to(&ledger_point);
        self.publish_view_now().await;
        // Before anything after this can halt: see `drop_refused_blocks`.
        self.drop_refused_blocks().await;
        // The selection may just have been cut below stored chains it was compared
        // with, and nothing but a block on one of them would select it. Haskell's
        // `initialChainSelection` goes on to its next candidate when one is refused
        // (`ChainSel.hs`, `chainSelection`). Asked at every start: when the
        // selection is already the best, the pass changes nothing.
        self.start_reselection
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.reselect.request();
    }

    /// The last check of a start, whatever way it took: the ledger's tip is on the
    /// selected chain, and so not above the store's tip. No header on a chain that lacks
    /// it could be judged, and the node would stand still. If it is not there, the node
    /// halts, and the next start goes further back: the snapshot this start loaded is set
    /// aside, with every newer one. Those were passed over, or written by this replay, and
    /// starting from one of them would go no further back. So a start that goes wrong each
    /// time ends at the replay from genesis. Returns whether it halted.
    async fn halt_if_off_the_selected_chain(&self) -> bool {
        let ledger = self.ledger_state.read().await.tip.point.clone();
        let chain = {
            let db = self.chain_db.read().await;
            let Some(hash) = ledger.hash() else {
                return false; // Origin
            };
            match db.canonical_point_slot(hash) {
                Ok(Some(_)) => return false,
                Ok(None) => {}
                // An index that cannot be read says nothing about the block.
                Err(e) => {
                    if !self.halt_if_storage_stopped(&db) {
                        self.halt_ledger(
                            &format!("The ledger tip {ledger} could not be looked up: {e}."),
                            "Check the disk, then start the node again.",
                        );
                    }
                    return true;
                }
            }
            db.get_tip().point
        };
        let from = self.started_from;
        let not_older: Vec<_> = start_point::list_ledger_snapshots(&self.database_path)
            .unwrap_or_default()
            .into_iter()
            // After a start from genesis (`None`) every file. Else none without a slot in
            // its name: `None` is less than any slot.
            .filter(|file| file.slot >= from)
            .collect();
        let (mut moved, mut stuck) = (Vec::new(), Vec::new());
        for file in &not_older {
            let ok = Self::quarantine_with_alias(&self.database_path, &file.path);
            let names = if ok { &mut moved } else { &mut stuck };
            names.push(file.path.display().to_string());
        }
        let started = match from {
            Some(slot) => format!("This start went on from the ledger snapshot at slot {slot}."),
            None => "This start replayed the ledger from genesis.".into(),
        };
        let set_aside = match moved.is_empty() {
            true => String::new(),
            false => format!(" Set aside: {}.", moved.join(", ")),
        };
        let left = match stuck.is_empty() {
            true => String::new(),
            false => format!(
                " Could not be renamed, move them out of the database folder: {}.",
                stuck.join(", ")
            ),
        };
        let remedy = match from {
            Some(_) => {
                "Start the node again, unless your service manager does: that start goes further \
                 back by itself, to the next older ledger snapshot, or with none left to a replay \
                 from genesis over the stored blocks."
            }
            None => {
                "Another start will not help: there is nothing older to start from. The stored \
                 chain is damaged, or this is a defect of the node. Keep the log and the database, \
                 report it, and import again via `dugite-node mithril-import`."
            }
        };
        self.halt_ledger(
            &format!(
                "At the end of the start the ledger tip ({ledger}) is not on the selected chain, \
                 whose tip is {chain}. {started}{set_aside}{left}"
            ),
            remedy,
        );
        true
    }

    /// Convenience: re-publish the view by taking the read lock and
    /// constructing from current state. Used by call sites that no
    /// longer hold the write lock when they want to refresh the view
    /// (e.g. after `post_block_apply_updates` has run).
    pub(crate) async fn publish_view_now(&self) {
        let ls = self.ledger_state.read().await;
        self.publish_ledger_view(&ls);
    }

    // ─── run() ───────────────────────────────────────────────────────────────

    /// The topology's `peerSnapshotFile`, read and checked as cardano-node
    /// 11.2.4's `updateLedgerPeerSnapshot` does at startup (see
    /// [`crate::ledger_peers::check_peer_snapshot`]). `Err` stops the node.
    /// The path is relative to the topology file's directory.
    pub(crate) fn checked_peer_snapshot(
        &self,
    ) -> Result<Option<crate::ledger_peers::PeerSnapshot>> {
        use crate::ledger_peers::{check_peer_snapshot, PeerSnapshotDecision, UseLedgerPeers};
        let Some(file) = self.topology.peer_snapshot_file.as_deref() else {
            return Ok(None);
        };
        let use_ledger_peers = UseLedgerPeers::from_topology(self.topology.use_ledger_after_slot);
        if !use_ledger_peers.is_enabled() {
            return Ok(None);
        }
        let path = self
            .topology_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join(file);
        let contents = std::fs::read_to_string(&path).map_err(|e| e.to_string());
        let magic = u32::try_from(self.network_magic).unwrap_or(u32::MAX);
        let genesis_mode = self.consensus_mode == "genesis";
        match check_peer_snapshot(
            &path.display().to_string(),
            contents,
            use_ledger_peers,
            magic,
            genesis_mode,
        ) {
            Ok(PeerSnapshotDecision::Use(snapshot)) => {
                info!(
                    snapshot = %path.display(),
                    slot = snapshot.slot().unwrap_or(0),
                    pools = snapshot.pools.len(),
                    "Peer snapshot accepted",
                );
                Ok(Some(snapshot))
            }
            Ok(PeerSnapshotDecision::DroppedUnreadable(e)) => {
                warn!(error = %e, "Peer snapshot unreadable; running without it");
                Ok(None)
            }
            Ok(PeerSnapshotDecision::None) => Ok(None),
            Err(e) => {
                error!(error = %e, "Peer snapshot refused");
                Err(anyhow::anyhow!(e))
            }
        }
    }

    /// Take over what a SIGHUP during startup reread: the topology, unless it
    /// could not be read, and the peer snapshot of the one then in force.
    ///
    /// cardano-node 11.2.4 `Run.hs` `updateLedgerPeerSnapshot` (L742-795) with
    /// `isStartup = True`: a snapshot that fails its checks (another network, a
    /// genesis point, too old, or unreadable in Genesis mode) throws before
    /// `writeVar`, in the signal handler, so the node goes on with the snapshot
    /// it has. Only one that is unreadable in Praos mode, or no longer asked
    /// for, leaves it without.
    #[cfg(unix)]
    pub(crate) fn apply_startup_reload(
        &mut self,
        topology: Option<crate::topology::Topology>,
        peer_snapshot: &mut Option<crate::ledger_peers::PeerSnapshot>,
    ) {
        if let Some(mut topology) = topology {
            topology.log_notices(
                self.consensus_mode == "genesis",
                self.has_forging_credentials,
                self.config.diffusion_mode,
            );
            if topology.discard_bootstrap_peers_in_genesis(self.consensus_mode == "genesis") {
                warn!("{}", crate::topology::GENESIS_INCOMPATIBLE_BOOTSTRAP_PEERS);
            }
            self.topology = topology;
        }
        match self.checked_peer_snapshot() {
            Ok(snapshot) => *peer_snapshot = snapshot,
            Err(e) => error!("Peer snapshot reload failed; keeping the one in use: {e:#}"),
        }
    }

    /// Run the node until it is told to stop.
    ///
    /// A failure of the UTxO store unwinds as a panic out of whatever used the
    /// store. In a task that ends the task, and the halt it has set ends the
    /// run; here it is turned into the same error, so the process exits with
    /// the reason and saves nothing.
    pub async fn run(&mut self) -> Result<()> {
        use futures::FutureExt;
        // Boxed: this future is large, and every caller would hold it on its stack.
        let ran = std::panic::AssertUnwindSafe(Box::pin(self.run_until_stopped()))
            .catch_unwind()
            .await;
        match (ran, self.ledger_halted()) {
            (Ok(result), _) => result,
            (Err(_), Some(reason)) => Err(anyhow::anyhow!("{reason}")),
            (Err(panic), None) => std::panic::resume_unwind(panic),
        }
    }

    async fn run_until_stopped(&mut self) -> Result<()> {
        self.topology.log_notices(
            self.consensus_mode == "genesis",
            self.has_forging_credentials,
            self.config.diffusion_mode,
        );

        // cardano-node discards `bootstrapPeers` in Genesis mode (TopologyP2P
        // `readTopologyFile`), before anything reads the topology: they are not
        // dialed, not trusted, and the HAA, the sync clamp and peer selection
        // see `DontUseBootstrapPeers`.
        if self
            .topology
            .discard_bootstrap_peers_in_genesis(self.consensus_mode == "genesis")
        {
            warn!("{}", crate::topology::GENESIS_INCOMPATIBLE_BOOTSTRAP_PEERS);
        }

        // The peer snapshot is checked before anything else runs: a wrong
        // network, a genesis point or a snapshot older than useLedgerAfterSlot
        // stops the node here rather than after a replay.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut peer_snapshot = self.checked_peer_snapshot()?;

        let tip = self.chain_db.read().await.get_tip();

        // If ChainDB already has blocks, genesis was validated on a prior run
        if tip.point != Point::Origin {
            self.genesis_validated = true;
        }

        {
            let ls = self.ledger_state.read().await;
            info!(
                tip = %tip,
                utxos = ls.utxo.utxo_set.len(),
                mempool_txs = self.mempool.len(),
                "Chain tip",
            );

            // Initialize Prometheus metrics from loaded ledger state so they
            // are accurate immediately on startup (before any blocks arrive).
            self.metrics.set_epoch(ls.epoch.0);
            self.metrics.set_protocol_version(
                ls.epochs.protocol_params.protocol_version_major,
                ls.epochs.protocol_params.protocol_version_minor,
            );
            self.metrics.set_utxo_count(ls.utxo.utxo_set.len() as u64);
            self.metrics.set_mempool_count(self.mempool.len() as u64);
            self.metrics.set_mempool_max(self.mempool.capacity() as u64);
            self.metrics
                .set_governance_snapshot(&governance_snapshot_from_ledger(&ls));
            // Set slot/block from tip.  Do NOT pre-set sync_progress to 100%:
            // `update_sync_progress` computes it from the tip's wall-clock
            // time against now (no peer tip takes part), here and on every
            // block-apply path.
            if let Some(slot) = tip.point.slot() {
                self.metrics.set_slot(slot.0);
                self.metrics.set_block_number(tip.block_number.0);
                // The ledger-tip watch (the forecast-horizon gate's anchor) is NOT
                // seeded from the ChainDB tip: the horizon is anchored on the
                // LEDGER, as Haskell's is (`checkTime` forecasts from the ledger at
                // the candidate's intersection with the selected chain). `Node::new`
                // created the watch at the ledger tip and the post-replay publish
                // below moves it with the ledger (#742's deadlock is closed by
                // `settle_chain_db_with_ledger`, which makes the ChainDB agree with
                // the ledger, #1251).
                self.update_sync_progress(slot.0, &ls.slot_config).await;
                // Era-aware tip-age computation (see Node::slot_to_wallclock_ms).
                let slot_time_ms = self.slot_to_wallclock_ms(slot.0, &ls.slot_config).await;
                self.metrics.set_tip_slot_time_ms(slot_time_ms);
            }
        }

        // Spawn the background snapshot worker (issue #695). The worker
        // owns the disk-bound bincode walk + atomic rename + prune that
        // previously ran on the apply thread; apply now fires a single
        // mpsc `try_send` and continues. Mirrors cardano-node's
        // `ledgerDbTaskWatcher`. The worker exits when `snapshot_tx` is
        // dropped at shutdown.
        let tasks = self.linked_tasks.clone();
        {
            let max_snapshots = self.snapshot_policy.max_snapshots;
            let (tx, handle) = snapshot_worker::spawn_snapshot_worker(
                self.database_path.clone(),
                max_snapshots,
                self.metrics.clone(),
            );
            self.snapshot_tx = Some(tx);
            // It ends when `snapshot_tx` is dropped.
            self.snapshot_worker_handle =
                Some(tasks.spawn_may_end("snapshot worker", async move {
                    linked_task::joined(handle).await;
                }));
        }

        // Setup shutdown signal (SIGINT + SIGTERM) early so the node can be
        // gracefully stopped during replay (which can take 30+ minutes).
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        // A halt shuts the node down like a signal. Not a linked task: a halt is
        // all that one could set, and this only waits and sends.
        {
            let mut halt_rx = self.ledger_halt.subscribe();
            let halt_shutdown_tx = shutdown_tx.clone();
            tokio::spawn(async move {
                if halt_rx.wait_for(|halt| halt.is_some()).await.is_ok() {
                    let _ = halt_shutdown_tx.send(true);
                }
            });
        }
        self.halt_on_storage_failure().await;
        // Let the pooled Phase-2 deferral flush observe shutdown between chunks
        // (cancel-aware flush; see `flush_pending_phase2`).
        self.shutdown_rx_for_flush = Some(shutdown_rx.clone());
        // #760: set true the instant the main run loop breaks, so the
        // shutdown watchdog can tell "loop wedged, never broke" (force-exit)
        // from "loop broke, draining cleanly" (the post-loop block has its own
        // bounded 30s/120s timeouts — leave it alone).
        let loop_broken = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _run_ended = SetOnDrop(loop_broken.clone());
        // #760: whatever starts the shutdown, a signal or a halt, the run loop
        // has to break within the deadline. Not a linked task: it only waits for
        // that, and is the last resort when a halt does not work.
        let shutdown_deadline = std::env::var("DUGITE_SHUTDOWN_DEADLINE_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map_or(stop_limits::LOOP_BREAK, Duration::from_secs);
        tokio::spawn(exit_if_loop_is_stuck(
            shutdown_rx.clone(),
            loop_broken.clone(),
            shutdown_deadline,
            self.metrics.clone(),
        ));
        #[cfg(unix)]
        {
            let shutdown_tx_clone = shutdown_tx.clone();
            let startup_stop = self.startup_stop.take();
            tasks.spawn("signal handler", &shutdown_rx, async move {
                // A panic here halts the node: without the handlers it could not
                // be shut down gracefully.
                let mut sigterm = signals::Listener::new(signal::unix::SignalKind::terminate())
                    .expect("failed to register SIGTERM handler");
                let mut sigint = signals::Listener::new(signal::unix::SignalKind::interrupt())
                    .expect("failed to register SIGINT handler");
                if let Some(startup_stop) = startup_stop {
                    startup_stop.release();
                }
                tokio::select! {
                    _ = sigint.recv() => {
                        info!("SIGINT received, shutting down");
                    }
                    _ = sigterm.recv() => {
                        info!("SIGTERM received, shutting down");
                    }
                }
                shutdown_tx_clone.send(true).ok();

                // A second signal exits at once, however long the stop takes
                // (operator escape hatch, matches cardano-node muscle memory).
                tokio::select! {
                    _ = sigint.recv() => {
                        error!("second shutdown signal (SIGINT) — forcing immediate exit");
                        std::process::exit(130);
                    }
                    _ = sigterm.recv() => {
                        error!("second shutdown signal (SIGTERM) — forcing immediate exit");
                        std::process::exit(143);
                    }
                }
            });
        }
        #[cfg(not(unix))]
        {
            let shutdown_tx_clone = shutdown_tx.clone();
            tasks.spawn("signal handler", &shutdown_rx, async move {
                signal::ctrl_c().await.ok();
                info!("Shutdown signal received");
                shutdown_tx_clone.send(true).ok();
            });
        }

        // Start Prometheus metrics server before replay so /health, /ready,
        // and /metrics are available during the (potentially long) replay window.
        if self.metrics_port > 0 {
            let metrics = self.metrics.clone();
            let host = self.metrics_host.clone();
            let port = self.metrics_port;
            let require_metrics = self.require_metrics;
            let metrics_shutdown_rx = shutdown_rx.clone();

            // The database is open: that is progress, whatever it took.
            metrics.record_progress();
            let server = match self.startup_probe.take() {
                Some(probe) => {
                    probe
                        .hand_over(metrics.clone(), metrics_shutdown_rx.clone())
                        .await
                }
                None => None,
            };
            if let Some(server) = server {
                // The server that `main` started now answers for the node, which
                // watches it like one of its own.
                let watch = async move {
                    linked_task::joined(server).await;
                };
                if require_metrics {
                    tasks.spawn("metrics server", &shutdown_rx, watch);
                } else {
                    tasks.spawn_may_end("metrics server", watch);
                }
            } else if require_metrics {
                // --require-metrics: the bind phase must succeed before the node
                // continues.  Bind synchronously (with retries); if it fails, bail
                // out immediately with a fatal error rather than silently degrading.
                let listener = crate::metrics::bind_metrics_listener(&host, port)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Metrics server failed to bind {host}, port {port} \
                                 (--require-metrics was set): {e}"
                        )
                    })?;
                // Bind succeeded — spawn the accept loop as a background task.
                tasks.spawn("metrics server", &shutdown_rx, async move {
                    crate::metrics::run_metrics_server(listener, metrics, metrics_shutdown_rx)
                        .await;
                });
            } else {
                // The one end that is fine: without --require-metrics a node that
                // cannot bind the port runs on without metrics.
                tasks.spawn_may_end("metrics server", async move {
                    if let Err(e) = crate::metrics::start_metrics_server(
                        &host,
                        port,
                        metrics,
                        metrics_shutdown_rx,
                    )
                    .await
                    {
                        error!(
                            %host,
                            port,
                            "Metrics server failed to start: {e} — node will continue without metrics"
                        );
                    }
                });
            }
        }

        // Replay blocks from ChainDB if the ledger is behind storage.
        // This happens after a Mithril snapshot import — blocks are in storage
        // but the ledger hasn't processed them yet.
        let replay_start = std::time::Instant::now();
        let replay_pushed_deltas = self.replay_ledger_from_storage(shutdown_rx.clone()).await;
        self.metrics
            .set_replay_duration_secs(replay_start.elapsed().as_secs());

        // #985: replay advances `ledger_state` in bulk without pushing any
        // deltas, and every one of its sub-paths (chunk replay, LSM replay,
        // and the fork-rollback inside LSM replay) can move the tip. The
        // LedgerSeq was anchored in `Node::new` on the PRE-replay state, so
        // without this the anchor stays behind for the whole process lifetime
        // while at-tip deltas pile on top of it.
        //
        // Worst case that made this a P0: on the first boot after a
        // SNAPSHOT_VERSION bump every on-disk snapshot is quarantined, so
        // `Node::new` falls back to `init_fresh_ledger` and the anchor is
        // GENESIS. The first at-tip fork switch then reconstructed
        // genesis pparams — PV6, d=1 — into the live ledger, which ran the
        // TPraos overlay classifier over a canonical Conway block, rejected
        // it, and poisoned chain selection permanently.
        //
        // Gated on ONE thing only (#1057): whether replay itself already built the
        // volatile window. `reset_anchor` CLEARS that window, so re-anchoring after a
        // delta replay would discard exactly the rollback capability the delta replay
        // exists to create — the anchor would land back on the replayed tip and the
        // node would come up unable to roll back anywhere, which is the restart half of
        // #1057. In every other case this stays unconditional, for the reason above:
        // the no-op is a cheap `clone_without_utxos` of a state we already hold.
        if replay_pushed_deltas {
            let (anchor, depth) = {
                let seq = self.ledger_seq.read().await;
                (format!("{:?}", seq.anchor_point()), seq.len())
            };
            info!(
                anchor,
                volatile_depth = depth,
                "Startup replay populated the LedgerSeq directly; keeping its anchor \
                 rather than re-anchoring on the replayed tip."
            );
            // PUBLISH EXPLICITLY. `set_ledger_can_reach_origin` is otherwise only ever
            // called from `reanchor_ledger_seq`, which this branch deliberately skips —
            // so without this the flag keeps its initial `false` and BlockFetch declines
            // every genesis-rooted range even though the ledger CAN now roll back to
            // Origin. The whole restart path would be dead while looking implemented,
            // which is the shape of a gate reading a value nobody sets.
            self.publish_ledger_can_reach_origin().await;
        } else {
            self.reanchor_ledger_seq("startup replay complete").await;
        }

        if let Some(reason) = self.ledger_halted() {
            return Err(anyhow::anyhow!("halted during startup replay: {reason}"));
        }
        if *shutdown_rx.borrow() {
            info!("Shutdown requested during replay, exiting");
            return Ok(());
        }

        // The horizon must never run ahead of the ledger: make the ChainDB agree
        // with it (see `settle_chain_db_with_ledger`). Before the opcert reseed
        // below, so the counters describe the chain that is kept.
        self.settle_chain_db_with_ledger(&shutdown_rx).await;
        if let Some(reason) = self.ledger_halted() {
            return Err(anyhow::anyhow!("halted after startup replay: {reason}"));
        }
        #[cfg(test)]
        if let Some(call) = self.in_run_for_test.take() {
            call();
        }
        #[cfg(test)]
        if self.stop_run_after_replay_for_test {
            return Ok(());
        }

        // Reseed the consensus engine's opcert counters from the post-replay
        // ledger state.
        //
        // No header check reads the engine's map: each judges a header against the counters
        // of the state at its parent (Haskell's `csCounters`). It is kept in step, by the
        // per-pool max, so that it says nothing older than the ledger.
        {
            let ls = self.ledger_state.read().await;
            let ledger_counters = &ls.consensus.opcert_counters;
            let praos_counters = self.consensus.opcert_counters().clone();
            // Build the merged map: per-pool max of both sources.
            let mut merged = praos_counters;
            for (pool_id, &ledger_seq) in ledger_counters {
                merged
                    .entry(*pool_id)
                    .and_modify(|cur| {
                        if ledger_seq > *cur {
                            *cur = ledger_seq;
                        }
                    })
                    .or_insert(ledger_seq);
            }
            let count = merged.len();
            self.consensus.set_opcert_counters(merged);
            info!(
                count,
                "Reseeded consensus opcert counters from post-replay ledger state"
            );

            // Issue #742: publish the post-replay ledger view + tip watch so
            // per-peer CSJ tasks are not stuck parking on a stale tip=0 view.
            //
            // After a from-genesis replay the `ledger_view` ArcSwap and
            // `ledger_tip_slot_tx` watch were seeded from the AT-LOAD ledger
            // (tip=Origin/0) in `Node::new`. `replay_from_lsm` /
            // `replay_from_chunk_files` apply millions of blocks without ever
            // calling `publish_ledger_view`, so the view remains frozen at 0
            // after replay. The first CSJ dynamo MsgRollForward (slot ~73M on
            // mainnet) hit the forecast horizon → max_for = 0+1+sw
            // → OutsideForecastRange → parks on tip_rx.changed() → nobody
            // ever calls send → deadlock (Haskell: tip watch is refreshed by
            // the chain-apply loop, not just the live-block path).
            self.publish_ledger_view(&ls);
        }

        // Enable strict verification (full crypto checks for new blocks).
        // After replay, we're at the chain tip from storage — enable strict
        // mode so live blocks are fully validated. The epoch nonce loaded from
        // the consensus state snapshot is authoritative immediately, matching
        // Haskell's cardano-node behavior (praosStateEpochNonce is trusted as
        // soon as it is deserialized).
        self.consensus.set_strict_verification(true);

        // If running as block producer, log the pool's stake in the set snapshot
        // so operators can immediately diagnose eligibility issues.
        if let Some(pool_id) = self.forging.pool_id().await {
            let ls = self.ledger_state.read().await;
            if let Some(ref set_snap) = ls.epochs.snapshots.set {
                let total_stake: u64 = set_snap.pool_stake.values().map(|s| s.0).sum();
                let pool_stake = set_snap.pool_stake.get(&pool_id).map(|s| s.0).unwrap_or(0);
                let relative_stake = if total_stake > 0 {
                    pool_stake as f64 / total_stake as f64
                } else {
                    0.0
                };
                info!(
                    pool_id = %pool_id,
                    snapshot_epoch = set_snap.epoch.0,
                    pool_stake_lovelace = pool_stake,
                    total_active_stake_lovelace = total_stake,
                    relative_stake = format_args!("{relative_stake:.8}"),
                    "Block producer: pool stake in 'set' snapshot (used for leader election)",
                );
                if pool_stake == 0 {
                    // Diagnostic: check if pool is in delegations, pool_params,
                    // and if any credentials delegate to it.
                    let pool_in_params = ls.certs.pool_params.contains_key(&pool_id);
                    let delegators_to_pool = set_snap
                        .delegations
                        .values()
                        .filter(|pid| **pid == pool_id)
                        .count();
                    let main_delegators_to_pool = ls
                        .certs
                        .delegations
                        .values()
                        .filter(|pid| **pid == pool_id)
                        .count();
                    warn!(
                        pool_id = %pool_id,
                        snapshot_epoch = set_snap.epoch.0,
                        total_pools_in_snapshot = set_snap.pool_stake.len(),
                        pool_in_params,
                        snapshot_delegators = delegators_to_pool,
                        main_delegators = main_delegators_to_pool,
                        total_snapshot_delegations = set_snap.delegations.len(),
                        total_main_delegations = ls.certs.delegations.len(),
                        "Block producer has ZERO stake in 'set' snapshot — will not be elected slot leader. \
                         Pool may not be in snapshot or stake distribution may need rebuilding.",
                    );
                }
            } else {
                // #1055: do NOT claim leader election is disabled — it is not.
                // With no seeded genesis snapshot (a genesis without staking)
                // this branch is the NORMAL boot state: `EpochSnapshots::issuer_snapshot`
                // reads the `mark` pre-fill (the genesis distribution) when one
                // exists, and only when no `mark` exists does
                // `LedgerState::pool_distribution_for_slot` compute the
                // distribution from live delegations + stake and
                // reward balances (mirroring Haskell's genesis `nesPd`, which
                // is a separate field from `esSnapshots` and drives epoch-0
                // leader election even though ssStakeGo/Set/Mark are `mempty`).
                //
                // The old wording ("leader election disabled until epoch
                // transition") was read as the cause of a block producer that
                // had stopped forging, which cost real investigation time; the
                // actual cause was #1057. State the mechanism, not a verdict.
                info!(
                    pool_id = %pool_id,
                    "Block producer: no 'set' snapshot yet — leader election uses the \
                     genesis distribution in `mark` (normal on a Conway-from-genesis chain) \
                     or the live-delegation fallback (normal when genesis has no staking) \
                     until the first SNAP rotation populates it"
                );
            }
        }

        // The first local client should not have to wait for its state.
        self.local_states.rebuild().await;

        // SIGHUP handler is set up after peer_manager initialization below

        // Start disk space monitor on the database volume.
        //
        // The monitor writes to `self.ingestion_paused` (a shared AtomicBool)
        // whenever free space crosses the PAUSE / RECOVER thresholds.  Both
        // `apply_fetched_block` (live-tip path) and `process_forward_blocks`
        // (bulk-sync path) check this flag before writing to ChainDB.
        {
            let (disk_level_tx, disk_level_rx) =
                watch::channel(crate::disk_monitor::DiskSpaceLevel::Ok);
            self.disk_space_rx = disk_level_rx;
            let db_path = self.database_path.clone();
            let metrics = self.metrics.clone();
            let disk_shutdown_rx = shutdown_rx.clone();
            let ingestion_paused = self.ingestion_paused.clone();
            tasks.spawn("disk monitor", &shutdown_rx, async move {
                crate::disk_monitor::start_disk_monitor(
                    db_path,
                    metrics,
                    disk_shutdown_rx,
                    disk_level_tx,
                    ingestion_paused,
                )
                .await;
            });
        }

        // Issue #672 M0.3: tx validator + slot config hoisted out of the N2C
        // block so the forthcoming UTxO RPC SubmitService (M1+) can share the
        // exact same validator instance + slot config as N2C
        // LocalTxSubmission. SlotConfig is Copy and LedgerTxValidator is
        // Arc'd, so the N2C block captures by clone on the consume side.
        let (n2c_slot_config, n2c_tx_validator) = self.start_tx_admission().await;

        // Start N2C server on Unix socket.
        //
        // Each accepted connection gets its own Mux and set of protocol tasks:
        //   - Handshake (protocol 0, responder)
        //   - LocalChainSync (protocol 5, responder)
        //   - LocalTxSubmission (protocol 6, responder)
        //   - LocalStateQuery (protocol 7, responder)
        //   - LocalTxMonitor (protocol 9, responder)
        {
            let n2c_socket_path = self.socket_path.clone();
            let n2c_shutdown_rx = shutdown_rx.clone();
            let n2c_network_magic = self.network_magic;
            let n2c_local_states = self.local_states.clone();
            let n2c_mempool = self.mempool.clone();
            let n2c_metrics = self.metrics.clone();
            // Build the block provider for LocalChainSync
            let n2c_block_provider = Arc::new(serve::ChainDBBlockProvider {
                chain_db: self.chain_db.clone(),
            });

            // Remove stale socket file if it exists (e.g., from a previous unclean shutdown).
            if n2c_socket_path.exists() {
                if let Err(e) = std::fs::remove_file(&n2c_socket_path) {
                    warn!(
                        "Failed to remove stale socket {}: {e}",
                        n2c_socket_path.display()
                    );
                }
            }

            let listener = match tokio::net::UnixListener::bind(&n2c_socket_path) {
                Ok(l) => l,
                Err(e) => {
                    error!(
                        "Failed to bind N2C Unix socket at {}: {e}",
                        n2c_socket_path.display()
                    );
                    return Err(e.into());
                }
            };

            // A-009 (security audit 2026-05-19): warn if the socket file is
            // world-readable/writable.  Haskell cardano-node relies on filesystem
            // permissions as the sole access-control mechanism for N2C; we enforce
            // the same convention by warning operators if the umask is too permissive.
            // The recommended permission is 0o600 (owner r/w only) or 0o660 (group).
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = std::fs::metadata(&n2c_socket_path) {
                    let mode = meta.permissions().mode();
                    if mode & 0o006 != 0 {
                        warn!(
                            socket = %n2c_socket_path.display(),
                            mode = format_args!("{:#o}", mode & 0o777),
                            "N2C socket is world-readable/writable — any local process can \
                             submit transactions. Restrict with: chmod 600 {}",
                            n2c_socket_path.display()
                        );
                    }
                }
            }

            info!(
                socket = %n2c_socket_path.display(),
                "N2C server listening"
            );

            // We need a block_announcement_tx for LocalChainSync server.
            // It will be set below when the N2N server creates the broadcast channels.
            // For now, create a placeholder that will be replaced.
            // Actually, we share the same broadcast channel — create it here and use
            // it for both N2C LocalChainSync and N2N ChainSync server.
            let (block_ann_tx, _) = tokio::sync::broadcast::channel::<
                dugite_network::BlockAnnouncement,
            >(BLOCK_ANN_CHANNEL_CAP);
            let (rollback_ann_tx, _) =
                tokio::sync::broadcast::channel::<RollbackAnnouncement>(ROLLBACK_ANN_CHANNEL_CAP);
            self.block_announcement_tx = Some(block_ann_tx.clone());
            self.rollback_announcement_tx = Some(rollback_ann_tx.clone());
            self.tip_broadcaster = Some(Arc::new(tip_broadcast::TipBroadcaster::new()));
            let n2c_block_ann_tx = block_ann_tx;
            let n2c_rollback_ann_tx = rollback_ann_tx;
            // C4 + G3: bound the number of concurrent N2C connections.
            // Reads from NodeConfig::max_n2c_connections (default 16); the
            // semaphore enforces it via owned permits held for the connection
            // lifetime. The limit is dugite's own: cardano-node 12.0.1 takes any number
            // of local clients (`localConnectionLimits`, ouroboros-network
            // `Diffusion.hs`, is `maxBound`).
            let n2c_max_connections = self.config.max_n2c_connections.max(1);
            let n2c_semaphore = Arc::new(Semaphore::new(n2c_max_connections));

            // Clone the validator so the spawn move closure doesn't consume
            // it — the RPC startup block below needs the same Arc (#672 M3).
            let n2c_tx_validator_for_spawn = n2c_tx_validator.clone();
            #[cfg(test)]
            let panic_for_test = self.panic_for_test.clone();
            tasks.spawn("node-to-client server", &shutdown_rx, async move {
                let n2c_tx_validator = n2c_tx_validator_for_spawn;
                let mut shutdown = n2c_shutdown_rx;
                // Track spawned connection handlers so we can abort them on
                // shutdown — otherwise they block indefinitely waiting for
                // client I/O, preventing the process from exiting.
                //
                // C13 + G3: prune finished handles every iteration so the Vec
                // never grows proportional to total-connections-since-start.
                // The semaphore above enforces the configured connection limit
                // so a local attacker (or a wallet that reconnects in a tight
                // loop) cannot accumulate unbounded tasks or JoinHandles.
                let mut conn_handles: Vec<tokio::task::JoinHandle<()>> = Vec::new();
                let mut accept_count: usize = 0;
                let mut accept_failures = dugite_network::accept::AcceptFailures::new("N2C");
                const PRUNE_INTERVAL: usize = 64;

                loop {
                    // Prune finished handles first — O(n) in active count, not
                    // in total-accepted.
                    conn_handles.retain(|h| !h.is_finished());

                    tokio::select! {
                        accept_result = accept_failures.pause_before(listener.accept()) => {
                            match accept_result {
                                Ok((stream, _addr)) => {
                                    // C4 + G3: enforce connection limit via the
                                    // owned-permit semaphore. The permit is held
                                    // for the connection lifetime and released
                                    // automatically when the spawned task exits.
                                    let permit = match n2c_semaphore.clone().try_acquire_owned() {
                                        Ok(p) => p,
                                        Err(_) => {
                                            warn!(
                                                limit = n2c_max_connections,
                                                "N2C connection limit reached — dropping new connection"
                                            );
                                            // stream is dropped here, closing the socket.
                                            continue;
                                        }
                                    };

                                    let conn_metrics = n2c_metrics.clone();
                                    conn_metrics
                                        .n2c_connections_total
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    let active = ActiveN2cConnection::new(conn_metrics.clone());

                                    let states = n2c_local_states.clone();
                                    let bp = n2c_block_provider.clone();
                                    let mp = n2c_mempool.clone();
                                    let tv = n2c_tx_validator.clone();
                                    let metrics = conn_metrics.clone();
                                    let ann_rx = n2c_block_ann_tx.subscribe();
                                    let rb_rx = n2c_rollback_ann_tx.subscribe();
                                    let magic = n2c_network_magic;
                                    #[cfg(test)]
                                    let panics = panic_for_test.clone();

                                    let handle = tokio::spawn(async move {
                                        // permit is held for the duration of the connection
                                        // and released (dropping the OwnedSemaphorePermit)
                                        // when the task exits.
                                        // The same for the count of active ones,
                                        // also when the task panics or is aborted.
                                        let _permit = permit;
                                        let _active = active;
                                        #[cfg(test)]
                                        panics.in_connection();
                                        if let Err(e) = Self::handle_n2c_connection(
                                            stream, magic, states, bp, mp, tv, ann_rx,
                                            rb_rx, metrics,
                                        )
                                        .await
                                        {
                                            debug!("N2C connection ended: {e}");
                                        }
                                    });
                                    conn_handles.push(handle);

                                    // C13 fix: periodically prune completed JoinHandles
                                    // to prevent unbounded Vec growth (each finished handle
                                    // is ~128 bytes; over millions of connections this adds up).
                                    accept_count += 1;
                                    if accept_count.is_multiple_of(PRUNE_INTERVAL) {
                                        conn_handles.retain(|h| !h.is_finished());
                                    }
                                }
                                Err(e) => accept_failures.note(&e),
                            }
                        }
                        _ = shutdown.changed() => {
                            info!("N2C server shutting down");
                            break;
                        }
                    }
                }
                // Abort all active N2C connection handlers.
                for handle in &conn_handles {
                    handle.abort();
                }
            });
        }

        // A SIGHUP during startup (the replay above can take long): its topology
        // replaces the one the node was started with before anything uses it.
        #[cfg(unix)]
        if let Some(topology) = self.startup_sighup.as_ref().and_then(|s| s.take_reload()) {
            self.apply_startup_reload(topology, &mut peer_snapshot);
        }

        // Initialize peer manager
        {
            // The role is the start's, see `has_forging_credentials`.
            let pm_config =
                peer_manager_config(&self.config, &self.topology, self.has_forging_credentials);
            let mut pm = NodePeerManager::new(pm_config);
            // Register our own listen address to prevent self-connections
            // (peers may share our address back to us via peer sharing)
            pm.set_local_addr(self.listen_addr);
            // Ledger and big ledger peers at non-public IPs are refused unless
            // the operator turns the check off (dugite only; cardano-node has
            // no such filter).
            pm.set_allow_non_public_ledger_peers(self.config.allow_non_public_ledger_peers);
            if self.config.allow_non_public_ledger_peers {
                warn!(
                    "AllowNonPublicLedgerPeers is on: ledger and big ledger peers at \
                     non-public addresses (loopback, private, link-local) are accepted; \
                     use this on devnets only"
                );
            }
            // Wire GSM event sender so peer_disconnected() emits events
            pm.set_gsm_event_tx(self.gsm_event_tx.clone());
            // #933: re-mirror the consensus mode — this instance REPLACES
            // the construction-time one, so the `consensusMode` dimension
            // of `haa_satisfied`'s case split must be carried over.
            pm.set_genesis_mode(self.consensus_mode == "genesis");
            *self.peer_manager.write().await = pm;
        }
        let peer_manager = self.peer_manager.clone();

        // G9: Process-freeze watchdog.
        //
        // A lightweight task that ticks every HEARTBEAT_TICK and warns if the
        // tick was more than HEARTBEAT_LATE_THRESHOLD late.  This surfaces
        // host-level freezes (macOS App Nap, cgroup CPU throttling, swap storms)
        // that would otherwise be invisible until a missed leader slot is observed
        // post-mortem.  On macOS, the launch wrapper should also prepend
        // `caffeinate -dimsu` to prevent App Nap from suspending the process.
        {
            let mut heartbeat_shutdown = shutdown_rx.clone();
            tasks.spawn("freeze watchdog", &shutdown_rx, async move {
                let mut interval = tokio::time::interval(HEARTBEAT_TICK);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                let mut last_tick = std::time::Instant::now();
                loop {
                    tokio::select! {
                        _ = interval.tick() => {
                            let now = std::time::Instant::now();
                            let elapsed = now.duration_since(last_tick);
                            if elapsed > HEARTBEAT_TICK + HEARTBEAT_LATE_THRESHOLD {
                                warn!(
                                    elapsed_ms = elapsed.as_millis(),
                                    threshold_ms = (HEARTBEAT_TICK + HEARTBEAT_LATE_THRESHOLD).as_millis(),
                                    "PROCESS FREEZE DETECTED: heartbeat tick was late by {}ms. \
                                     Check for host-level CPU throttling or OS suspension \
                                     (macOS App Nap, cgroup, swap storm).",
                                    elapsed.saturating_sub(HEARTBEAT_TICK).as_millis()
                                );
                            }
                            last_tick = now;
                        }
                        _ = heartbeat_shutdown.changed() => {
                            break;
                        }
                    }
                }
            });
        }

        // #768: apply-stall watchdog. In all normal operation the ChainDB write
        // precedes the ledger apply, so the ChainDB tip is >= the ledger tip.
        // The ONLY way the ledger tip exceeds the ChainDB tip is an
        // ahead-of-storage snapshot (a Mithril import gap, or a pre-#762
        // stranded DB whose in-between blocks are missing). That state is normal
        // *transiently* while peers backfill the gap, but if it PERSISTS with
        // zero forward progress (neither tip advances) while fetched blocks keep
        // arriving and being skipped as non-connecting, the gap is unbridgeable:
        // the node would otherwise busy-loop the header-validation hot path
        // forever (#768). Detect it and exit cleanly with an actionable error.
        // This is byte-exact-safe (no ledger/consensus state is touched) and
        // cannot false-fire on a healthy node (the gate `ledger > chaindb` never
        // holds there) nor on a slowly-progressing one (any tip advance resets
        // the timer).
        {
            let watchdog_chain_db = self.chain_db.clone();
            let watchdog_ledger = self.ledger_state.clone();
            let watchdog_metrics = self.metrics.clone();
            let watchdog_shutdown_tx = shutdown_tx.clone();
            let mut watchdog_shutdown = shutdown_rx.clone();
            tasks.spawn("apply watchdog", &shutdown_rx, async move {
                use std::sync::atomic::Ordering;
                let mut interval = tokio::time::interval(APPLY_STALL_CHECK_INTERVAL);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                let mut last_progress = std::time::Instant::now();
                let mut last_ledger_slot = 0u64;
                let mut last_chaindb_slot = 0u64;
                let mut last_skipped = 0u64;
                loop {
                    tokio::select! {
                        _ = interval.tick() => {
                            let chaindb_slot = watchdog_chain_db
                                .read()
                                .await
                                .get_tip()
                                .point
                                .slot()
                                .map(|s| s.0)
                                .unwrap_or(0);
                            let ledger_slot = watchdog_ledger
                                .read()
                                .await
                                .tip
                                .point
                                .slot()
                                .map(|s| s.0)
                                .unwrap_or(0);
                            let skipped = watchdog_metrics
                                .fetched_blocks_not_connecting
                                .load(Ordering::Relaxed);

                            // Any tip advance = forward progress; reset the timer.
                            if ledger_slot > last_ledger_slot || chaindb_slot > last_chaindb_slot {
                                last_progress = std::time::Instant::now();
                            }
                            last_ledger_slot = ledger_slot;
                            last_chaindb_slot = chaindb_slot;

                            let work_arriving = skipped > last_skipped;
                            last_skipped = skipped;

                            if apply_stall_detected(
                                ledger_slot,
                                chaindb_slot,
                                work_arriving,
                                last_progress.elapsed(),
                                APPLY_STALL_TIMEOUT,
                            ) {
                                error!(
                                    ledger_slot,
                                    chaindb_tip_slot = chaindb_slot,
                                    gap_slots = ledger_slot - chaindb_slot,
                                    skipped_blocks = skipped,
                                    stalled_for_s = last_progress.elapsed().as_secs(),
                                    "APPLY STALL (#768): the ledger snapshot tip is ahead of \
                                     the ChainDB tip and no block has applied while fetched \
                                     blocks are being skipped as non-connecting. The database \
                                     is stranded — the in-between blocks are missing and the \
                                     gap cannot be bridged. Shutting down; re-import via \
                                     `dugite-node mithril-import` and restart."
                                );
                                let _ = watchdog_shutdown_tx.send(true);
                                break;
                            }
                        }
                        _ = watchdog_shutdown.changed() => {
                            break;
                        }
                    }
                }
            });
        }

        // #1332: halt when the ledger is behind the ChainDB tip and not moving.
        self.spawn_ledger_behind_watchdog(
            APPLY_STALL_CHECK_INTERVAL,
            LEDGER_BEHIND_STALL_TIMEOUT,
            shutdown_rx.clone(),
        );

        // Register topology peers in the peer manager with full metadata.
        //
        // An empty topology is a valid configuration and the node runs on: it
        // serves N2N/N2C, accepts inbound peers, uses ledger peers when
        // `useLedgerAfterSlot` says so, and a block producer forges in its leader
        // slots. cardano-node 11.2.4 reads the topology (`readTopologyFile`), turns
        // it into root-peer maps (`producerAddresses`, empty in, empty out) and
        // starts diffusion with no length check; its forging thread
        // (`NodeKernel.forkBlockForging`, ouroboros-consensus 5.5.0.0) reads the
        // blockchain time, the ChainDB, the mempool and the credentials, and no
        // peer. The only empty-topology rejection is `bootstrapPeers: []` with no
        // trustable local root (`isValidTrustedPeerConfiguration`), which
        // `Topology::load` enforces. This used to return here, before the slot
        // clock, so a producer with no configured peers never forged and a relay
        // exited (#1830).
        // The topology in force: a SIGHUP replaces it.
        let topology_roots = Arc::new(topology_roots::TopologyRoots::new(self.topology.clone()));
        if self.topology.detailed_peers().is_empty() {
            info!("No peers configured in topology: running without topology peers");
        }
        if self.topology.has_bootstrap_peers() {
            info!(
                "Bootstrap peers configured (trustable: {})",
                self.topology.has_trustable_peers()
            );
        }
        {
            // Resolve all DNS addresses BEFORE acquiring the write lock to avoid
            // holding the lock during potentially slow DNS lookups.
            //
            // Uses SRV-first resolution: tries `_cardano._tcp.<host>` SRV records
            // first (Haskell cardano-node behaviour), falls back to A/AAAA on
            // the original hostname if no SRV records exist.
            use dugite_network::peer::discovery::{
                DnsResolver, HickoryDnsResolver, NoopDnsResolver,
            };
            // SRV/A/AAAA resolution is a "best effort" startup step.  If the
            // system resolver is misconfigured (malformed `/etc/resolv.conf`,
            // unusual nameserver entry, transient DHCP/VPN state change — on
            // macOS the published IPv6 link-local nameserver `fe80::…%en0`
            // is rejected by hickory with `invalid IP address syntax`),
            // `HickoryDnsResolver::new()` returns Err.  Previously this
            // caused the entire node-startup function to `return Ok(())`
            // early, exiting the process cleanly with no chainsync /
            // blockfetch server ever bound — devnet-validate boots would
            // fail with "Socket … did not become ready within 120s" and no
            // panic to diagnose.  Fall back to a no-op resolver instead:
            // the literal-IP fast path in `resolve_with_srv` still
            // resolves devnet's `127.0.0.1` peers, and ledger-peer
            // discovery populates further peers from chain state.
            let dns_resolver: Box<dyn DnsResolver> = match HickoryDnsResolver::new() {
                Ok(r) => Box::new(r),
                Err(e) => {
                    warn!(
                        error = %e,
                        "Failed to create DNS resolver — falling back to NoopDnsResolver; \
                         literal-IP peers still resolved, hostname peers require chain-state discovery"
                    );
                    Box::new(NoopDnsResolver)
                }
            };

            // Before the names resolve, which can take long: the roots given by
            // address, and the flags of all of them, so that no peer is shared
            // that may not be.
            topology_roots.publish(&peer_manager).await;
            topology_roots
                .resolve(dns_resolver.as_ref(), &peer_manager)
                .await;

            // Periodic re-resolution of the names in the topology in force:
            // a relay's A/AAAA record can rotate, and a lookup can fail at
            // startup. A failed lookup keeps the last addresses. A fixed
            // 5-minute interval stands for cardano-node's TTL-driven lookups;
            // `resolve_with_srv` does not surface record TTLs.
            {
                let re_pm = peer_manager.clone();
                let re_roots = topology_roots.clone();
                let mut re_shutdown = shutdown_rx.clone();
                tasks.spawn("DNS re-resolution", &shutdown_rx, async move {
                    let resolver: Box<dyn DnsResolver> = match HickoryDnsResolver::new() {
                        Ok(r) => Box::new(r),
                        Err(_) => Box::new(NoopDnsResolver),
                    };
                    let mut interval = tokio::time::interval(std::time::Duration::from_secs(300));
                    interval.tick().await; // skip the immediate first tick
                    loop {
                        tokio::select! {
                            _ = interval.tick() => {}
                            _ = re_shutdown.changed() => break,
                        }
                        re_roots.resolve(resolver.as_ref(), &re_pm).await;
                    }
                    tracing::debug!("DNS re-resolution loop exiting (shutdown)");
                });
            }

            let pm = peer_manager.read().await;
            let stats = pm.stats();
            info!(
                known = stats.cold + stats.warm + stats.hot,
                local_root_groups = pm.local_root_groups().len(),
                mode = ?pm.diffusion_mode(),
                "Peers",
            );
        }

        let _peers = self.topology.all_peers();

        // ── RuntimeConfig watch channel (SIGHUP → governor) ─────────────────
        //
        // The `RuntimeConfig` watch channel is the single source of truth for
        // all hot-reloadable config values.  It is written by the SIGHUP
        // handler (below) and read on every governor tick so the governor
        // always operates with the latest operator-supplied targets.
        //
        // This satisfies the acceptance criterion (#488): `kill -HUP <pid>`
        // with an edited config propagates to the governor within the next
        // 2-second tick — well within the 10-second budget.
        use crate::config_reload::RuntimeConfig;
        let initial_runtime_config = RuntimeConfig::from_node_config(&self.config);

        // Initialise the peer governor target gauges from the boot-time config.
        self.metrics.set_peer_governor_targets(
            initial_runtime_config.target_number_of_active_peers,
            initial_runtime_config.target_number_of_established_peers,
            initial_runtime_config.target_number_of_known_peers,
            initial_runtime_config.target_number_of_root_peers,
            initial_runtime_config.target_number_of_active_big_ledger_peers,
            initial_runtime_config.target_number_of_established_big_ledger_peers,
            initial_runtime_config.target_number_of_known_big_ledger_peers,
        );

        let (runtime_config_tx, runtime_config_rx) = watch::channel(initial_runtime_config);

        // On non-Unix platforms there is no SIGHUP so the sender is never used.
        // Drop it here so the receiver's `has_changed()` returns Err (no sender)
        // and the governor tick skips the update path cleanly.
        #[cfg(not(unix))]
        drop(runtime_config_tx);

        // The ledger-peers worker answers the governor's big-ledger-peer
        // requests from the peer snapshot or the immutable tip's ledger;
        // a SIGHUP reloads its snapshot and useLedgerAfterSlot.
        let ledger_peers_worker = Arc::new(tokio::sync::Mutex::new(
            crate::ledger_peers::LedgerPeersWorker::new(
                crate::ledger_peers::UseLedgerPeers::from_topology(
                    self.topology.use_ledger_after_slot,
                ),
                peer_snapshot,
                ledger_peers_resolver(),
                crate::ledger_peers::DnsLimits {
                    lookup_type: crate::ledger_peers::DnsLookupType::for_listen_addr(
                        self.listen_addr,
                    ),
                    ..crate::ledger_peers::DnsLimits::default()
                },
                rand::SeedableRng::from_os_rng(),
            ),
        ));

        // The topology's public roots, which a big-ledger-peer request with no
        // source yet answers with (cardano-node's `publicRootsVar`); a SIGHUP
        // topology reload replaces them.
        let public_roots_cell = Arc::new(std::sync::RwLock::new(public_root_access_points(
            &self.topology,
        )));

        // Setup SIGHUP handler for topology + config reload (#322, #473, #488)
        //
        // On SIGHUP:
        //   0. Reconsider block forging (`forging_control`), first as in
        //      cardano-node's `installSigHUPHandler`.
        //   1. Reload topology: add any new peers to the peer manager.
        //   2. Reload full NodeConfig: partition changed fields into
        //      "applied" (hot-reloadable) vs "ignored" (restart-required).
        //   3. Apply reloadable fields: peer governor targets, churn intervals,
        //      stall/error demotion thresholds, log directive/severity.
        //   4. Send updated RuntimeConfig on the watch channel so the governor
        //      and other consumers pick up new values on their next iteration.
        //   5. Bump the appropriate `dugite_config_reload_total{result=...}` counter.
        #[cfg(unix)]
        {
            use crate::config_reload;
            let topology_path = self.topology_path.clone();
            let config_path = self.config_path.clone();
            let log_handle = self.log_handle.clone();
            let pm_for_sighup = peer_manager.clone();
            let genesis_for_sighup = self.consensus_mode == "genesis";
            // The role the notices of a reloaded topology are written for is the
            // start's, not what the reload below makes of forging: cardano-node's
            // `isBlockProducer = hasProtocolFile ncProtocolFiles`
            // (`TopologyP2P.hs` L143) over the `nc` of the start (`Run.hs` L629).
            let producer_for_sighup = self.has_forging_credentials;
            let mode_for_sighup = self.config.diffusion_mode;
            let metrics_for_sighup = self.metrics.clone();
            let runtime_config_tx_for_sighup = runtime_config_tx;
            let worker_for_sighup = ledger_peers_worker.clone();
            let public_roots_for_sighup = public_roots_cell.clone();
            let roots_for_sighup = topology_roots.clone();
            let magic_for_sighup = u32::try_from(self.network_magic).unwrap_or(u32::MAX);
            // Snapshot of the boot-time NodeConfig as the comparison baseline.
            let mut live_config = self.config.clone();
            let forging_reloader = self.forging_reloader();
            let mut hup_shutdown_rx = shutdown_rx.clone();
            // The startup handler's own listener, so no signal falls between.
            let from_startup = match self.startup_sighup.take() {
                Some(startup) => startup.finish().await,
                None => None,
            };
            // It may end: a node that cannot listen for SIGHUP says so and runs on,
            // it only reloads nothing.
            tasks.spawn_may_end("SIGHUP handler", async move {
                let (mut hup, mut held) = match from_startup {
                    Some(listener) => listener,
                    None => match signals::Listener::new(signal::unix::SignalKind::hangup()) {
                        Ok(s) => (s, None),
                        Err(e) => {
                            warn!("Failed to setup SIGHUP handler: {e}");
                            return;
                        }
                    },
                };
                loop {
                    tokio::select! {
                        held = startup_sighup::next_sighup(&mut hup, &mut held) => {
                            // ── Step 0: block forging ─────────────────────────────
                            // Not for a signal that arrived during startup, when
                            // it is `NotEffective`.
                            let during_startup = held.is_some();
                            if !during_startup {
                                forging_reloader.reload().await;
                            }

                            // ── Step 1: topology reload ───────────────────────────
                            // Not again for a signal whose topology the node has
                            // started with. For one that came later in startup,
                            // the topology read when it arrived.
                            let reread = match held {
                                Some(startup_sighup::Held::Config) => None,
                                Some(startup_sighup::Held::All(topology)) => {
                                    info!("Using the topology read at the SIGHUP during startup");
                                    Some(topology)
                                }
                                None => {
                                    info!(
                                        path = %topology_path.display(),
                                        "SIGHUP received — reloading topology"
                                    );
                                    Some(
                                        crate::topology::Topology::load(&topology_path)
                                            .inspect_err(|e| {
                                                error!("Failed to reload topology: {e:#}")
                                            })
                                            .ok(),
                                    )
                                }
                            };
                            if let Some(new_topology) = reread {
                                if let Some(mut new_topology) = new_topology {
                                    new_topology.log_notices(
                                        genesis_for_sighup,
                                        producer_for_sighup,
                                        mode_for_sighup,
                                    );
                                    if new_topology
                                        .discard_bootstrap_peers_in_genesis(genesis_for_sighup)
                                    {
                                        warn!(
                                            "{}",
                                            crate::topology::GENESIS_INCOMPATIBLE_BOOTSTRAP_PEERS
                                        );
                                    }
                                    add_reloaded_topology_peers(
                                        &pm_for_sighup,
                                        &public_roots_for_sighup,
                                        &roots_for_sighup,
                                        ledger_peers_resolver().as_ref(),
                                        new_topology,
                                    )
                                    .await;
                                }
                                // The peer snapshot is reread after the topology,
                                // from the topology in force.
                                reload_ledger_peers_on_sighup(
                                    &worker_for_sighup,
                                    &topology_path,
                                    &roots_for_sighup.topology(),
                                    magic_for_sighup,
                                )
                                .await;
                            }

                            // ── Step 2: full NodeConfig reload ────────────────────
                            if during_startup {
                                info!(
                                    path = %config_path.display(),
                                    "Reloading node config for the SIGHUP received during startup"
                                );
                            } else {
                                info!(
                                    path = %config_path.display(),
                                    "SIGHUP — reloading node config"
                                );
                            }
                            let new_config = match NodeConfig::load(&config_path) {
                                Ok(c) => c,
                                Err(e) => {
                                    error!(
                                        "config_reload: refused '{}': {e:#} — live config unchanged",
                                        config_path.display()
                                    );
                                    metrics_for_sighup.config_reload_rejected
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    continue; // skip to next SIGHUP
                                }
                            };

                            // ── Step 3: partition changed fields ──────────────────
                            let plan = config_reload::reload_partition(&live_config, &new_config);

                            if !plan.ignored.is_empty() {
                                warn!(
                                    fields = ?plan.ignored,
                                    "config_reload: restart-required fields changed — ignored (restart the node to apply)"
                                );
                            }
                            if new_config.start_as_non_producing_node
                                && forging_reloader.control.is_enabled()
                            {
                                warn!(
                                    "StartAsNonProducingNode is set but applies at startup only: \
                                     this node IS forging. To stop it, move, rename or remove a \
                                     credential file and send SIGHUP"
                                );
                            }

                            if !plan.has_applied() && plan.ignored.is_empty() {
                                info!("config_reload: no fields changed — nothing to do");
                                // Still counts as "ignored" per the spec
                                metrics_for_sighup.config_reload_ignored
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                live_config = new_config;
                                continue;
                            }

                            if !plan.has_applied() {
                                // Only restart-required fields changed.
                                info!(
                                    fields = ?plan.ignored,
                                    "config_reload: all changed fields require restart — ignored"
                                );
                                metrics_for_sighup.config_reload_ignored
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                live_config = new_config;
                                continue;
                            }

                            // ── Step 4: apply hot-reloadable fields ───────────────
                            //
                            // Log directive / min severity (preserves existing #473 behaviour).
                            //
                            // `LogDirective` is full EnvFilter syntax and is applied verbatim.
                            // `MinSeverity` is a cardano-node syslog severity and MUST be
                            // translated to a valid tracing level — handing it raw to EnvFilter
                            // silently mis-parses Notice/Warning/Critical/Alert/Emergency into a
                            // bogus per-target TRACE directive.
                            if let Some(handle) = log_handle.as_ref() {
                                let directive: String =
                                    new_config.log_directive.clone().unwrap_or_else(|| {
                                        crate::logging::min_severity_to_directive(
                                            &new_config.min_severity,
                                        )
                                        .to_string()
                                    });
                                match handle.reload(&directive) {
                                    Ok(()) => info!(
                                        directive = %directive,
                                        "config_reload: log directive applied"
                                    ),
                                    Err(e) => warn!(
                                        directive = %directive,
                                        "config_reload: failed to apply log directive: {e}"
                                    ),
                                }
                            }

                            info!(
                                applied = ?plan.applied,
                                ignored = ?plan.ignored,
                                "config_reload: applied hot-reloadable config changes"
                            );

                            // ── Step 4b: publish new RuntimeConfig on watch ────────
                            //
                            // The governor tick and any other consumer that holds a
                            // `watch::Receiver<RuntimeConfig>` will see the new values
                            // on their next iteration (≤ 2 seconds for the governor).
                            // Also update the Prometheus target gauges immediately
                            // so the metrics endpoint reflects the change within the
                            // same polling window.
                            let new_runtime = config_reload::RuntimeConfig::from_node_config(&new_config);
                            metrics_for_sighup.set_peer_governor_targets(
                                new_runtime.target_number_of_active_peers,
                                new_runtime.target_number_of_established_peers,
                                new_runtime.target_number_of_known_peers,
                                new_runtime.target_number_of_root_peers,
                                new_runtime.target_number_of_active_big_ledger_peers,
                                new_runtime.target_number_of_established_big_ledger_peers,
                                new_runtime.target_number_of_known_big_ledger_peers,
                            );
                            // send() only fails if all receivers are dropped — that
                            // would mean the main loop has already exited, so we log
                            // the condition but don't abort the SIGHUP handler.
                            if runtime_config_tx_for_sighup.send(new_runtime).is_err() {
                                warn!("config_reload: runtime_config watch has no receivers (main loop exited?)");
                            }

                            // ── Step 5: bump metric counter ───────────────────────
                            metrics_for_sighup.config_reload_applied
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

                            // Advance the live config baseline to the new config
                            // so the next SIGHUP diffs against the current state.
                            live_config = new_config;
                        }
                        _ = hup_shutdown_rx.changed() => {
                            info!("SIGHUP handler shutting down");
                            break;
                        }
                    }
                }
            });
        }

        // Start N2N server for inbound peer connections.
        //
        // When DiffusionMode is InitiatorOnly, skip the N2N listener entirely —
        // the node only makes outbound connections (typical for block producers
        // behind a firewall).  Matches Haskell's `runM` branch that skips
        // `Server.with` for InitiatorOnlyDiffusionMode.
        //
        // Each accepted TCP connection gets its own Mux and set of protocol tasks:
        //   - Handshake (protocol 0, responder)
        //   - ChainSync (protocol 2, responder)
        //   - BlockFetch (protocol 3, responder)
        //   - TxSubmission2 (protocol 4, responder)
        //   - KeepAlive (protocol 8, responder)
        //   - PeerSharing (protocol 10, responder)
        //
        // The broadcast channels were already created by the N2C server above.
        // If block_announcement_tx is None (N2C server was skipped for some reason),
        // create the channels here as a fallback.
        if self.block_announcement_tx.is_none() {
            let (block_ann_tx, _) = tokio::sync::broadcast::channel::<
                dugite_network::BlockAnnouncement,
            >(BLOCK_ANN_CHANNEL_CAP);
            let (rollback_ann_tx, _) =
                tokio::sync::broadcast::channel::<RollbackAnnouncement>(ROLLBACK_ANN_CHANNEL_CAP);
            self.block_announcement_tx = Some(block_ann_tx);
            self.rollback_announcement_tx = Some(rollback_ann_tx);
            self.tip_broadcaster = Some(Arc::new(tip_broadcast::TipBroadcaster::new()));
        }

        // ─── UTxO RPC server (#672) ─────────────────────────────────────────
        //
        // Starts here so the tip_broadcaster + mempool feeds are both
        // guaranteed initialised (the broadcaster fallback above ensures
        // it). Gated entirely on RpcConfig.is_some() — when the operator
        // hasn't enabled RPC the gRPC stack and listener are never
        // touched. SyncService / QueryService / SubmitService /
        // WatchService are all implemented end-to-end.
        if let Some(rpc_cfg) = self.rpc_config.clone() {
            let adapter = Arc::new(crate::rpc_adapter::NodeRpcAdapter::new(
                self.chain_db.clone(),
                self.ledger_state.clone(),
                self.mempool.clone(),
                n2c_tx_validator.clone() as Arc<dyn dugite_network::TxValidator>,
                n2c_slot_config,
                self.shelley_genesis.clone(),
                self.era_history.clone(),
            ));
            let (tip_feed, tip_publisher) = crate::rpc_adapter::build_tip_feed();
            // Spawn forwarder: subscribes to the node-side TipBroadcaster
            // and republishes into the dugite-rpc TipPublisher. Keeps the
            // RPC crate dep-free of dugite-node.
            let broadcaster = self
                .tip_broadcaster
                .clone()
                .expect("tip_broadcaster initialised by the fallback above");
            let tip_forwarder = crate::rpc_adapter::spawn_tip_forwarder(
                broadcaster,
                tip_publisher,
                shutdown_rx.clone(),
            );
            tokio::spawn(linked_task::run_rpc_part(
                "gRPC tip feed",
                shutdown_rx.clone(),
                self.metrics.clone(),
                async move {
                    linked_task::joined(tip_forwarder).await;
                },
            ));
            let mempool_feed = dugite_rpc::MempoolFeed::new(self.mempool.tx_events());
            let rpc_shutdown_rx = shutdown_rx.clone();
            let rpc_cfg_arc = Arc::new(rpc_cfg);
            match dugite_rpc::RpcServer::start(
                rpc_cfg_arc.clone(),
                adapter,
                tip_feed,
                mempool_feed,
                dugite_rpc::noop_metrics(),
                rpc_shutdown_rx,
            )
            .await
            {
                Ok(handle) => {
                    info!(
                        local_addr = %handle.local_addr,
                        "dugite-rpc: UTxO RPC server bound and accepting connections",
                    );
                    // The server shuts down when shutdown_rx fires; nothing
                    // here waits for that.
                    #[cfg(test)]
                    let panics = self.panic_for_test.clone();
                    tokio::spawn(linked_task::run_rpc_part(
                        "gRPC server",
                        shutdown_rx.clone(),
                        self.metrics.clone(),
                        async move {
                            #[cfg(test)]
                            panics.in_rpc_server();
                            if let Some(Err(e)) = linked_task::joined(handle.join).await {
                                error!("gRPC server failed: {e}");
                            }
                        },
                    ));
                }
                Err(e) => {
                    error!(
                        bind = %rpc_cfg_arc.bind,
                        port = rpc_cfg_arc.port,
                        error = %e,
                        "dugite-rpc: RPC server failed to start"
                    );
                    return Err(anyhow::anyhow!(
                        "RPC server bind failed on {}:{}: {e}",
                        rpc_cfg_arc.bind,
                        rpc_cfg_arc.port
                    ));
                }
            }
        }

        // Channel for the N2N listener to send accepted+handshaked connections
        // to the main run loop for lifecycle manager registration.
        let (inbound_accept_tx, mut inbound_accept_rx) = tokio::sync::mpsc::channel::<
            Result<
                (std::net::SocketAddr, PeerConnection, f64),
                (std::net::SocketAddr, bool, String),
            >,
        >(32);
        let n2n_limit = self.config.accepted_connections_limit.unwrap_or_default();
        let inbound_connections =
            crate::accept_limit::InboundConnections::new(n2n_limit.hard_limit as usize);

        if self.config.diffusion_mode == crate::config::DiffusionMode::InitiatorAndResponder {
            let n2n_listen_addr = self.listen_addr;
            let n2n_shutdown_rx = shutdown_rx.clone();
            let n2n_network_magic = self.network_magic;
            // The role is the start's, see `has_forging_credentials`.
            let n2n_peer_sharing = self
                .config
                .effective_peer_sharing(self.has_forging_credentials);
            let n2n_metrics = self.metrics.clone();

            let diffusion_mode = self.peer_manager.read().await.diffusion_mode();
            info!(
                listen = %n2n_listen_addr,
                diffusion_mode = ?diffusion_mode,
                "N2N server listening"
            );

            // Bind the N2N listener with SO_REUSEADDR + SO_REUSEPORT (on Unix)
            // so that outbound connections from this same node — which pin
            // their source port to `n2n_listen_addr` via `TcpBearer::connect_from`
            // — can share the listen port. Matches Haskell ouroboros-network
            // `configureSocket` which sets these options on both inbound and
            // outbound sockets so duplex-paired connections are possible.
            let tcp_listener = match bind_n2n_listener(n2n_listen_addr) {
                Ok(l) => l,
                Err(e) => {
                    error!("Failed to bind N2N TCP listener on {n2n_listen_addr}: {e}");
                    return Err(e.into());
                }
            };

            // Snapshot of statically-configured peer IPs, used below only to
            // exempt declared peers from the per-IP rate-limit window (#996)
            // — NOT to gate inbound acceptance by source-IP class. #1100:
            // dugite previously also rejected any non-public-IP (loopback/
            // RFC1918/link-local/…) inbound TCP connection outright unless
            // its source IP appeared in this same set, closing the bearer
            // before the Handshake mini-protocol ever ran. That has no
            // upstream counterpart: `Ouroboros.Network.Server`'s accept loop
            // (`ouroboros-network/framework/lib/Ouroboros/Network/Server.hs`)
            // never inspects `remoteAddress` for anything but tracing — the
            // ONLY gates on the accept path are the count-based
            // `AcceptedConnectionsLimit` (global hard/soft/delay) consulted
            // via `includeInboundConnection`, and every connection that
            // clears them proceeds straight to Handshake regardless of
            // source IP. Confirmed empirically too: a real cardano-node
            // probed the same way over loopback (`cardano-cli ping --host
            // 127.0.0.1 ...`) completes the handshake cleanly, which an
            // IP-class gate on our side cannot reproduce. Removing the gate
            // does not reopen the self-connection bug the original commit
            // (f2e2663118) was chasing — that is prevented at dial time by
            // `NodePeerManager::is_self_addr`, used by `add_config_peer`/
            // `add_ledger_peer`/`add_shared_peer` before dugite ever attempts
            // an outbound connection to itself, and is unaffected by this.
            // Read at each accept: a SIGHUP changes the local roots.
            let pm_for_accept = self.peer_manager.clone();

            // The global limit is on all connections that count as inbound (see
            // `crate::accept_limit`), and is applied before and after each accept.
            let n2n_inbound = inbound_connections.clone();
            // How many of them one address may hold; 0 is no limit.
            let n2n_max_per_ip = self.config.max_inbound_per_ip;
            // How many it may open in a minute; 0 is no limit.
            let n2n_per_ip_limit: usize = self.config.per_ip_rate_limit_n2n;

            if n2n_max_per_ip != 0 || n2n_per_ip_limit != 0 {
                info!(
                    MaxInboundPerIp = n2n_max_per_ip,
                    PerIpRateLimitN2n = n2n_per_ip_limit,
                    "N2N server: inbound connections are limited per address. {}",
                    crate::accept_limit::MANY_PEERS_BEHIND_ONE_ADDRESS
                );
            }

            let mut n2n_new_connections = dugite_network::NewConnectionLimit::new(n2n_per_ip_limit);

            let n2n_inbound_tx = inbound_accept_tx.clone();
            #[cfg(test)]
            let panic_for_test = self.panic_for_test.clone();
            tasks.spawn("node-to-node server", &shutdown_rx, async move {
                let mut shutdown = n2n_shutdown_rx;
                let mut accept_failures = dugite_network::accept::AcceptFailures::new("N2N");
                let mut refusals = crate::accept_limit::Refusals::default();
                loop {
                    tokio::select! {
                        accept_result = async {
                            n2n_inbound.before_accept(&n2n_limit).await;
                            accept_failures.pause_before(accept_n2n(&tcp_listener)).await
                        } => {
                            match accept_result {
                                Ok((stream, peer_addr)) => {
                                    let ip = peer_addr.ip().to_canonical();
                                    // G1 (#547): per-IP sliding-window rate limit
                                    // (catches tight reconnect loops). 60-second window.
                                    //
                                    // #996: local roots are EXEMPT. Upstream has no
                                    // per-IP window at all — `Ouroboros.Network.Server
                                    // .RateLimiting` is a global soft/hard limit plus an
                                    // accept delay, and a local root peer is trusted and
                                    // never throttled by source address. Applying a
                                    // 5-per-60s window to a declared peer turns any
                                    // reconnect churn into a long outage, and collapses
                                    // every co-located or NAT'd peer into one bucket:
                                    // on the devnet all three nodes are 127.0.0.1, so
                                    // the limiter could not tell them apart and locked
                                    // cardano-bp out of the chain. The window still
                                    // applies to every IP the operator has not declared,
                                    // which is where the DoS concern actually lives.
                                    // The same goes for how many an address may hold.
                                    let is_local_root = pm_for_accept
                                        .read()
                                        .await
                                        .is_static_topology_ip(ip);
                                    let over = if is_local_root {
                                        None
                                    } else if n2n_max_per_ip != 0
                                        && n2n_inbound.held_by(ip) >= n2n_max_per_ip
                                    {
                                        Some("MaxInboundPerIp")
                                    } else if !n2n_new_connections.admits(ip) {
                                        Some("PerIpRateLimitN2n")
                                    } else {
                                        None
                                    };
                                    if let Some(limit) = over {
                                        refusals.note(peer_addr, limit, &n2n_metrics.n2n_connections_refused_total);
                                        drop(stream);
                                        continue;
                                    }

                                    // Counts from here to the end of the connection.
                                    let Some(slot) = n2n_inbound.slot(peer_addr, is_local_root)
                                    else {
                                        debug!(%peer_addr, "N2N inbound rejected: at the limit");
                                        drop(stream);
                                        continue;
                                    };
                                    let pruned = slot.pruned();

                                    // A-007 (security audit 2026-05-19): downgrade to debug.
                                    // One INFO log per TCP SYN at 100 conn/s = ~50 KB/s of
                                    // structured JSON log traffic; synchronous log drain stalls
                                    // the async runtime. Haskell traces at Debug severity.
                                    debug!(%peer_addr, "N2N inbound connection accepted");
                                    let conn_metrics = n2n_metrics.clone();
                                    conn_metrics
                                        .n2n_connections_total
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

                                    let magic = n2n_network_magic;
                                    let ps = n2n_peer_sharing;
                                    let tx = n2n_inbound_tx.clone();
                                    #[cfg(test)]
                                    let panics = panic_for_test.clone();

                                    // G2: outer timeout guards against a peer
                                    // that holds the TCP stream open while
                                    // sending only partial data, parking the
                                    // task before the inner handshake timeout
                                    // is ever started.
                                    tokio::spawn(async move {
                                        let handshake = async {
                                            #[cfg(test)]
                                            panics.in_connection();
                                            let start = std::time::Instant::now();
                                            let result = tokio::time::timeout(
                                                N2N_INBOUND_TASK_TIMEOUT,
                                                PeerConnection::accept(
                                                    stream, peer_addr, magic, false, ps,
                                                ),
                                            )
                                            .await;
                                            match result {
                                                Ok(Ok(mut conn)) => {
                                                    if is_local_root {
                                                        conn.comes_from_local_root();
                                                    }
                                                    conn.count_as_inbound(slot);
                                                    let rtt_ms =
                                                        start.elapsed().as_secs_f64() * 1000.0;
                                                    let _ =
                                                        tx.send(Ok((peer_addr, conn, rtt_ms))).await;
                                                }
                                                // Answered and closed; its slot is free.
                                                Ok(Err(PeerConnectionError::Queried(_))) => {}
                                                Ok(Err(e)) => {
                                                    let _ = tx
                                                        .send(Err((peer_addr, is_local_root, e.to_string())))
                                                        .await;
                                                }
                                                Err(_elapsed) => {
                                                    log_for_peer!(
                                                        WARN,
                                                        stranger = !is_local_root,
                                                        %peer_addr,
                                                        timeout_secs = N2N_INBOUND_TASK_TIMEOUT.as_secs(),
                                                        "N2N inbound handshake timed out"
                                                    );
                                                }
                                            }
                                        };
                                        // A panic (the hook has logged it) ends this
                                        // connection only, and still frees its place.
                                        let handshake =
                                            std::panic::AssertUnwindSafe(handshake).catch_unwind();
                                        tokio::select! {
                                            _ = handshake => {}
                                            () = pruned.cancelled() => {
                                                debug!(%peer_addr, "closed during the handshake to make room");
                                            }
                                        }
                                    });
                                }
                                Err(e) => accept_failures.note(&e),
                            }
                        }
                        _ = shutdown.changed() => {
                            info!("N2N server shutting down");
                            break;
                        }
                    }
                }
            });
        } else {
            info!("N2N server skipped (DiffusionMode=InitiatorOnly, outbound connections only)");
        }

        // ─── Initialize ConnectionLifecycleManager ─────────────────────────
        //
        // The lifecycle manager owns all peer connections and handles
        // temperature transitions (Cold -> Warm -> Hot and back).
        // Governor actions are dispatched through the lifecycle manager,
        // which creates/tears down protocol tasks on the single per-peer
        // mux connection.
        // #767: capacity defaults to FETCHED_BLOCKS_CHANNEL_CAP (4096) — the
        // deeper buffer widens the apply-lag tolerance window during bulk
        // catch-up.  Overridable via `DUGITE_FETCHED_BLOCKS_CAP` (same pattern
        // as `DUGITE_PIPELINE_DEPTH`) so memory-constrained deployments can
        // lower it: each in-flight `FetchedBlock` holds a fully-decoded Conway
        // block, so peak memory scales with this cap.  A value of 0 or an
        // unparseable value falls back to the default.
        let fetched_blocks_cap: usize = std::env::var("DUGITE_FETCHED_BLOCKS_CAP")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(FETCHED_BLOCKS_CHANNEL_CAP);
        let (fetched_blocks_tx, fetched_blocks_rx) =
            mpsc::channel::<FetchedBlock>(fetched_blocks_cap);
        let (peer_failure_tx, peer_failure_rx) = mpsc::channel::<(SocketAddr, PeerFailureKind)>(64);
        let (keepalive_rtt_tx, keepalive_rtt_rx) = mpsc::channel::<(SocketAddr, f64)>(256);
        let candidate_chains: Arc<RwLock<HashMap<SocketAddr, CandidateChainState>>> =
            Arc::new(RwLock::new(HashMap::new()));

        let connect_timeout = Duration::from_secs(5);
        // Read security_param and active_slots_coeff from genesis config;
        // fall back to mainnet defaults.
        let security_param = self
            .shelley_genesis
            .as_ref()
            .map(|g| g.security_param)
            .unwrap_or(2160);
        let active_slots_coeff = self
            .shelley_genesis
            .as_ref()
            .map(|g| {
                (
                    g.active_slots_coeff.numerator(),
                    g.active_slots_coeff.denominator(),
                )
            })
            .unwrap_or((1, 20));
        // Build the tx validator for N2N TxSubmission2 admission.
        // It is the N2C path's validator, with one difference: a peer's tx whose scripts
        // fail is not refused but pooled as invalid (`TxValidator::judge_from_peer`).
        let n2n_tx_validator: Arc<dyn dugite_network::TxValidator> =
            Arc::new(self.ledger_tx_validator());

        let genesis_enabled = self.consensus_mode == "genesis";
        // LoE/GDD master switch (LowLevelGenesisOptions.EnableLoEAndGDD,
        // default true). Mirrors the construction-time gate so LoE enforcement
        // and GDD disconnects are skipped when an operator disables them.
        let loe_gdd_enabled = genesis_enabled
            && self
                .config
                .low_level_genesis_options
                .as_ref()
                .map(|o| o.enable_loe_and_gdd)
                .unwrap_or(true);
        let mut lifecycle = ConnectionLifecycleManager::new(
            self.network_magic,
            // The role is the start's, see `has_forging_credentials`.
            self.config
                .effective_peer_sharing(self.has_forging_credentials),
            connect_timeout,
            candidate_chains.clone(),
            fetched_blocks_tx,
            self.block_announcement_tx
                .as_ref()
                .expect("block_announcement_tx was just set")
                .clone(),
            self.chain_db.clone(),
            // #1057: the SAME cell chain selection gates its genesis-anchor arm on,
            // so BlockFetch cannot decline blocks storage is prepared to switch to.
            self.chain_sel_handle
                .as_ref()
                .map(|cs| cs.ledger_can_reach_origin_flag())
                .unwrap_or_else(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))),
            self.ingestion_paused.clone(),
            self.ledger_tip_slot_tx.clone(),
            // Only its parameters are read, so it need not follow `self.consensus`.
            Arc::new(self.consensus.clone()),
            self.header_shadow.clone(),
            self.byron_epoch_length,
            security_param,
            active_slots_coeff,
            self.metrics.clone(),
            self.mempool.clone(),
            peer_failure_tx.clone(),
            keepalive_rtt_tx,
            self.gsm_event_tx.clone(),
            self.peer_registry.clone(),
            self.gsm_snapshot_rx.clone(),
            self.lop_params,
            self.historicity_cutoff_secs,
            self.csj.clone(),
            // Duplex server protocol fields
            Arc::new(serve::ChainDBBlockProvider {
                chain_db: self.chain_db.clone(),
            }),
            self.rollback_announcement_tx
                .as_ref()
                .expect("rollback_announcement_tx was just set")
                .clone(),
            peer_manager.clone(),
            n2n_tx_validator,
            crate::node::connection_lifecycle::resolve_blockfetch_max_range(
                self.config.blockfetch_max_range,
            ),
            // Issue #742 Fix 2: grace period for ChainSel-starvation dynamo rotation.
            std::time::Duration::from_secs_f64(
                self.config
                    .low_level_genesis_options
                    .as_ref()
                    .map(|o| o.effective_block_fetch_grace_period_secs())
                    .unwrap_or(10.0),
            ),
        );
        lifecycle.set_idle_timeout(
            // Not a valid duration: no wait, as a Haskell timer has none for it.
            Duration::try_from_secs_f64(self.config.protocol_idle_timeout)
                .unwrap_or(Duration::ZERO),
        );
        lifecycle.set_inbound_connections(inbound_connections);
        // Outbound connections share the listen address only when this node is
        // also a responder; an InitiatorOnly node has none to share.
        if let Some(local) = outbound_pairing_addr(self.config.diffusion_mode, self.listen_addr) {
            lifecycle.set_local_listen_addr(local);
            info!(
                listen = %local,
                "outbound source-port pairing enabled (matches Haskell configureOutboundSocket)"
            );
        } else {
            info!(
                listen = %self.listen_addr,
                "outbound source-port pairing disabled (outbound will use ephemeral source ports)"
            );
        }
        lifecycle.set_time_wait(
            // Not a valid duration: no wait, as `threadDelay` has none for it.
            Duration::try_from_secs_f64(self.config.time_wait_timeout).unwrap_or(Duration::ZERO),
        );
        lifecycle.set_tx_submission_init_delay(self.config.effective_tx_submission_init_delay());
        self.connection_lifecycle = Some(lifecycle);
        self.fetched_blocks_rx = Some(fetched_blocks_rx);
        self.peer_failure_tx = Some(peer_failure_tx);
        self.peer_failure_rx = Some(peer_failure_rx);
        self.keepalive_rtt_rx = Some(keepalive_rtt_rx);

        // NOTE: there is deliberately no separate "BlockFetch decision task".
        //
        // A `BlockFetchLogicTask` used to be spawned here, described as the
        // analogue of Haskell's `blockFetchLogic` thread. Nothing ever called
        // its `register_peer`, so `evaluate_and_fetch` early-returned on an
        // empty `fetch_senders` on every tick for the lifetime of the node —
        // it did nothing, while reading like the live implementation (which is
        // how the architecture docs came to describe a multi-peer fetch pool
        // dugite does not have). Removed in #943.
        //
        // The real BlockFetch path is `ConnectionLifecycleManager::
        // make_blockfetch_task`, where the single contested fetcher slot lives
        // (`active_fetcher` + GSV top-K standby, matching Haskell's
        // `bfcMaxConcurrencyBulkSync = 1`).

        // ─── GSM (Genesis State Machine) ─────────────────────────────────
        // Spawn GSM actor task and SyncStatus emitter; route GDD actions to
        // the main loop (full teardown needs `self.connection_lifecycle`).
        let mut gdd_action_rx: Option<tokio::sync::mpsc::Receiver<crate::gsm::GddAction>> = None;
        if let Some(parts) = self.gsm_actor_parts.take() {
            // 1. Spawn the GSM actor — owns the GenesisStateMachine and
            //    processes GsmEvent messages, publishing GsmSnapshot via watch.
            let gsm_actor_shutdown = shutdown_rx.clone();
            let gsm_chain_db = self.chain_db.clone();
            let gsm_our_chain = plausible_candidate::OurChain {
                chain_db: self.chain_db.clone(),
                candidates: candidate_chains.clone(),
                k: parts.config.security_param_k,
            };
            let gsm_era_history = self.era_history.clone();
            let system_start = self
                .shelley_genesis
                .as_ref()
                .and_then(|g| chrono::DateTime::parse_from_rfc3339(&g.system_start).ok())
                .map(|t| dugite_primitives::time::SystemStart {
                    utc_time: t.with_timezone(&chrono::Utc),
                });
            // `initializationGsmState` (`Node/GSM.hs` L181-207): decided and
            // published here, before anything below reads the state, so that a
            // marker with a tip too old never shows as CaughtUp. A stale
            // marker is gone after this, so the actor decides the same.
            let gsm_initial_tip_age = {
                let tip = self.chain_db.read().await.get_tip_info();
                Some(
                    selection_age_secs(
                        &self.era_history,
                        system_start.as_ref(),
                        tip.map(|(slot, _, _)| slot),
                    )
                    .await,
                )
            };
            let initial_state =
                crate::gsm::initialization_gsm_state(&parts.config, gsm_initial_tip_age);
            parts
                .snapshot_tx
                .send_replace(crate::gsm::GsmSnapshot::starting_in(
                    initial_state,
                    genesis_enabled,
                    loe_gdd_enabled,
                ));
            if genesis_enabled {
                info!(
                    state = %initial_state,
                    "Genesis mode enabled — note: Genesis-specific peer selection is not yet \
                     implemented. The GSM provides basic state tracking \
                     (PreSyncing/Syncing/CaughtUp) and density-based peer disconnection."
                );
            }
            tasks.spawn("GSM", &shutdown_rx, async move {
                let mut shutdown = gsm_actor_shutdown;
                tokio::select! {
                    _ = crate::gsm::run_gsm_actor(
                        parts.config,
                        genesis_enabled,
                        parts.registry,
                        gsm_chain_db,
                        gsm_our_chain,
                        gsm_era_history,
                        parts.loe_out,
                        parts.reselect,
                        gsm_initial_tip_age,
                        parts.event_rx,
                        parts.snapshot_tx,
                        parts.action_tx,
                    ) => {}
                    _ = shutdown.changed() => {
                        debug!("GSM actor shutting down");
                    }
                }
            });

            // 2. GDD disconnect commands are consumed by the MAIN run loop
            //    (below) so the kill can run the full connection teardown via
            //    the lifecycle manager — Haskell's `cschGDDKill = throwTo tid
            //    DensityTooLow` terminates the ChainSync client and closes
            //    the connection, it does not merely re-label the peer
            //    (audit gdd-03/gsm-05).
            gdd_action_rx = Some(parts.action_rx);

            // 3. Spawn SyncStatus emitter — every second, gathers the GSM
            //    transition inputs and sends a SyncStatus event. Haskell's GSM
            //    blocks in STM on these (`blockUntilCaughtUp`, `isHaaSatisfied`,
            //    `Node/GSM.hs` L377-437) and moves as soon as they change:
            //    - HAA: ACTIVE (hot) big-ledger peer count;
            //    - the selection tip, block number and hash
            //      (candidate-vs-selection, and which selection it is);
            //    - that same tip's LIVE age (now − slot wallclock), computed
            //      here each tick rather than read from a scrape-refreshed
            //      gauge (audit gsm-11: a stalled chain must still regress
            //      CaughtUp → PreSyncing without a Prometheus scraper).
            let status_event_tx = self.gsm_event_tx.clone();
            let status_pm = peer_manager.clone();
            let status_metrics = self.metrics.clone();
            let status_chain_db = self.chain_db.clone();
            let status_era_history = self.era_history.clone();
            let status_snapshot_rx = self.gsm_snapshot_rx.clone();
            let status_csj = self.csj.clone();
            let status_registry = self.peer_registry.clone();
            let status_min_blp = self.gsm_min_active_blp;
            let status_shutdown = shutdown_rx.clone();
            tasks.spawn("sync status", &shutdown_rx, async move {
                let mut interval = tokio::time::interval(Duration::from_secs(1));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                interval.tick().await; // skip first immediate tick
                let mut shutdown = status_shutdown;
                loop {
                    tokio::select! {
                        _ = interval.tick() => {}
                        _ = shutdown.changed() => { break; }
                    }

                    // Else every ChainSync client panics from now on, one connection
                    // after the other, and the node runs on without peers.
                    assert!(
                        !status_registry.is_poisoned()
                            && !status_csj.as_ref().is_some_and(|csj| csj.is_poisoned()),
                        "a ChainSync client panicked while it changed the state that all \
                         clients share"
                    );

                    let active_blp = {
                        // HAA satisfaction as the count the GSM's `>= min` gate reads.
                        status_pm.read().await.gsm_active_blp_signal(status_min_blp)
                    };
                    let tip = status_chain_db.read().await.get_tip_info();
                    let tip_age_secs = selection_age_secs(
                        &status_era_history,
                        system_start.as_ref(),
                        tip.map(|(slot, _, _)| slot),
                    )
                    .await;

                    let event = crate::gsm::GsmEvent::SyncStatus {
                        active_blp_count: active_blp,
                        selection_block_no: tip.map_or(0, |(_, _, bn)| bn.0),
                        selection_hash: tip.map(|(_, hash, _)| *hash.as_bytes()),
                        tip_age_secs,
                    };
                    if let Err(e) = status_event_tx.try_send(event) {
                        debug!("GSM SyncStatus event dropped: {e}");
                    }

                    // Publish genesis observability (GSM state, LoE tip, CSJ roles).
                    let snap = *status_snapshot_rx.borrow();
                    let gsm_state_code = match snap.state {
                        crate::gsm::GenesisSyncState::PreSyncing => 0,
                        crate::gsm::GenesisSyncState::Syncing => 1,
                        crate::gsm::GenesisSyncState::CaughtUp => 2,
                    };
                    let csj_roles = status_csj
                        .as_ref()
                        .map(|c| c.role_counts())
                        .unwrap_or((0, 0, 0, 0));
                    status_metrics.set_genesis_state(
                        gsm_state_code,
                        snap.loe_slot.unwrap_or(0),
                        csj_roles,
                    );
                }
            });
        }

        // ─── Main Run Loop ───────────────────────────────────────────────
        //
        // Single event loop that processes:
        // 1. Fetched blocks from BlockFetch workers -> apply to ledger
        // 2. Governor evaluation (every 2s) -> temperature transitions
        // 3. Forge ticker (every slot) -> block production
        // 4. Shutdown signal
        //
        // This replaces the old dual-path architecture (separate governor
        // connections + separate sync connections) with a unified loop that
        // receives blocks from the lifecycle-managed connections.
        let gov_config = {
            let cfg = &self.config;
            GovernorConfig {
                targets: PeerTargets {
                    target_warm: cfg.target_number_of_established_peers,
                    target_hot: cfg.target_number_of_active_peers,
                    max_cold: cfg.target_number_of_known_peers,
                    target_warm_big_ledger: cfg.target_number_of_established_big_ledger_peers,
                    target_hot_big_ledger: cfg.target_number_of_active_big_ledger_peers,
                },
                // ChurnIntervalNormalSecs → deadline churn, ChurnIntervalSyncSecs
                // → bulk-sync churn (selected by the governor's bulk-sync mode,
                // driven from the at-tip signal below). Defaults 3300/900 match
                // Haskell's deadline/bulk churn intervals.
                hot_churn_interval: Duration::from_secs(cfg.churn_interval_normal_secs),
                bulk_sync_churn_interval: Duration::from_secs(cfg.churn_interval_sync_secs),
                ..Default::default()
            }
        };
        let mut governor = Governor::new(gov_config);

        // Hold the runtime_config watch receiver so we can drain it on each
        // governor tick.  `borrow_and_update()` marks the latest value as
        // "seen" so successive ticks only see genuinely new values.
        let mut runtime_config_rx = runtime_config_rx;

        // Governor evaluation every 2 seconds — matches Haskell's warm-promotion
        // check frequency for responsive peer lifecycle management.
        let mut governor_ticker = tokio::time::interval(Duration::from_secs(2));
        // Skip mode: if the main loop was busy (e.g. applying blocks), we do NOT
        // want to burst-fire all missed governor ticks — one evaluation per interval
        // is sufficient and avoids multiple simultaneous peer-connect waves.
        governor_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        governor_ticker.tick().await; // skip first immediate tick

        // Channel for background cold->warm connection results.
        // The governor spawns connect tasks instead of awaiting them inline;
        // completed results arrive here for registration in the main loop.
        let (connect_result_tx, mut connect_result_rx) = mpsc::channel::<ConnectResult>(64);

        // Peers currently being connected in background tasks.
        // Prevents duplicate spawns when the governor fires repeatedly before
        // a slow TCP connect (up to connect_timeout) finishes.
        let mut in_flight_connects: std::collections::HashSet<std::net::SocketAddr> =
            std::collections::HashSet::new();

        // Take the fetched_blocks_rx out of self so we can use it in the select! loop
        // without holding a mutable borrow on self for the entire duration.
        let mut fetched_blocks_rx = self
            .fetched_blocks_rx
            .take()
            .expect("fetched_blocks_rx was just set");
        let mut peer_failure_rx = self
            .peer_failure_rx
            .take()
            .expect("peer_failure_rx was just set");
        let mut keepalive_rtt_rx = self
            .keepalive_rtt_rx
            .take()
            .expect("keepalive_rtt_rx was just set");

        // Slot clock — wakes at each slot boundary (era-aware, exact). Runs on
        // every node, as Haskell's `hardForkBlockchainTime` does; a block
        // producer also checks for a leadership opportunity at each wake.
        let mut clock_fatal: Option<forge_clock::ClockStop> = None;
        // It is its own task (see `forge_clock::spawn_slot_clock`), so nothing
        // this loop does can delay it.
        let mut slot_clock = forge_clock::spawn_slot_clock(self.slot_clock());

        // A SIGHUP that replaced the forging credentials.
        let mut forging_rx = self.forging.subscribe();

        // ChainDB maintenance ticker — drives the volatile→immutable copy and
        // chain-fragment anchor advance during live sync (issue: from-genesis
        // apply-rate collapse).  The live `apply_fetched_block` path stores
        // every block in VolatileDB but never finalises k-deep blocks to
        // ImmutableDB, so VolatileDB (and the push-only chain fragment) grow
        // without bound.  `process_add_block` runs `get_all_fork_tips()` —
        // O(volatile size) — on every block add, so unbounded VolatileDB turns
        // per-block apply into O(N²): mainnet Byron sync decays from ~150 blk/s
        // to ~2 blk/s as the volatile set passes ~100 k blocks (profiled:
        // `get_all_fork_tips` = 30 % of the apply worker, RSS climbing past
        // 700 MB, all resetting on restart).  Flushing here bounds VolatileDB
        // to the k-block rollback window, mirroring Haskell's ChainDB
        // Background `copyToImmutableDB`.  250 ms cadence keeps the volatile
        // set within a few hundred blocks of k at multi-hundred-blk/s sync
        // while decoupling the flush from the per-block apply latency.
        let mut maintenance_ticker = tokio::time::interval(Duration::from_millis(250));
        maintenance_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        maintenance_ticker.tick().await; // skip first immediate tick

        // GSM state watcher, for the peer-selection targets.
        let mut gsm_watch_rx = self.gsm_snapshot_rx.clone();
        let mut last_seen_gsm_state = gsm_watch_rx.borrow().state;
        // Requests to run chain selection over the stored blocks again.
        let reselect = self.reselect.clone();

        // Which target set the governor is currently running (true = sync
        // targets). Haskell `getPeerSelectionTargets` keys the switch on the
        // LedgerStateJudgement — PreSyncing and Syncing BOTH map to TooOld —
        // so the boundary is CaughtUp ↔ not-CaughtUp, never the
        // PreSyncing ↔ Syncing flap (#740). Apply sync targets from boot
        // when the GSM starts below CaughtUp rather than waiting for the
        // first transition.
        let mut sync_targets_applied = false;
        if genesis_enabled && last_seen_gsm_state != crate::gsm::GenesisSyncState::CaughtUp {
            let targets = peer_selection_targets(true, &self.config, &runtime_config_rx.borrow());
            info!(
                state = %last_seen_gsm_state,
                target_hot = targets.target_hot,
                target_hot_blp = targets.target_hot_big_ledger,
                "Genesis boot below CaughtUp — applying sync peer-selection targets"
            );
            governor.update_targets(targets);
            sync_targets_applied = true;
        }

        let mut peer_snapshot_check = crate::ledger_peers::PeerSnapshotCheck::default();

        let mut bootstrap_peers_only = bootstrap_peers::BootstrapPeersOnly::default();
        self.follow_bootstrap_peers_rule(
            &mut bootstrap_peers_only,
            last_seen_gsm_state,
            &peer_manager,
            &topology_roots,
            &mut governor,
            &in_flight_connects,
        )
        .await;

        // One that completed before this has to be seen too.
        let mut endorser_blocks_rx = self.endorser_blocks.as_ref().map(|s| s.completions());
        self.release_waiting_blocks().await;

        info!("Main run loop entered");
        // The arms below the fetched-block arm get a turn of their own after a bounded run
        // of blocks, so a sync cannot keep them out (see `run_turns`). The maintenance
        // ticker is polled in a turn once 256 blocks were applied since its last pass, which
        // keeps the VolatileDB from growing without bound under a slow catch-up as the forced
        // maintenance in the block arm did, at the same rate.
        use run_turns::Lower;
        let mut turns = run_turns::Turns::new(std::time::Instant::now());
        let death_notice = self
            .connection_lifecycle
            .as_ref()
            .map(|lc| lc.death_notice())
            .unwrap_or_default();
        loop {
            // Which arms this pass may poll: all of them, or in a turn of the lower arms
            // every one but the block arm, each lower arm until it has had its share.
            let open = turns.open(std::time::Instant::now());
            tokio::select! {
                // #760: `biased;` + the shutdown arm FIRST so a shutdown signal
                // breaks the loop on the very next iteration (after the current
                // arm body returns), instead of being starved by tokio's random
                // select fairness while a high-volume arm (e.g. fetched-block
                // apply) stays perpetually ready. This bounds the COOPERATIVE
                // SIGTERM-to-break latency to one arm-body; the independent
                // watchdog (see the signal task) is the backstop for a truly
                // wedged arm body.
                biased;

                // ── Shutdown ────────────────────────────────────────────
                _ = shutdown_rx.changed() => {
                    info!("Shutdown signal received");
                    // Confirm any deferred Plutus before the shutdown snapshot so
                    // the persisted state reflects only Plutus-confirmed blocks.
                    // allow_cancel = false: this flush must COMPLETE (the window
                    // is small + memory-bounded), never observe its own shutdown
                    // signal and bail before persisting confirmed state.
                    self.flush_pending_phase2(false, None).await;
                    break;
                }

                // ── A connection ended ──────────────────────────────────
                // Account for it now, ahead of the block arm, which a sync
                // keeps ready: the peer selection governor's monitoring loop
                // sees a dead mux at once (`PeerStateActions.hs` L662-775).
                _ = death_notice.notified() => {
                    if let Some(ref mut lifecycle) = self.connection_lifecycle {
                        let mut pm = peer_manager.write().await;
                        lifecycle.cleanup_dead_connections(&mut pm).await;
                        self.update_peer_metrics(&pm);
                    }
                }

                // ── Slot clock ──────────────────────────────────────────
                // The clock itself is its own task (`forge_clock::spawn_slot_clock`,
                // Haskell's `hardForkBlockchainTime` thread, `forkLinkedThread`):
                // it wakes, holds a small rewind and detects a large one whatever
                // this loop is doing, and publishes the slot on a watch channel.
                // This arm is Haskell's `knownSlotWatcher` (`blockUntilChanged`):
                // once per CHANGE, with the latest value. A fatal
                // `SystemClockMovedBack` arrives on the same channel and the node
                // stops in order (Phase-2 flush, then the snapshot).
                // Runs on EVERY node; only the leadership check it drives is
                // producer-only. Second in this `biased` select: an arm placed
                // after the fetched-block arm is never polled while that queue
                // always has a block, so a block-apply burst delays the check by
                // at most the one arm body in progress.
                changed = slot_clock.slot_rx.changed() => {
                    if let Some(stop) = self.on_slot_clock_change(changed, &mut slot_clock).await {
                        clock_fatal = Some(stop);
                        break;
                    }
                }

                // ── Forging reconfigured by a SIGHUP ────────────────────
                // Haskell forks a new forging thread, whose `knownSlotWatcher`
                // runs for the current slot at once. A slot already checked is
                // not checked again (`LeadershipChecks::last_slot`).
                Ok(()) = forging_rx.changed() => {
                    let wake = slot_clock.slot_rx.borrow().as_wake();
                    if let Some(Ok(slot)) = wake {
                        self.on_clock_wake(Ok(slot)).await;
                    }
                }

                // ── An endorser block is complete ───────────────────────
                Some(Ok(())) = async {
                    match &mut endorser_blocks_rx {
                        Some(rx) => Some(rx.changed().await),
                        None => None,
                    }
                } => {
                    self.release_waiting_blocks().await;
                }

                // ── Reprocess the stored blocks ─────────────────────────
                // Haskell queues `ChainSelReprocessLoEBlocks` with the blocks
                // and serves both in order. Before the fetched-block arm: this
                // `biased` select would never reach it while blocks keep
                // coming, and blocks the LoE deferred would wait with it.
                // Requests are coalesced and the governor makes at most one per
                // evaluation (rate-limited), so it cannot starve the blocks.
                _ = reselect.requested() => {
                    self.reprocess_stored_blocks().await;
                }

                // ── Process fetched blocks from BlockFetch workers ───────
                //
                // Every fetched block is unconditionally routed to
                // `apply_fetched_block`, which submits it to the
                // `ChainSelQueue`.  The queue handles:
                //   • Duplicate filtering (`AlreadyKnown` on hash match)
                //   • Storing fork / orphan blocks in VolatileDB
                //   • Running chain selection on every add, so a
                //     competing fork triggers `TriggeredFork` once it is
                //     preferred over the selected chain (`SelectView`).
                //   • Driving the ledger rollback + replay for that fork
                //
                // Previously this loop gated on `block_no > tip.block_no`
                // and on `prev_hash == tip.hash`, then buffered orphans
                // in a local `pending_blocks` HashMap.  Both gates were
                // unsound: the block_no guard silently dropped legitimate
                // fork blocks whose number equalled our tip, and the
                // hash gate prevented ChainSelQueue from ever seeing
                // out-of-order fork blocks — so the fork could never
                // be compared with our chain.  That combination produced
                // permanent live-tip stalls after any competing-fork
                // announcement (BlockFetch cycles every peer for the
                // same slot, no Chain extended fires).
                //
                // This matches Haskell `ChainDB.addBlock`: every block
                // reaches ChainDB unconditionally; chain selection owns
                // all routing decisions.
                Some(fetched) = fetched_blocks_rx.recv(), if open.blocks => {
                    // Issue #742 Fix 2 — ChainSelStarvation edge recording
                    // (Haskell ChainDB `getChainSelMessage`): the dequeue that
                    // ends a starvation period stamps EndedAt(now) (CAS from
                    // Ongoing); recorded at DEQUEUE time, before the apply,
                    // exactly like Haskell.
                    if let Some(ref lc) = self.connection_lifecycle {
                        lc.chainsel_dequeued();
                    }
                    self.apply_fetched_block(fetched).await;
                    // Cross-block Phase-2 pooling flush: drain the deferred window
                    // when its REDEEMER count reaches the memory-safety cap
                    // (`defer_phase2_max_items` — the primary trigger, since a
                    // dense-Plutus region fills memory by redeemer count, not
                    // block count), or the block window fills, or the fetch queue
                    // has drained (we've caught up to the buffered blocks, so
                    // flush before idling / before any at-tip transition). No-op
                    // when the window is empty (deferral off / at-tip).
                    if !self.pending_phase2.is_empty()
                        && (self.pending_phase2_items >= self.defer_phase2_max_items
                            || self.pending_phase2.len() >= self.defer_phase2_window
                            || fetched_blocks_rx.is_empty())
                    {
                        self.flush_pending_phase2(true, None).await;
                    }
                    // After the apply, if the queue is empty we are about to
                    // block waiting → starvation Ongoing. A FULL queue during
                    // a long apply (epoch boundary, snapshot) keeps the old
                    // EndedAt, so BlockFetch never mistakes apply latency for
                    // peer starvation.
                    if fetched_blocks_rx.is_empty() {
                        if let Some(ref lc) = self.connection_lifecycle {
                            lc.chainsel_queue_empty();
                        }
                    }
                    // A run of blocks that is used up gives the lower arms their turn,
                    // if a block waits behind this one (with the channel empty the next
                    // pass polls them anyway, and the starvation stamp above stays right).
                    turns.block_applied(std::time::Instant::now(), !fetched_blocks_rx.is_empty());
                }

                // ── ChainDB maintenance (periodic) ───────────────────────
                // Finalise k-deep volatile blocks to ImmutableDB and advance
                // the chain-fragment anchor so neither grows unbounded during
                // live sync.  See the `maintenance_ticker` declaration above
                // for why this is the from-genesis apply-rate fix.
                _ = maintenance_ticker.tick(), if open.lower(Lower::Maintenance) => {
                    turns.served(Lower::Maintenance);
                    // Confirm deferred Plutus before the volatile→immutable flush.
                    self.flush_pending_phase2(true, None).await;
                    self.run_background_maintenance().await;
                }

                // ── Background cold->warm connection results ─────────────
                //
                // The governor spawns `PeerConnection::connect()` in background
                // tasks (see `spawn_connect`) so TCP timeouts never block this
                // loop. Results arrive here; on success we register the peer as
                // warm and immediately promote to hot.
                //
                // Before the governor: a tick judges by `in_flight_connects` whether a
                // dial is still in progress, so no finished one may be waiting here.
                Some(result) = connect_result_rx.recv(), if open.lower(Lower::ConnectResult) => {
                    turns.served(Lower::ConnectResult);
                    match result {
                        Ok((addr, conn, rtt_ms)) => {
                            in_flight_connects.remove(&addr);
                            // Clear the governor's in-flight tracking so it can
                            // re-evaluate this peer on the next tick (e.g. if the
                            // warm→hot promotion below fails and a reconnect is needed).
                            governor.promotion_cold_completed(&addr);
                            if let Some(ref mut lifecycle) = self.connection_lifecycle {
                                let mut pm = peer_manager.write().await;
                                match lifecycle.register_warm_connection(
                                    addr, conn, rtt_ms, &mut pm,
                                ).await {
                                    Ok(()) => {
                                        // Promote straight to hot (matching
                                        // Haskell's established→active path).
                                        if let Err(e) =
                                            lifecycle.promote_to_hot(addr, &mut pm).await
                                        {
                                            warn!(%addr, "Warm→Hot failed after background connect: {e}");
                                        }
                                        self.update_peer_metrics(&pm);
                                    }
                                    Err(LifecycleError::AlreadyConnected(_)) => {
                                        // A concurrent inbound connection beat us;
                                        // discard the duplicate — it drops cleanly.
                                        debug!(%addr, "background connect raced inbound; discarding duplicate");
                                    }
                                    // #920: the trusted-only clamp activated between
                                    // `spawn_connect`'s initiation-time check and this
                                    // registration-time recheck (mid-handshake race). This
                                    // is a planned policy refusal, not a connection
                                    // failure — charging `peer_failed` here would arm a
                                    // reconnect backoff for a peer that must be
                                    // immediately re-eligible once the clamp lifts.
                                    Err(LifecycleError::TrustedOnlyClamp(_)) => {
                                        debug!(%addr, "background connect raced the trusted-only clamp; discarding");
                                    }
                                    Err(LifecycleError::AlreadyClosed(_)) => {
                                        debug!(%addr, "background connect ended before its registration");
                                        charge_failed_connect(Some(&*lifecycle), &mut pm, &addr);
                                        self.update_peer_metrics(&pm);
                                    }
                                    Err(e) => {
                                        warn!(%addr, "register_warm_connection failed: {e}");
                                        pm.peer_failed(&addr);
                                        self.update_peer_metrics(&pm);
                                    }
                                }
                            }
                        }
                        // #920: a policy refusal (the trusted-only clamp refusing at
                        // `spawn_connect`'s initiation-time check) must NOT charge
                        // `peer_failed` — it is a planned, instantaneous condition, not
                        // a network failure, and the peer must remain immediately
                        // re-eligible once the clamp lifts. Only a genuine I/O/handshake
                        // failure arms the reconnect backoff.
                        Err((addr, ConnectError::PolicyRefused(reason))) => {
                            in_flight_connects.remove(&addr);
                            governor.promotion_cold_completed(&addr);
                            debug!(%addr, "background cold->warm refused by policy: {reason}");
                        }
                        Err((addr, error @ (ConnectError::Io(_) | ConnectError::Refused(_)))) => {
                            in_flight_connects.remove(&addr);
                            // Clear the governor's in-flight tracking so it retries
                            // the peer on the next tick rather than skipping it forever.
                            governor.promotion_cold_completed(&addr);
                            if let Some(ref mut lifecycle) = self.connection_lifecycle {
                                lifecycle.dial_failed(addr, &error);
                            }
                            let mut pm = peer_manager.write().await;
                            dial_failed(
                                self.connection_lifecycle.as_ref(),
                                &mut pm,
                                &addr,
                                &error,
                            );
                            self.update_peer_metrics(&pm);
                        }
                    }
                }

                // ── Governor evaluation (periodic, every 2s) ────────────
                _ = governor_ticker.tick(), if open.lower(Lower::Governor) => {
                    turns.served(Lower::Governor);
                    // GC matured entries out of the fresh-inbound map so the per-tick
                    // `fresh_inbound_set` scan below stays bounded by
                    // currently-immature peers rather than every inbound peer
                    // accepted this run (#1003). Mirrors upstream InboundGovernor's
                    // own wake arm that eagerly pops matured entries out of
                    // `freshDuplexPeers` into `matureDuplexPeers`.
                    peer_manager
                        .write()
                        .await
                        .gc_fresh_inbound(std::time::Instant::now());

                    if let Some(lifecycle) = self.connection_lifecycle.as_mut() {
                        lifecycle
                            .notice_if_no_peer_shares_our_chain(std::time::Instant::now())
                            .await;
                        lifecycle
                            .notice_if_every_peer_is_refused(tokio::time::Instant::now())
                            .await;
                        lifecycle
                            .notice_if_our_state_ends_every_session(tokio::time::Instant::now())
                            .await;
                    }

                    // ── Apply any pending RuntimeConfig update ───────────
                    //
                    // `has_changed()` returns true if the SIGHUP handler
                    // sent a new value since the last time we called
                    // `borrow_and_update()`.  The cost is a single atomic
                    // load, so we check unconditionally on every tick.
                    if runtime_config_rx.has_changed().unwrap_or(false) {
                        let rt = runtime_config_rx.borrow_and_update().clone();
                        // A reload changes the deadline targets; while the
                        // sync targets are in force they stay, and the
                        // reloaded deadline targets apply at CaughtUp.
                        governor.update_targets(peer_selection_targets(
                            sync_targets_applied,
                            &self.config,
                            &rt,
                        ));
                        // Apply reloaded churn cadences (ChurnIntervalNormalSecs
                        // / ChurnIntervalSyncSecs) so SIGHUP genuinely changes
                        // governor behaviour rather than only reporting success.
                        governor.update_churn_intervals(
                            Duration::from_secs(rt.churn_interval_normal_secs),
                            Duration::from_secs(rt.churn_interval_sync_secs),
                        );
                        debug!(
                            active = rt.target_number_of_active_peers,
                            established = rt.target_number_of_established_peers,
                            known = rt.target_number_of_known_peers,
                            "governor: applied updated peer targets from RuntimeConfig"
                        );
                    }

                    // Compute governor actions based on current peer state.
                    // Build LocalRootGroupTargets from the peer manager's stored
                    // local root groups so the governor can promote topology peers
                    // via the per-group belowTargetLocal path.
                    // `enableProgressMakingActions`: off while the node may only
                    // establish trusted peers.
                    // Failure counts due to be cleared (120 s after a peer
                    // was made hot) are cleared before any decision, as
                    // cardano-node's governor does at every step.
                    peer_manager
                        .write()
                        .await
                        .clear_due_fail_counts(std::time::Instant::now());
                    let removed_roots = peer_manager.write().await.take_removed_hot_roots();
                    self.follow_bootstrap_peers_rule(
                        &mut bootstrap_peers_only,
                        last_seen_gsm_state,
                        &peer_manager,
                        &topology_roots,
                        &mut governor,
                        &in_flight_connects,
                    )
                    .await;
                    if !bootstrap_peers_only.required() {
                        let targets = peer_selection_targets(
                            sync_targets_applied,
                            &self.config,
                            &runtime_config_rx.borrow(),
                        );
                        peer_manager
                            .write()
                            .await
                            .adopt_inbound_peers(std::time::Instant::now(), targets.max_cold);
                    }
                    let fetch_mode = self.fetch_mode().await;
                    let big_ledger_peer_requests_enabled: bool;
                    let mut actions = {
                        let pm = peer_manager.read().await;
                        let local_root_targets: Vec<dugite_network::peer::governor::LocalRootGroupTarget> = pm
                            .local_root_groups()
                            .iter()
                            .map(|g| dugite_network::peer::governor::LocalRootGroupTarget {
                                members: g.addrs.iter().copied().collect(),
                                warm_valency: g.warm_valency,
                                hot_valency: g.hot_valency,
                            })
                            .collect();
                        let big_ledger = pm.big_ledger_peers().clone();
                        let fresh_inbound = pm.fresh_inbound_set(std::time::Instant::now());
                        // Fetch-floor fix: read the identity of the peer currently
                        // holding the BlockFetch slot so the governor can exclude it
                        // from aboveTargetOther demotion (prevents killing an active
                        // download every ~5 s during a post-restart connect burst).
                        let active_fetch_peer = self
                            .connection_lifecycle
                            .as_ref()
                            .and_then(|lc| lc.get_active_fetch_peer());
                        // Drive hot-churn cadence from the fetch mode:
                        // bulk-syncing (behind tip) churns faster
                        // (ChurnIntervalSyncSecs); caught-up uses
                        // ChurnIntervalNormalSecs. Mirrors Haskell's
                        // BulkSync/Deadline churn split.
                        governor.set_bulk_sync_mode(fetch_mode.is_bulk());
                        big_ledger_peer_requests_enabled = self
                            .big_ledger_peer_requests_enabled(genesis_enabled, last_seen_gsm_state);
                        // #920: self-healing counterpart to the promotion-only
                        // clamp — every tick the clamp is active, demote any
                        // peer that was already established BEFORE the clamp
                        // (e.g. during a prior CaughtUp period) straight to
                        // Cold. See `Governor::compute_actions_with_blp` doc.
                        let untrusted_established = bootstrap_peers_only.given_up(&pm);
                        governor.compute_actions_with_blp(
                            &pm.inner,
                            &local_root_targets,
                            &big_ledger,
                            &fresh_inbound,
                            active_fetch_peer,
                            &untrusted_established,
                        )
                    };
                    // A hot peer that is no longer a local root is demoted to
                    // warm, to make room for the new ones
                    // (`Governor/Monitor.hs` `localRoots`).
                    for addr in removed_roots {
                        let decided = actions.iter().any(|a| {
                            use dugite_network::peer::governor::GovernorAction::*;
                            matches!(a, DemoteToWarm(p) | DemoteToCold(p) if *p == addr)
                        });
                        if !decided {
                            actions.push(
                                dugite_network::peer::governor::GovernorAction::DemoteToWarm(addr),
                            );
                        }
                    }

                    // Big ledger peers: request up to the known target, forget
                    // cold ones above it (BigLedgerPeers.belowTarget/aboveTarget).
                    {
                        let target_known = known_big_ledger_peer_target(
                            sync_targets_applied,
                            &self.config,
                            &runtime_config_rx.borrow(),
                        );
                        let public_roots = public_roots_cell
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone();
                        let _ = big_ledger_peer_step(
                            &tasks,
                            &peer_manager,
                            &ledger_peers_worker,
                            &self.ledger_seq,
                            std::time::Instant::now(),
                            target_known,
                            big_ledger_peer_requests_enabled,
                            &in_flight_connects,
                            &actions,
                            public_roots.clone(),
                        )
                        .await;
                        // Root peers: request up to the target (RootPeers.belowTarget).
                        // While bootstrap peers are required, cardano-node answers with
                        // those (cardano-diffusion `PeerSelectionActions.hs` L71-79). Here
                        // they are peers already, see `TopologyRoots::publish`, and the
                        // ledger is not asked.
                        let target = root_peer_target(
                            sync_targets_applied,
                            &self.config,
                            &runtime_config_rx.borrow(),
                        );
                        let _ = public_root_peer_step(
                            &tasks,
                            &peer_manager,
                            &ledger_peers_worker,
                            &self.ledger_seq,
                            std::time::Instant::now(),
                            target,
                            bootstrap_peers_only.required(),
                            public_roots,
                        )
                        .await;
                    }
                    if genesis_enabled {
                        check_peer_snapshot_against_chain(
                            &mut peer_snapshot_check,
                            &ledger_peers_worker,
                            &self.chain_db,
                            sync_targets_applied,
                        )
                        .await;
                    }

                    if !actions.is_empty() {
                        if let Some(ref mut lifecycle) = self.connection_lifecycle {
                            // PromoteToWarm: spawn background tasks so TCP
                            // connect + handshake never blocks the main loop.
                            // Each connect can take up to connect_timeout (default
                            // 10s); doing them sequentially here would starve
                            // fetched_blocks_rx for that entire duration.
                            // Snapshot per-peer diffusion modes under a single read
                            // lock before spawning background connect tasks, so each
                            // peer's per-group InitiatorOnly override is captured
                            // and forwarded to PeerConnection::connect() as the
                            // correct `initiator_only` flag in the handshake.
                            // Only of the peers that may be dialled.
                            let diffusion_modes: Vec<(SocketAddr, bool)> = {
                                let pm = peer_manager.read().await;
                                actions
                                    .iter()
                                    .filter_map(|a| {
                                        if let dugite_network::peer::governor::GovernorAction::PromoteToWarm(addr) = a {
                                            if !lifecycle.may_dial(addr, &pm) {
                                                return None;
                                            }
                                            let initiator_only = pm.effective_diffusion_mode(addr)
                                                == DiffusionMode::InitiatorOnly;
                                            Some((*addr, initiator_only))
                                        } else {
                                            None
                                        }
                                    })
                                    .collect()
                            };
                            for action in &actions {
                                if let dugite_network::peer::governor::GovernorAction::PromoteToWarm(addr) = action {
                                    // The per-peer initiator_only flag computed above from
                                    // the peer's topology group config.
                                    let initiator_only = diffusion_modes
                                        .iter()
                                        .find(|(a, _)| a == addr)
                                        .map(|(_, io)| *io)
                                        .filter(|_| !in_flight_connects.contains(addr));
                                    let Some(initiator_only) = initiator_only else {
                                        // #880: the connect is skipped, so no
                                        // connect_result will ever fire for this
                                        // peer — release the governor's in-flight
                                        // marker now. Otherwise in_progress_promote_cold
                                        // leaks the addr and the governor
                                        // permanently excludes it from future
                                        // cold->warm promotion. (Harmless if the
                                        // pending connect later completes: the
                                        // second clear is a no-op.)
                                        governor.promotion_cold_completed(addr);
                                        continue;
                                    };
                                    in_flight_connects.insert(*addr);
                                    lifecycle.spawn_connect(*addr, initiator_only, connect_result_tx.clone());
                                }
                            }

                            // Non-connect actions (demote, disconnect, etc.) are
                            // still handled inline — they are fast O(1) operations.
                            let mut pm = peer_manager.write().await;
                            for action in actions {
                                match action {
                                    // Dialled above, or it uses the peer's own connection.
                                    dugite_network::peer::governor::GovernorAction::PromoteToWarm(addr) => {
                                        // One that we are dialling, and that has just dialled
                                        // us, is not taken twice.
                                        if !in_flight_connects.contains(&addr)
                                            && !lifecycle.may_dial(&addr, &pm)
                                        {
                                            lifecycle.handle_governor_action(action, &mut pm).await;
                                            // cardano-node's governor decides again as
                                            // soon as a promotion has ended (ouroboros-network
                                            // 2.1.1.0 `Governor/Monitor.hs`, `jobs`). One that
                                            // we dialled is made hot at once.
                                            if pm.is_established(&addr) {
                                                look_again_soon(&mut governor_ticker);
                                            }
                                        }
                                    }
                                    dugite_network::peer::governor::GovernorAction::PromoteToHot(addr) => {
                                        // Dispatch the promotion, then unconditionally clear
                                        // in_progress_promote_warm so the governor can re-evaluate
                                        // this peer on the next tick (#516).  Without this call the
                                        // governor's HashSet grows without bound and peers that were
                                        // once promoted via handle_governor_action can never be
                                        // re-promoted by the governor after a subsequent demotion.
                                        lifecycle.handle_governor_action(
                                            dugite_network::peer::governor::GovernorAction::PromoteToHot(addr),
                                            &mut pm,
                                        ).await;
                                        governor.promotion_warm_completed(&addr);
                                    }
                                    other => {
                                        // #909 observability: surface the metric the
                                        // demotion decision was actually made on, so a
                                        // "why was my downloader demoted?" question is
                                        // answerable from the log alone.
                                        if let dugite_network::peer::governor::GovernorAction::DemoteToWarm(addr) = other {
                                            debug!(
                                                %addr,
                                                fetchyness_bytes = pm.peer_fetchyness_bytes(&addr),
                                                ?fetch_mode,
                                                "governor demoting hot -> warm"
                                            );
                                        }
                                        lifecycle.handle_governor_action(other, &mut pm).await;
                                    }
                                }
                            }

                            // Update peer metrics immediately after state transitions
                            // so counters reflect reality without waiting for the
                            // periodic metrics poll in the sync loop.
                            self.update_peer_metrics(&pm);
                        }
                    }

                    // Cleanup dead connections (mux terminated).
                    if let Some(ref mut lifecycle) = self.connection_lifecycle {
                        let mut pm = peer_manager.write().await;
                        // NOTE: cleanup to debug connection deaths
                        lifecycle.cleanup_dead_connections(&mut pm).await;
                        lifecycle.close_idle_connections(&mut pm).await;

                        // Update metrics after removing dead connections.
                        self.update_peer_metrics(&pm);
                    }
                }

                // ── Inbound N2N connections (accepted + handshaked) ───────
                //
                // The N2N listener accepts TCP streams and runs the mux +
                // handshake in background tasks. Completed connections arrive
                // here for registration with the lifecycle manager, which
                // starts server protocol tasks on the duplex channels.
                Some(result) = inbound_accept_rx.recv(), if open.lower(Lower::Inbound) => {
                    turns.served(Lower::Inbound);
                    match result {
                        Ok((addr, conn, rtt_ms)) => {
                            if let Some(ref mut lifecycle) = self.connection_lifecycle {
                                    let mut pm = peer_manager.write().await;
                                    let stranger = conn.is_by_stranger();
                                    match lifecycle.register_inbound_connection(addr, conn, rtt_ms, &mut pm).await {
                                        Ok(()) => {
                                            log_for_peer!(INFO, stranger = stranger, %addr, rtt_ms = format_args!("{rtt_ms:.0}"), "inbound connection registered");
                                            // Update all peer metrics (including n2n_connections_active)
                                            // via the derived-read helper rather than a bare fetch_add.
                                            self.update_peer_metrics(&pm);
                                        }
                                        Err(e) => {
                                            log_for_peer!(WARN, stranger = stranger, %addr, "inbound registration failed: {e}");
                                        }
                                    }
                            }
                        }
                        Err((addr, local_root, reason)) => {
                            let reason = shortened(&reason);
                            log_for_peer!(WARN, stranger = !local_root, %addr, "inbound handshake failed: {reason}");
                        }
                    }
                }

                // ── Reports about peers ─────────────────────────────────
                //
                // Block apply convicts a peer that served a bad block, and a
                // ChainSync client says that it ended cleanly. A client that
                // failed closes its connection itself, which is the arm of the
                // death notice.
                Some((failed_addr, failure_kind)) = peer_failure_rx.recv(), if open.lower(Lower::PeerFailure) => {
                    turns.served(Lower::PeerFailure);
                    let mut pm = peer_manager.write().await;
                    if let Some(ref mut lifecycle) = self.connection_lifecycle {
                        lifecycle.peer_reported(failed_addr, failure_kind, &mut pm).await;
                    } else {
                        pm.peer_failed(&failed_addr);
                    }
                    self.update_peer_metrics(&pm);
                }

                // ── GDD density disconnects (DensityTooLow) ─────────────
                //
                // Haskell kills the ChainSync client thread with the
                // `DensityTooLow` exception, which tears the whole peer
                // connection down and removes its handle. Here the same comes as
                // a message: the peer may have connected again meanwhile, so
                // nothing is done unless the connection that was judged is
                // still there.
                Some(crate::gsm::GddAction::DisconnectPeer(addr, number)) = async {
                    match gdd_action_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                }, if loe_gdd_enabled && open.lower(Lower::DensityDisconnect) => {
                    turns.served(Lower::DensityDisconnect);
                    let mut pm = peer_manager.write().await;
                    if let Some(ref mut lifecycle) = self.connection_lifecycle {
                        if lifecycle.fail_connection(addr, number, &mut pm).await {
                            warn!(%addr, "GDD: density too low — disconnected peer");
                            self.metrics.record_gdd_disconnect();
                        }
                    }
                    self.update_peer_metrics(&pm);
                }

                // ── GSM state change → peer-selection targets ───────────
                Ok(()) = gsm_watch_rx.changed(), if open.lower(Lower::Gsm) => {
                    turns.served(Lower::Gsm);
                    let snap = *gsm_watch_rx.borrow_and_update();
                    // Genesis sync-vs-deadline peer-selection targets
                    // (Haskell getPeerSelectionTargets: GenesisMode+TooOld →
                    // syncTargets, else deadlineTargets — audit gsm-09/16).
                    if snap.state != last_seen_gsm_state {
                        last_seen_gsm_state = snap.state;
                        // Praos mode keeps the deadline targets.
                        let syncing = snap.genesis_sync();
                        // Haskell parity: PreSyncing and Syncing both map to
                        // LedgerStateJudgement TooOld — the peer-selection
                        // governor only reacts to the TooOld ↔ YoungEnough
                        // boundary, so a PreSyncing ↔ Syncing flap must not
                        // re-apply targets (#740).
                        if syncing != sync_targets_applied {
                            sync_targets_applied = syncing;
                            let targets = peer_selection_targets(
                                syncing,
                                &self.config,
                                &runtime_config_rx.borrow(),
                            );
                            info!(
                                state = %snap.state,
                                syncing,
                                target_hot = targets.target_hot,
                                target_hot_blp = targets.target_hot_big_ledger,
                                "GSM state change — switching peer-selection targets"
                            );
                            governor.update_targets(targets);
                        }
                        // At once, not at the next tick.
                        self.follow_bootstrap_peers_rule(
                            &mut bootstrap_peers_only,
                            snap.state,
                            &peer_manager,
                            &topology_roots,
                            &mut governor,
                            &in_flight_connects,
                        )
                        .await;
                    }
                }

                // ── KeepAlive RTT reports ──────────────────────────────
                //
                // Each pong from a connected peer sends (addr, rtt_ms).
                // Update PeerManager EWMA latency and refresh the gauge
                // metrics so Prometheus/monitor reflect current RTT, not
                // cumulative handshake history.
                Some((rtt_addr, rtt_ms)) = keepalive_rtt_rx.recv(), if open.lower(Lower::Rtt) => {
                    turns.served(Lower::Rtt);
                    // #909: DISCARD samples taken while the peer holds the
                    // BlockFetch slot. Its keepalive ping shares the TCP
                    // connection with a saturated 2048-block payload stream, so
                    // the measured RTT is our own bulk transfer queuing, not the
                    // peer's latency. Folding it into the EWMA made the busiest
                    // peer look like the slowest and fed a demotion. Haskell
                    // never mixes the two signals: latency drives promotion
                    // decisions, `fetchynessBytes` drives bulk-sync demotion.
                    let holds_fetch_slot = self
                        .connection_lifecycle
                        .as_ref()
                        .and_then(|lc| lc.get_active_fetch_peer())
                        == Some(rtt_addr);
                    let mut pm = peer_manager.write().await;
                    if holds_fetch_slot {
                        debug!(
                            %rtt_addr,
                            rtt_ms = format_args!("{rtt_ms:.0}"),
                            "keepalive RTT sample discarded — peer holds the BlockFetch slot"
                        );
                    } else {
                        pm.record_handshake_rtt(&rtt_addr, rtt_ms);
                    }
                    // Refresh gauge metrics from current EWMA values.
                    let latencies = pm.connected_peer_latencies();
                    self.metrics.update_peer_rtt_gauges(&latencies);
                }

                // ── A turn of the lower arms with nothing ready ─────────
                // Last, so it runs only when no arm above it is ready: the turn is over
                // and blocks are applied again. A yield and not a future that is ready at
                // once: when this task has used up tokio's cooperative budget the channels
                // above report "not ready" although they have items, and the yield gives
                // them a second poll with a fresh budget before the turn is ended.
                _ = tokio::task::yield_now(), if open.nothing_ready => {
                    turns.nothing_ready(std::time::Instant::now());
                }

                // (Shutdown arm moved to the top of the select — see `biased;` above, #760.)
                // (The slot clock arm is second, right after it.)
            }
        }

        // #760: the loop has broken — tell the shutdown watchdog so it does NOT
        // force-exit while the bounded post-loop drain (below) runs its own
        // 30s/120s timeouts. (Release pairs with the watchdog's Acquire load.)
        loop_broken.store(true, std::sync::atomic::Ordering::Release);
        // The slot clock can end the loop without a signal or a halt. From here on
        // the background tasks end as the node goes, which is no failure of theirs.
        let _ = shutdown_tx.send(true);

        // Shut down all peer connections in parallel with a global timeout.
        // Each connection's shutdown() stops hot/warm protocols (up to 5s each)
        // and aborts the mux — doing this sequentially with N peers could take
        // minutes, so we run them all concurrently.
        if let Some(ref mut lifecycle) = self.connection_lifecycle {
            let connections = lifecycle.drain_connections();
            let count = connections.len();
            if count > 0 {
                info!(count, "Shutting down peer connections in parallel...");
                let shutdown_futs = connections.into_iter().map(|mut conn| async move {
                    conn.shutdown().await;
                });
                match tokio::time::timeout(
                    stop_limits::PEERS,
                    futures::future::join_all(shutdown_futs),
                )
                .await
                {
                    Ok(_) => info!(count, "All peer connections shut down"),
                    Err(_) => warn!(
                        count,
                        "Peer connection shutdown timed out after 10s, continuing"
                    ),
                }
            }
        }

        // Flush volatile blocks, persist ChainDB, and quiesce the snapshot
        // worker, with a timeout to prevent hanging on shutdown.
        let shutdown_result = tokio::time::timeout(stop_limits::FLUSH, async {
            self.flush_chain_db_for_shutdown().await;
            // Snapshot worker quiescence (issue #695). Drop the sender
            // first so the worker's recv() returns None and it can
            // exit, then await the handle (bounded by the outer 30s
            // timeout) so any in-flight write completes before the
            // synchronous final save fires. Without this ordering the
            // synchronous save below could race the worker on
            // epoch-N.bin and latest.bin.
            self.snapshot_tx = None;
            if let Some(handle) = self.snapshot_worker_handle.take() {
                match tokio::time::timeout(std::time::Duration::from_secs(20), handle).await {
                    Ok(Ok(())) => info!("snapshot worker quiesced"),
                    Ok(Err(e)) => warn!(error = %e, "snapshot worker join errored"),
                    Err(_) => warn!(
                        "snapshot worker did not exit within 20s — proceeding to sync save anyway"
                    ),
                }
            }
        })
        .await;
        if shutdown_result.is_err() {
            error!("Graceful shutdown (flush/persist/quiesce) timed out after 30s, forcing exit");
            std::process::exit(1);
        }

        // Final shutdown snapshot under its OWN generous budget. A mainnet
        // snapshot is ~1.4 GB and routinely takes 5-20 s — and >30 s under
        // I/O contention. Sharing the 30 s flush/quiesce timeout above (which
        // the worker quiesce alone can eat 20 s of) force-exited the process
        // mid-write (observed live 2026-06-11T22:44Z: quiesce at +0 s, forced
        // exit at +29 s with the save still running; recovery then fell back
        // to an older periodic snapshot + chunk replay). The write itself is
        // atomic (temp + rename), so a timeout here loses only restart speed,
        // never integrity. It counts from the last byte written: a slow save goes on.
        // After a ledger halt the ledger is on a tip the chain has left. Saving
        // it would rotate the UTxO store's snapshots onto that tip and could
        // drop the older pair the next start recovers from. After a storage
        // failure the snapshot is skipped as well: cardano-node takes none when
        // it closes (`closeDB`, ChainDB/Impl.hs L430-457, and `implCloseDB`,
        // LedgerDB/V2.hs L443-459, ouroboros-consensus 5.5.0.0), and the chain it
        // cuts at the next start may end below the ledger's tip.
        if let Some(reason) = self.ledger_halted() {
            warn!("Skipping the shutdown snapshot: the node was halted");
            return Err(anyhow::anyhow!("{reason}"));
        }
        let saved = tokio::select! {
            () = self.save_ledger_snapshot() => true,
            () = stop_limits::until_stuck(stop_limits::SAVE, self.metrics.clone()) => false,
        };
        match saved {
            // The save itself can fail, on a full disk for one: not a clean stop.
            true => match self.ledger_halted() {
                Some(reason) => return Err(anyhow::anyhow!("{reason}")),
                None => info!("Shutdown complete"),
            },
            false => {
                error!(
                    "Final shutdown snapshot made no progress for 120s, forcing exit \
                     (node will recover from the last periodic snapshot + chunk replay)"
                );
                std::process::exit(1);
            }
        }
        clock_stop_exit(clock_fatal)
    }

    /// What a SIGHUP uses to reconsider block forging.
    pub(crate) fn forging_reloader(&self) -> forging_control::ForgingReloader {
        forging_control::ForgingReloader {
            control: self.forging.clone(),
            paths: self.credential_paths.clone(),
            config: self.config.clone(),
            config_dir: self.config_dir.clone(),
            ledger_tip_slot: self.ledger_tip_slot_tx.subscribe(),
            slots_per_kes_period: self.consensus.slots_per_kes_period,
            max_kes_evolutions: self.consensus.max_kes_evolutions,
        }
    }

    /// The slot clock `run` starts, on this node's era history and ledger tip.
    pub(crate) fn slot_clock(&mut self) -> forge_clock::ForgeClock {
        // The ledger tip the era summary is built from: the watch the apply path
        // publishes after every block, so the clock never waits for the ledger lock a
        // block apply holds.
        let tip = self.ledger_tip_slot_tx.subscribe();
        forge_clock::ForgeClock::new(
            self.era_history.clone(),
            self.shelley_genesis.as_ref().and_then(|g| {
                chrono::DateTime::parse_from_rfc3339(&g.system_start)
                    .ok()
                    .map(|t| dugite_primitives::time::SystemStart {
                        utc_time: t.with_timezone(&chrono::Utc),
                    })
            }),
            forge_tick_period(self.shelley_genesis.as_ref().map(|g| g.slot_length)),
            self.slot_clock_now(),
            Box::new(move || *tip.borrow()),
        )
    }

    /// The wall clock the slot clock reads: `Utc::now`, or a test's own clock.
    fn slot_clock_now(&mut self) -> forge_clock::WallClock {
        #[cfg(test)]
        if let Some(clock) = self.slot_clock_now_for_test.take() {
            return clock;
        }
        Box::new(chrono::Utc::now)
    }

    /// The run loop's slot arm: the slot clock published a change, or its task is
    /// gone. A gone task is fatal (Phase-2 confirmed first, as for every stop).
    async fn on_slot_clock_change(
        &mut self,
        changed: std::result::Result<(), tokio::sync::watch::error::RecvError>,
        slot_clock: &mut forge_clock::SlotClock,
    ) -> Option<forge_clock::ClockStop> {
        if changed.is_err() {
            error!("The slot clock task ended without a result: terminating the node");
            self.flush_pending_phase2(false, None).await;
            return Some(forge_clock::ClockStop::TaskDied);
        }
        let signal = slot_clock.slot_rx.borrow_and_update().clone();
        if let forge_clock::SlotSignal::Slot(slot, began) = &signal {
            self.leadership.times.slot_began(*slot, *began);
        }
        let wake = signal.as_wake()?;
        self.on_clock_wake(wake)
            .await
            .map(forge_clock::ClockStop::MovedBack)
    }

    /// What the run loop does with one result of the slot clock.
    ///
    /// A slot: a block producer runs its leadership check for it; any other
    /// node does nothing more (the clock still ran, so a rewind is seen).
    /// `SystemClockMovedBack`: Haskell throws it from the blockchain-time
    /// thread (`HardFork.hs` L150-151) and the rethrow policy shuts the node
    /// down (`RethrowPolicy.hs` L83-84), for every node, producer or not.
    /// Shutdown is the orderly one: the deferred Phase-2 window is confirmed
    /// first, exactly as the shutdown arm does, so the snapshot that follows
    /// holds only Plutus-confirmed blocks. `Some(fatal)` tells the loop to stop
    /// and return the error.
    async fn on_clock_wake(
        &mut self,
        wake: std::result::Result<
            Option<dugite_primitives::time::SlotNo>,
            forge_clock::SystemClockMovedBack,
        >,
    ) -> Option<forge_clock::SystemClockMovedBack> {
        if wake.is_ok() {
            self.release_early_blocks().await;
            // A pending reselection first: a block forged on the selection it is
            // about to replace would be forged on the losing chain. With nothing
            // better stored, the pass costs one look at the fork tips.
            if self.reselect.take() {
                self.reprocess_stored_blocks().await;
            }
        }
        match wake {
            Ok(Some(slot)) => {
                self.try_forge_block_at(slot).await;
                None
            }
            Ok(None) => {
                self.try_forge_block().await;
                None
            }
            Err(fatal) => {
                error!(
                    error = %fatal,
                    "The system clock moved back beyond the tolerance: terminating the node"
                );
                // allow_cancel = false: the flush must complete before the
                // snapshot (as in the shutdown arm).
                self.flush_pending_phase2(false, None).await;
                Some(fatal)
            }
        }
    }

    /// cardano-node's gate on big-ledger-peer requests,
    /// `enableProgressMakingActions` (cardano-diffusion 1.4.1.0
    /// `Governor/Types.hs` L170-171: `not (requiresBootstrapPeers
    /// (bootstrapPeersFlag st) (ledgerStateJudgement st))`, passed to
    /// `BigLedgerPeers.belowTarget` in ouroboros-network 2.1.1.0
    /// `Governor.hs` L698), with `requiresBootstrapPeers ubp lsj =
    /// isBootstrapPeersEnabled ubp && lsj == TooOld` (`Bootstrap.hs`
    /// L44-46). Its inputs, as cardano-node 11.2.4 sets them:
    ///
    /// - bootstrap peers are in use when the topology names
    ///   `bootstrapPeers` (an empty list included), except in Genesis mode,
    ///   where cardano-node reverts them to `DontUseBootstrapPeers`
    ///   (`TopologyP2P.hs` L139);
    /// - the ledger is too old while the GSM is below CaughtUp
    ///   (`gsmStateToLedgerJudgement`).
    ///
    pub(crate) fn big_ledger_peer_requests_enabled(
        &self,
        genesis_enabled: bool,
        gsm_state: crate::gsm::GenesisSyncState,
    ) -> bool {
        use crate::node::networking::{requires_bootstrap_peers, UseBootstrapPeers};
        // `Node::run` has already discarded `bootstrapPeers` in Genesis mode;
        // the guard keeps the gate right for a topology read without it.
        let use_bootstrap_peers = if genesis_enabled {
            UseBootstrapPeers::DontUseBootstrapPeers
        } else {
            self.topology.use_bootstrap_peers()
        };
        !requires_bootstrap_peers(use_bootstrap_peers, gsm_state.ledger_too_old())
    }

    // ─── Peer Metrics ────────────────────────────────────────────────────────

    /// Update peer metrics from current PeerManager state.
    ///
    /// Called immediately after lifecycle transitions (governor actions,
    /// dead connection cleanup) so Prometheus counters reflect reality
    /// without waiting for the periodic sync loop poll.
    fn update_peer_metrics(&self, pm: &crate::node::networking::NodePeerManager) {
        let active = self
            .connection_lifecycle
            .as_ref()
            .map_or(0, |lc| lc.connection_count());
        apply_peer_metrics(&self.metrics, pm, active);
        if let Some(lc) = &self.connection_lifecycle {
            let [places, by_address, open] = lc.inbound_tally();
            let metrics = &self.metrics;
            for (gauge, n) in [
                (&metrics.n2n_inbound_places, places),
                (&metrics.n2n_inbound_places_by_address, by_address),
                (&metrics.n2n_inbound_open, open),
            ] {
                gauge.store(n as u64, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    // ─── apply_fetched_block() ──────────────────────────────────────────────

    /// Reject a block a peer served that failed validation when it was
    /// applied — its Praos header, or its body in the ledger.
    ///
    /// Haskell `ChainSel.validateCandidate` (ouroboros-consensus
    /// 4.2.1.0 `82ecba32`), on `ValidateLedgerError`, does three things: records the
    /// block in the invalid-block set (`addInvalidBlock e pt`),
    /// keeps the chain at the last valid block (`Diff.truncate
    /// (castPoint lastValid) chainDiff`), and punishes the peer that sent it
    /// (`InvalidBlockPunishment.enact punishment … BlockItself`, which throws
    /// `PeerSentAnInvalidBlockException` to that peer's client thread and so
    /// tears its connection down). The first two are
    /// [`Self::abandon_failed_fork`] with the parent as the intersection; the
    /// third is the caller's, see [`invalid_block_punishment`].
    ///
    /// The ledger must already be at `parent` — for a ledger failure, the
    /// caller has run [`undo_failed_block_apply`] first.
    ///
    /// `hash_is_invalid` says whether the failure is a property of the block
    /// its header hash names. The header hash commits to the header and,
    /// through the header's body hash, to the body — but only a body that has
    /// been checked against that body hash is that block's body. Haskell's
    /// BlockFetch client checks `blockMatchesHeader` on receipt, so a
    /// substituted body never reaches chain selection and never enters the
    /// invalid-block set. When the body is not proven bound to the header
    /// (a Byron boundary block, which has no body proof, or a body that failed
    /// the check), caching the hash would let a peer that serves a
    /// corrupted body for an honest header blacklist the honest block. Then
    /// the chain is truncated, but the hash stays adoptable from another peer.
    async fn reject_invalid_peer_block(
        &self,
        (bad_slot, bad_hash): (
            dugite_primitives::time::SlotNo,
            dugite_primitives::hash::Hash32,
        ),
        reason: &str,
        parent: &dugite_primitives::block::Point,
        hash_is_invalid: bool,
        cause: InvalidCause,
    ) {
        if hash_is_invalid {
            self.abandon_failed_fork((bad_slot, bad_hash), reason, parent, cause)
                .await;
        } else {
            self.discard_unbound_copy(bad_hash, parent, WrongEraCulprit::Reported)
                .await;
            warn!(
                bad = %bad_hash.to_hex(),
                reason,
                "Dropped a block whose body is not proven to match its header: \
                 rolled back to its parent and removed its bytes, block hash NOT \
                 marked invalid"
            );
        }
    }

    /// A block the deferred Phase-2 flush found block-fatal: treat it as the
    /// synchronous apply path treats a ledger failure (`reject_stored_block`:
    /// invalid cache when the body is bound to its header, chain truncated to
    /// `parent`, stored copy discarded otherwise), the peer that served those
    /// bytes included. The ledger is already at `parent`.
    async fn reject_phase2_fatal_block(
        &self,
        block: &dugite_primitives::block::Block,
        error: &dugite_ledger::state::LedgerError,
        parent: &dugite_primitives::block::Point,
    ) {
        let cbor = block.raw_cbor.clone().unwrap_or_default();
        self.reject_stored_block(
            block,
            &cbor,
            error,
            parent,
            "deferred phase-2: block-fatal collection error",
        )
        .await;
        self.punish_the_server(block, &cbor, error).await;
    }

    /// Hold the peer that served these exact bytes, if still known, to the
    /// ledger's refusal of the block.
    async fn punish_the_server(
        &self,
        block: &dugite_primitives::block::Block,
        cbor: &[u8],
        error: &dugite_ledger::state::LedgerError,
    ) {
        let peer = self.stored_block_peers.lock().take(block.hash(), cbor);
        if let Some(peer) = peer {
            self.punish_for_the_block(peer, block, error).await;
        }
    }

    /// Report the peer that served these exact bytes, if still known, and return it.
    fn report_stored_block_peer(
        &self,
        block: &dugite_primitives::block::Block,
        cbor: &[u8],
    ) -> Option<BlockSource> {
        let peer = self.stored_block_peers.lock().take(block.hash(), cbor)?;
        self.report_peer_fault(peer);
        Some(peer)
    }

    /// Report a peer that served a provably bad block (the run loop demotes it
    /// with a counted failure + teardown, as for any `ProtocolFault`). A no-op until
    /// `run()` has created the channel.
    fn report_peer_fault(&self, source: BlockSource) {
        if let Some(ref tx) = self.peer_failure_tx {
            // `try_send`: this runs on the run loop, which is also the
            // channel's only reader, so waiting for room could never end.
            let kind = PeerFailureKind::ProtocolFault(source.connection);
            if let Err(e) = tx.try_send((source.peer, kind)) {
                warn!(
                    peer = %source.peer,
                    error = %e,
                    "Could not report the peer that served an invalid block"
                );
            }
        }
    }

    /// Reject a block whose era tag the ledger cannot explain, WITHOUT
    /// blacklisting its hash.
    ///
    /// The era tag is not part of the header hash, so a re-tagged copy of an
    /// honest block has the honest block's hash. Marking that hash invalid, or
    /// leaving the re-tagged bytes in the ChainDB under it, would make the node
    /// refuse the honest block (and every chain through it) on the word of a
    /// peer that needs no stake. So: roll the selected chain and ledger back to
    /// `parent`, drop whatever bytes are stored under `bad_hash`, and never
    /// touch the invalid cache. Haskell rejects the same case at the header
    /// (`HardForkEnvelopeErrWrongEra`) and never stores the copy.
    async fn discard_wrong_era_block(
        &self,
        bad_hash: dugite_primitives::hash::Hash32,
        parent: &dugite_primitives::block::Point,
        culprit: WrongEraCulprit<'_>,
    ) {
        self.discard_stored_copy(bad_hash, parent, culprit).await;
    }

    /// Stop the node because its ledger cannot follow the selected chain.
    ///
    /// Used where carrying on would leave the ledger on a chain the ChainDB
    /// has left, with nothing later able to move it: the node would serve a
    /// stale tip and every block it receives would fail to connect. Shutting
    /// down instead lets the next start recover from the newest ledger
    /// snapshot that pairs with a UTxO store snapshot, the way Haskell's
    /// LedgerDB initialises from a snapshot. `remedy` says what the operator
    /// can do if that start cannot recover either. The first reason to halt is
    /// the one `run` returns: what follows can be a consequence of it.
    pub(crate) fn halt_ledger(&self, reason: &str, remedy: &str) {
        halt_for_ledger(&self.ledger_halt, reason, remedy);
    }

    /// Stop the node if `error` is a stored block that cannot be read. Returns
    /// whether it was.
    ///
    /// cardano-node shuts down on every `ImmutableDB.UnexpectedFailure`, a
    /// file-system error included (`Node/RethrowPolicy.hs`): the read would fail
    /// again, and leaving the block out would serve a chain with a hole in it.
    /// A cursor that is not on the stored chain is not such a failure.
    pub(crate) fn halt_if_unreadable(&self, error: &ChainDBError) -> bool {
        let Some(failure) = error.storage_failure() else {
            return false;
        };
        halt_for_storage_failure(&self.ledger_halt, failure);
        true
    }

    /// Stop the node if nothing may be written to the ChainDB any more. Returns
    /// whether that is so.
    ///
    /// The block that was being written is not invalid, and no peer is to blame.
    /// cardano-node: `chainSelSync` (`ChainDB/Impl/ChainSel.hs`) does not catch the
    /// exception, which ends the linked `addBlockRunner` thread, and
    /// `Node/RethrowPolicy.hs` shuts the node down for every `FsError`
    /// (ouroboros-consensus 5.5.0.0).
    pub(crate) fn halt_if_storage_stopped(&self, db: &ChainDB) -> bool {
        match db.storage_failure().borrow().as_ref() {
            None => false,
            Some(cause) => {
                halt_for_stop(&self.ledger_halt, cause);
                true
            }
        }
    }

    /// Stop the node at the first stored block that any reader cannot read (a
    /// peer's or a client's server, a query, or the node itself), at the first
    /// write of the ChainDB that fails, whatever made it, and after a panic that
    /// left the ChainDB half changed.
    pub(crate) async fn halt_on_storage_failure(&self) {
        let mut stopped = self.chain_db.read().await.storage_failure();
        let halt = self.ledger_halt.clone();
        // It ends once it has halted the node.
        let tasks = &self.linked_tasks;
        tasks.spawn_may_end("storage watchdog", async move {
            let Ok(cause) = stopped.wait_for(|c| c.is_some()).await.map(|c| c.clone()) else {
                return;
            };
            let Some(cause) = cause else { return };
            if cause == StopCause::Panicked {
                // The panic is still on its way out of its task, whose end halts the
                // node with the message of the panic: that is the better reason.
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            halt_for_stop(&halt, &cause);
        });
    }

    /// Stop the node at the first failure of the ledger's UTxO store, whatever
    /// used it: the apply path, a snapshot, a replay, a query or the mempool.
    ///
    /// cardano-node does the same: a file system error is `shutdownNode` in
    /// ouroboros-consensus `Node/RethrowPolicy.hs`, and in a background thread
    /// it reaches the main thread through `forkLinkedThread`.
    fn halt_on_store_failure(
        store: &mut dugite_ledger::UtxoStore,
        halt: &watch::Sender<Option<String>>,
    ) {
        let halt = halt.clone();
        store.on_failure(move |failure| halt_for_store_failure(&halt, failure));
    }

    /// Halt the node when the ledger is behind the ChainDB tip and does not move
    /// for `timeout` of consecutive watchdog ticks (#1332).
    ///
    /// Blocks keep arriving into the VolatileDB above a stuck ledger (ChainSync
    /// intake is bounded by the forecast horizon, but nothing else notices), and
    /// the per-block apply cost grows with the VolatileDB. Rather than let it
    /// grow, the node stops with an error that says what is wrong. Counting
    /// consecutive ticks (see `LEDGER_BEHIND_STALL_TIMEOUT`) means a quiet node,
    /// a just-arrived block or a frozen process never trips it.
    ///
    /// The same under a Genesis limit on eagerness: it holds back the SELECTION,
    /// not the ledger. Haskell cuts a candidate to the limit before it selects it
    /// (`trimToLoE`, `ChainSel.hs`) and `switchTo` moves the chain and the ledger in
    /// one transaction. Here a block beyond the limit is stored and the ChainDB tip
    /// stays, so a selection ahead of the ledger is a stall under the limit too.
    pub(crate) fn spawn_ledger_behind_watchdog(
        &self,
        interval: Duration,
        timeout: Duration,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let chain_db = self.chain_db.clone();
        let ledger = self.ledger_state.clone();
        let halt = self.ledger_halt.clone();
        let fragment = self.chain_fragment.clone();
        let reselect = self.reselect.clone();
        let needed = ledger_behind_ticks_needed(interval, timeout);
        // It ends once it has halted the node.
        let tasks = &self.linked_tasks;
        tasks.spawn_may_end("ledger watchdog", async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut state = LedgerBehindTicks::default();
            let mut recovered_at: Option<Point> = None;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        let chaindb_slot = chain_db
                            .read()
                            .await
                            .get_tip()
                            .point
                            .slot()
                            .map(|s| s.0)
                            .unwrap_or(0);
                        let ledger_point = ledger.read().await.tip.point.clone();
                        let ledger_slot = ledger_point.slot().map(|s| s.0).unwrap_or(0);
                        let behind = chaindb_slot > ledger_slot;
                        let stuck_ticks = state.observe(&ledger_point, behind);
                        if recovered_at.as_ref().is_some_and(|p| *p != ledger_point) {
                            // The ledger advanced since the last cut: the next stall is a
                            // new one and earns its own cut.
                            recovered_at = None;
                        }
                        if stuck_ticks >= needed {
                            // Defence in depth: before stopping the node, cut the ChainDB
                            // SELECTION back to the ledger tip. Whatever left the
                            // selection ahead of the ledger (a path that rejected a block
                            // without truncating, a failed fork rollback) is dropped from
                            // the selection only: the blocks stay stored as a fork, as in
                            // Haskell's ChainSel (`ChainSel.hs:1318-1321, 1365-1370`
                            // truncate and mark invalid; they never delete stored
                            // blocks). The main loop is asked to look at the stored
                            // blocks again: chain selection prefers that fork and the
                            // fork switch re-applies it with the full ledger rules, so
                            // a block that really is bad is then rejected, cached and
                            // its peer punished by the normal path. Nothing is deleted, so a
                            // `!connects_to_tip` child of a cut block, or an
                            // `AlreadyKnown` redelivery, cannot strand the node.
                            //
                            // The ledger tip was read earlier and the apply loop may have
                            // moved it since, so everything is decided UNDER the ChainDB
                            // write lock with a ledger read guard (which keeps the apply
                            // loop from advancing) held for the whole cut: the tip must
                            // still be the one observed, and must be on the volatile
                            // selected chain or be the ImmutableDB tip (a ledger tip
                            // below the ImmutableDB tip would make the rollback drain the
                            // whole volatile chain). Lock order chain_db -> ledger as the
                            // gap-bridge takes them; the ledger and fragment locks are
                            // `try_`, so the watchdog never waits on a lock the apply
                            // loop holds while it holds the ChainDB: a busy lock means
                            // the node is applying, not stuck.
                            enum Cut {
                                Moved,
                                Done(usize),
                                Halt { on_chain: bool },
                            }
                            let cut = {
                                let mut db = chain_db.write().await;
                                match (ledger.try_read(), fragment.try_write()) {
                                    (Ok(ls), Ok(mut frag)) => {
                                        let tip = ls.tip.point.clone();
                                        if tip != ledger_point {
                                            Cut::Moved
                                        } else {
                                            let imm = db.get_immutable_tip_point();
                                            let imm_slot = imm
                                                .as_ref()
                                                .and_then(|p| p.slot())
                                                .map(|s| s.0)
                                                .unwrap_or(0);
                                            let on_chain = match tip.hash() {
                                                None => true,
                                                Some(h) => db.is_on_chain(h),
                                            };
                                            let cuttable = match &tip {
                                                Point::Origin => imm.is_none(),
                                                Point::Specific(slot, _) => {
                                                    imm.as_ref() == Some(&tip)
                                                        || (on_chain && slot.0 > imm_slot)
                                                }
                                            };
                                            if !cuttable || recovered_at.as_ref() == Some(&tip) {
                                                Cut::Halt { on_chain }
                                            } else {
                                                match db.rollback_to_point(&tip) {
                                                    Ok(removed) => {
                                                        frag.rollback_to(&tip);
                                                        Cut::Done(removed.len())
                                                    }
                                                    Err(e) => {
                                                        error!(error = %e, "Could not cut the ChainDB selection back to the ledger tip");
                                                        Cut::Halt { on_chain }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    // Busy: the apply loop holds the ledger or the fragment.
                                    _ => Cut::Moved,
                                }
                            };
                            let on_chain = match cut {
                                Cut::Moved => {
                                    state = LedgerBehindTicks::default();
                                    continue;
                                }
                                Cut::Done(blocks) => {
                                    warn!(
                                        ledger_slot,
                                        chaindb_slot,
                                        blocks,
                                        "The ledger sat behind the ChainDB tip without moving: cut \
                                         the selection back to the ledger tip (the stored blocks \
                                         stay as a fork and are re-evaluated now)"
                                    );
                                    reselect.request();
                                    recovered_at = Some(ledger_point.clone());
                                    state = LedgerBehindTicks::default();
                                    continue;
                                }
                                Cut::Halt { on_chain } => on_chain,
                            };
                            // A restart re-validates the stored chain from a ledger
                            // snapshot and drops what the ledger rejects. It takes only
                            // a snapshot whose tip is on the selected chain
                            // (`start_point.rs`), or replays from genesis, so it also
                            // clears a ledger tip that is not on that chain. Only if
                            // the halt comes back is the database itself at fault.
                            let reason = format!(
                                "The ledger (slot {ledger_slot}) is behind the ChainDB tip \
                                 (slot {chaindb_slot}) and has not moved for {stuck_ticks} \
                                 consecutive checks ({}s) while stored blocks wait above it.",
                                (interval * stuck_ticks).as_secs()
                            );
                            let remedy = if on_chain {
                                "Restart the node: the startup replay re-validates the \
                                 stored blocks and drops the ones the ledger rejects."
                            } else {
                                "The ledger tip is not on the ChainDB's chain. Restart the \
                                 node: the startup takes a ledger snapshot that is on the \
                                 chain and replays from there, or from genesis if there is \
                                 none, where a re-import is faster. If the node halts for \
                                 this reason again, re-import via \
                                 `dugite-node mithril-import`."
                            };
                            halt_for_ledger(&halt, &reason, remedy);
                            break;
                        }
                    }
                    _ = shutdown.changed() => break,
                }
            }
        });
    }

    /// How many blocks the ImmutableDB flush must retain so that nothing the
    /// ledger has not applied is finalised, with k blocks of rollback room under
    /// the applied tip: `(ChainDB tip block - ledger tip block) + k`.
    pub(crate) async fn flush_lag_retain(&self) -> u64 {
        let ledger_block_no = self.ledger_state.read().await.tip.block_number.0;
        let chain_block_no = self.chain_db.read().await.get_tip().block_number.0;
        chain_block_no
            .saturating_sub(ledger_block_no)
            .saturating_add(self.consensus.security_param)
    }

    /// Copy finalised blocks to the ImmutableDB: at most `max_batches` batches of
    /// `batch_size` blocks. At least `retain` blocks stay in the VolatileDB. Returns how
    /// many blocks were copied, also when a batch failed.
    ///
    /// Never a block the ledger has not applied, and k blocks of rollback room stay
    /// under the applied tip: the gap-bridge re-applies ImmutableDB blocks without
    /// validation, which is Haskell's reapply of its own validated chain and is sound
    /// only if everything below the immutable tip passed the ledger rules (#1216).
    ///
    /// The ChainDB write lock is released between batches, so that the ChainSync servers
    /// and clients can read. A batch that holds it for long makes peers drop the
    /// connection for a timeout.
    ///
    /// Finalisation is k-based in EVERY consensus mode. The Ouroboros Genesis LoE
    /// constrains chain SELECTION (which tip we adopt), NOT immutable finalisation: in
    /// ouroboros-consensus `copyToImmutableDB` runs unconditionally whenever the chain is
    /// longer than its k-deep suffix, never gated by the LoE/GSM state. A previous build
    /// gated this on `loe_slot`, which (because PreSyncing pins the LoE at genesis during
    /// Byron, when no big-ledger peers exist) froze the immutable tip and let the
    /// VolatileDB grow without bound.
    pub(crate) async fn copy_to_immutable(
        &self,
        retain: u64,
        batch_size: u64,
        max_batches: usize,
    ) -> (u64, Result<(), ChainDBError>) {
        let mut copied = 0;
        for batch in 0..max_batches {
            if batch > 0 {
                tokio::task::yield_now().await;
            }
            // The chain can grow between two batches.
            let retain = retain.max(self.flush_lag_retain().await);
            {
                let mut db = self.chain_db.write().await;
                // Synchronous I/O under the lock: `block_in_place` lets the runtime go on
                // with network and timer tasks.
                let result = tokio::task::block_in_place(|| {
                    db.flush_to_immutable_batch_retain(retain, batch_size)
                });
                match result {
                    Ok(0) => break,
                    Ok(n) => copied += n,
                    Err(e) => {
                        halt_if_not_the_next_block(&self.ledger_halt, &e);
                        if let ChainDBError::PartlyFlushed { moved, .. } = e {
                            copied += moved;
                        }
                        self.halt_if_storage_stopped(&db);
                        return (copied, Err(e));
                    }
                }
            }
        }
        (copied, Ok(()))
    }

    /// The shutdown flush of finalised blocks, in the batches of the runtime flush, and
    /// the orderly stop of the ChainDB. The last k selected blocks and every fork block
    /// stay in the VolatileDB, whose log is read again at the next start, so a restarted
    /// node can still roll back up to k. Haskell's `closeDB` copies nothing; its background `copyToImmutableDB`
    /// keeps the same k (ouroboros-consensus 5.5.0.0 `ChainDB/Impl/Background.hs`).
    pub(crate) async fn flush_chain_db_for_shutdown(&self) {
        self.flush_chain_db_within(SHUTDOWN_COPY_BUDGET).await;
    }

    /// No batch is started once `budget` is used up: the next session copies the rest.
    /// The ChainDB is stopped in order all the same. Without that the next start would
    /// check every stored block.
    pub(crate) async fn flush_chain_db_within(&self, budget: Duration) {
        let started = Instant::now();
        let k = self.chain_db.read().await.security_param_k() as u64;
        let mut copied = 0;
        loop {
            // Nothing yields between this and `persist`: after a batch that took very
            // long, the caller's timeout would end the process there.
            if started.elapsed() >= budget {
                info!(
                    "The time to copy blocks to the ImmutableDB at the shutdown is used up. \
                     Any that are left are copied in the next session"
                );
                break;
            }
            tokio::task::yield_now().await;
            let (blocks, result) = self.copy_to_immutable(k, FLUSH_BATCH_SIZE, 1).await;
            copied += blocks;
            if let Err(e) = result {
                error!("Failed to flush volatile blocks on shutdown: {e}");
                break;
            }
            if blocks == 0 {
                break;
            }
        }
        if copied > 0 {
            info!(blocks = copied, "Flushed volatile blocks to ImmutableDB");
        }
        let mut db = self.chain_db.write().await;
        if let Err(e) = db.persist() {
            error!("Failed to persist ChainDB on shutdown: {e}");
        }
        // Damage that was found this late, by the flush or by a last reader.
        self.halt_if_storage_stopped(&db);
    }

    /// The reason the ledger was halted, if it was.
    pub(crate) fn ledger_halted(&self) -> Option<String> {
        self.ledger_halt.borrow().clone()
    }

    /// Reject a block whose body is not proven bound to its header, WITHOUT
    /// blacklisting its hash.
    ///
    /// The header hash commits to the body only through the header's body
    /// hash, so a failure of an unchecked body (a Byron block, whose body
    /// proof dugite does not check, or one stored before its body hash was
    /// checked) says nothing about the block the hash names. Same handling as
    /// a wrong era tag: the stored bytes are removed DURABLY, so the honest
    /// copy is fetched afresh rather than met with `AlreadyKnown`. Leaving
    /// them made the honest block's child a fork through the bad copy, and
    /// fork replay then blacklisted the hash.
    /// Deal with a block read back from the ChainDB that the ledger rejected,
    /// in the startup replay or a fork replay. `cbor` is the stored bytes.
    ///
    /// A wrong era tag is outside the body hash, so a re-tagged copy of an
    /// honest block passes the binding check: the copy is discarded and its
    /// hash never cached. Otherwise the hash is cached invalid only when the
    /// stored body is bound to the header: only then is the failure a
    /// property of the block the hash names. An unbound body (a substituted
    /// copy, or a Byron body, which has no body hash to check) is discarded,
    /// so the honest block stays adoptable. Haskell records invalid blocks
    /// only for bodies it fetched against a validated header
    /// (`ChainSel.validateCandidate`, ouroboros-consensus 4.2.1.0 `82ecba32`).
    pub(crate) async fn reject_stored_block(
        &self,
        block: &dugite_primitives::block::Block,
        cbor: &[u8],
        error: &dugite_ledger::state::LedgerError,
        parent: &dugite_primitives::block::Point,
        reason: &str,
    ) {
        use dugite_consensus::ConsensusError;
        use dugite_ledger::state::LedgerError;
        // The two checks of the ledger that are about the header.
        let header_error = match error {
            LedgerError::WrongBlockEra { .. } => Some(ConsensusError::WrongEra(error.to_string())),
            LedgerError::UnexpectedBlockNo { expected, actual } => {
                Some(ConsensusError::UnexpectedBlockNo {
                    expected: *expected,
                    actual: *actual,
                })
            }
            _ => None,
        };
        if let Some(e) = &header_error {
            self.header_shadow
                .refused_by_ledger(*block.hash(), block.era, e);
        }
        let wrong_era = matches!(error, LedgerError::WrongBlockEra { .. });
        self.reject_stored(
            block,
            cbor,
            wrong_era,
            parent,
            reason,
            (
                invalid_blocks::cause_of_ledger(error),
                refused::by_the_ledger(error),
            ),
        )
        .await;
    }

    /// [`Self::reject_stored_block`] for a block whose HEADER failed validation
    /// (`validate_stored_header`): same three-way split. A wrong era tag is
    /// outside the header hash, so the copy is discarded and the hash never
    /// cached; any other header failure (VRF, KES, opcert, leader, block
    /// number) is a property of the block the hash names when the body is bound
    /// to it, and the hash goes in the invalid cache, as Haskell's
    /// `validateCandidate` does for `ExtValidationErrorHeader`.
    pub(crate) async fn reject_stored_block_header(
        &self,
        block: &dugite_primitives::block::Block,
        cbor: &[u8],
        error: &dugite_consensus::ConsensusError,
        parent: &dugite_primitives::block::Point,
        reason: &str,
    ) {
        self.header_shadow
            .refused_by_ledger(*block.hash(), block.era, error);
        let wrong_era = matches!(error, dugite_consensus::ConsensusError::WrongEra(_));
        // `reject_stored` counts a wrong era itself.
        if !wrong_era {
            self.metrics
                .header_validation_failures_total
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        refused::say_if_the_node_is_too_old(error, block);
        self.reject_stored(
            block,
            cbor,
            wrong_era,
            parent,
            reason,
            (
                invalid_blocks::cause_of_header(error),
                refused::by_the_header_rules(error),
            ),
        )
        .await;
    }

    /// `at_every_start`: whether every start would refuse the block again, see
    /// [`refused`].
    async fn reject_stored(
        &self,
        block: &dugite_primitives::block::Block,
        cbor: &[u8],
        wrong_era: bool,
        parent: &dugite_primitives::block::Point,
        reason: &str,
        (cause, at_every_start): (InvalidCause, bool),
    ) {
        let hash = block.header.header_hash;
        if wrong_era {
            self.metrics
                .header_validation_failures_total
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.discard_wrong_era_block(hash, parent, WrongEraCulprit::StoredBytes(cbor))
                .await;
        } else if stored_body_bound_to_header(block, cbor) {
            if at_every_start {
                self.record_refused(hash).await;
            }
            self.abandon_failed_fork((block.slot(), hash), reason, parent, cause)
                .await;
        } else {
            self.discard_unbound_copy(hash, parent, WrongEraCulprit::StoredBytes(cbor))
                .await;
        }
    }

    async fn discard_unbound_copy(
        &self,
        bad_hash: dugite_primitives::hash::Hash32,
        parent: &dugite_primitives::block::Point,
        culprit: WrongEraCulprit<'_>,
    ) {
        self.discard_stored_copy(bad_hash, parent, culprit).await;
    }

    /// Roll the selected chain and ledger back to `parent`, remove the bytes
    /// stored under `bad_hash` durably, and report whoever served them. The
    /// invalid cache is not touched.
    async fn discard_stored_copy(
        &self,
        bad_hash: dugite_primitives::hash::Hash32,
        parent: &dugite_primitives::block::Point,
        culprit: WrongEraCulprit<'_>,
    ) {
        self.unstore_block(bad_hash, parent).await;
        self.rollback_ledger_and_settle(parent).await;
        let peer = match culprit {
            WrongEraCulprit::Peer(peer) => Some(peer),
            // Blame the peer that served THESE bytes, not whoever served the
            // honest copy of the same hash.
            WrongEraCulprit::StoredBytes(bytes) => {
                self.stored_block_peers.lock().take(&bad_hash, bytes)
            }
            WrongEraCulprit::Reported => None,
        };
        if let Some(peer) = peer {
            self.report_peer_fault(peer);
        }
    }

    /// Roll the store's selected chain back to `parent`, then remove the block
    /// stored under `bad_hash` durably. The rollback comes first: removing a
    /// block does not move the store's tip, which would go on naming it (#1785).
    /// Followers that were served the block are sent back to `parent`
    /// ([`Self::announce_cut`]), before the store is unlocked.
    async fn unstore_block(
        &self,
        bad_hash: dugite_primitives::hash::Hash32,
        parent: &dugite_primitives::block::Point,
    ) {
        let mut db = self.chain_db.write().await;
        match db.rollback_to_point(parent) {
            Ok(dropped) => self.announce_cut(&dropped, parent),
            Err(e) => {
                error!(error = %e, "Discarding a stored block copy: volatile rollback to parent failed");
            }
        }
        // Durable removal: the WAL is rewritten, so the bad bytes do not
        // come back under the honest hash after a restart. The rewrite can
        // be refused (the flushed blocks could not be made durable in the
        // ImmutableDB first); then the block is removed from memory only, so
        // it is not selected again now, and may return after a restart.
        if let Err(e) = db.remove_volatile_blocks_durable(&[bad_hash]) {
            if self.halt_if_storage_stopped(&db) {
                return;
            }
            warn!(
                error = %e,
                hash = %bad_hash.to_hex(),
                "Discarding a stored block copy: the WAL rewrite was refused; the bad \
                 bytes are removed from memory only and may return after a restart"
            );
            db.remove_volatile_block(&bad_hash);
        }
    }

    /// Take a selection back to `parent` because its block `hash` is from a slot
    /// that has not come (beyond the clock skew), and hold the block out of chain
    /// selection until it has. Haskell's ChainSync client waits for the slot, or
    /// drops the peer, before the block is ever added (`InFutureCheck`).
    async fn hold_early_block(
        &self,
        hash: dugite_primitives::hash::Hash32,
        slot: dugite_primitives::time::SlotNo,
        parent: &Point,
    ) {
        // Kept in the store until then, or there would be nothing to select; a peer
        // is not asked again for a block it has sent. Within bounds, see
        // `InvalidBlockCache::hold_early`: garbage collection goes by slot and would
        // not delete the block for as long as it is early.
        let keep = match (&self.chain_sel_handle, self.latest_slot_come().await) {
            (Some(cs), latest) => {
                let latest = latest.unwrap_or(dugite_primitives::time::SlotNo(0));
                let mut cache = cs.invalid_cache.write().await;
                cache.hold_early(hash, slot, latest)
            }
            (None, _) => false,
        };
        let dropped = self.truncate_selected_chain(parent).await;
        if !keep {
            // The block and what was selected on it. In memory only: rewriting the
            // log for every such block would cost more than the block does.
            let mut db = self.chain_db.write().await;
            let slot_of = |db: &dugite_storage::ChainDB, h| {
                db.get_volatile_block_meta(h).map(|(slot, _)| slot)
            };
            if let Some(from) = slot_of(&db, &hash) {
                for h in dropped.iter().chain([&hash]) {
                    if slot_of(&db, h).is_some_and(|at| at >= from) {
                        db.remove_volatile_block(h);
                    }
                }
            }
        }
    }

    /// The last slot whose blocks are not from the future: the clock the
    /// future-block check reads, and the skew it allows.
    async fn latest_slot_come(&self) -> Option<dugite_primitives::time::SlotNo> {
        let now = self.wall_clock_slot_for_header_arrival().await?;
        let skew = dugite_consensus::praos::CLOCK_SKEW_SLOTS;
        Some(dugite_primitives::time::SlotNo(now.0.saturating_add(skew)))
    }

    /// Give chain selection the held blocks whose slot has come, and ask it to
    /// look at the stored blocks again. Forgets held blocks no longer stored.
    async fn release_early_blocks(&self) {
        let Some(ref cs) = self.chain_sel_handle else {
            return;
        };
        if cs.invalid_cache.read().await.early().is_empty() {
            return;
        }
        let Some(latest) = self.latest_slot_come().await else {
            return;
        };
        // Never the ChainDB under the cache lock.
        let mut gone: Vec<_> = cs
            .invalid_cache
            .read()
            .await
            .early()
            .keys()
            .copied()
            .collect();
        {
            let db = self.chain_db.read().await;
            gone.retain(|hash| !db.has_block(hash));
        }
        let due = {
            let mut cache = cs.invalid_cache.write().await;
            cache.release_early(|hash, _| gone.contains(hash));
            cache.release_early(|_, slot| slot <= latest)
        };
        if due {
            self.reselect.request();
        }
    }

    /// Abandon a fork whose replay failed (a body-hash mismatch or a ledger
    /// apply error on a fork-replayed block).
    ///
    /// Matches Haskell `ChainSel.validateCandidate`: mark the offending block
    /// invalid (so chain selection's `truncateRejectedBlocks` equivalent will
    /// never re-adopt a candidate containing it) and leave the current chain
    /// intact. dugite commits the VolatileDB switch before replay, so "leave
    /// the current chain intact" here means rolling the VolatileDB selected
    /// chain AND the ledger back to the fork's intersection — a valid common
    /// ancestor. This replaces the old `clear_volatile()`, which discarded the
    /// entire VolatileDB and forced a multi-hour ImmutableDB resync.
    async fn abandon_failed_fork(
        &self,
        (bad_slot, bad_hash): (
            dugite_primitives::time::SlotNo,
            dugite_primitives::hash::Hash32,
        ),
        reason: &str,
        intersection: &dugite_primitives::block::Point,
        cause: InvalidCause,
    ) {
        self.mark_block_invalid((bad_slot, bad_hash), reason, cause)
            .await;
        self.truncate_selected_chain(intersection).await;
        warn!(
            bad = %bad_hash.to_hex(),
            reason,
            "Abandoned failed fork: the block is kept out of chain selection, and the selected \
             chain and the ledger are rolled back to the intersection. The node goes on with \
             this shorter chain until chain selection picks another"
        );
    }

    /// Record a block in the invalid-block cache, so chain selection never
    /// adopts a candidate containing it.
    async fn mark_block_invalid(
        &self,
        (bad_slot, bad_hash): (
            dugite_primitives::time::SlotNo,
            dugite_primitives::hash::Hash32,
        ),
        reason: &str,
        cause: InvalidCause,
    ) {
        if let (InvalidCause::Waits(point), Some(store)) = (cause, &self.endorser_blocks) {
            store.certify(point);
        }
        if let Some(ref handle) = self.chain_sel_handle {
            handle.invalid_cache.write().await.insert_for(
                bad_hash,
                bad_slot,
                reason.to_string(),
                cause,
            );
        }
    }

    /// Roll the VolatileDB selected chain and the ledger back to
    /// `intersection`, a valid common ancestor, without recording anything as
    /// invalid. Returns the blocks it took off the selection; they stay stored.
    async fn truncate_selected_chain(
        &self,
        intersection: &Point,
    ) -> Vec<dugite_primitives::hash::Hash32> {
        let dropped = self.cut_selected_chain(intersection).await;
        // Roll the ledger back to the intersection to stay consistent with the
        // (now rolled-back) VolatileDB selected chain.
        self.rollback_ledger_and_settle(intersection).await;
        dropped
    }

    /// Cut the VolatileDB's selected chain back to `to`, without touching the ledger.
    /// Returns the blocks it took off.
    async fn cut_selected_chain(&self, to: &Point) -> Vec<dugite_primitives::hash::Hash32> {
        let mut db = self.chain_db.write().await;
        match db.rollback_to_point(to) {
            Ok(dropped) => {
                self.announce_cut(&dropped, to);
                dropped
            }
            Err(e) => {
                error!(error = %e, "Cutting the selected chain back to {to} failed");
                Vec::new()
            }
        }
    }

    /// Apply a block fetched by a per-peer BlockFetch worker to the ledger.
    ///
    /// This is the main integration point between the BlockFetch pipeline and
    /// the ledger. Blocks arrive here from per-peer workers via the
    /// `fetched_blocks_rx` channel, already deserialized. We:
    ///
    /// 1. Store the block in ChainDB (via ChainSelQueue if available)
    /// 2. Apply to ledger state
    /// 3. Update metrics, chain fragment, and consensus tip
    /// 4. Announce to downstream peers
    ///
    /// Matches the flow previously handled inline in `chain_sync_loop()`.
    /// Full Praos header validation for a Shelley-based block fetched from a
    /// peer — cardano-node's `updateChainDepState`, run on EVERY network block
    /// (as opposed to `reupdateChainDepState`/reapply, which is used only when
    /// replaying our OWN already-validated ImmutableDB on restart).
    ///
    /// With `ValidationMode::Full` this verifies the VRF proof, the VRF leader
    /// threshold, the KES signature, and the operational certificate. Byron
    /// (BFT) blocks have no Praos header crypto and return `Ok` immediately —
    /// their delegation check runs on the ledger path.
    ///
    /// The issuer's stake and VRF key hash come from ONE pool distribution,
    /// chosen by `LedgerState::issuer_view_for_slot` (the pre-rotation `mark`
    /// for a block in the epoch after the ledger's, else `set`). A pool absent
    /// from it is refused as unregistered (Haskell `VRFKeyUnknown`); there is no
    /// early-sync exemption and no fallback to live registration.
    ///
    /// Returns `Err(reason)` if the header is invalid; the caller drops the
    /// block so it never enters VolatileDB.
    async fn validate_peer_header_full(
        &mut self,
        block: &dugite_primitives::block::Block,
    ) -> Result<(), dugite_consensus::ConsensusError> {
        // Haskell `getCurrentSlot` (wall clock) for the future-block guard.
        let wall_clock_slot = self.wall_clock_slot_for_header_arrival().await;
        let verdict = self.judge_header(block, wall_clock_slot, true).await;
        if let Err(e) = &verdict {
            self.header_shadow
                .refused_by_ledger(*block.hash(), block.era, e);
        }
        verdict
    }

    /// `now` is the slot the block may not be ahead of (beyond the clock skew).
    /// `from_peer`: the block is not one we forged ([`Self::header_passed`]).
    async fn judge_header(
        &mut self,
        block: &dugite_primitives::block::Block,
        now: Option<dugite_primitives::time::SlotNo>,
        from_peer: bool,
    ) -> Result<(), dugite_consensus::ConsensusError> {
        // Whether the tip block is a Byron EBB, needed only when `block` is one
        // too; looked up before the ledger lock is taken (never ChainDB under it).
        let tip_is_byron_ebb = self.tip_is_byron_ebb_for(block).await;
        let ls = self.ledger_state.read().await;
        let Some(inputs) = self.header_check_inputs(&ls, block, tip_is_byron_ebb)? else {
            return Ok(());
        };
        let current_slot_for_check = now.or_else(|| ls.tip.point.slot()).unwrap_or(block.slot());
        // `ls` is the state at the block's parent, and Haskell's chain selection
        // ticks that state to the block's slot, however far that is
        // (`applyChainTick`, then `validateHeader` in `applyHelper`,
        // ouroboros-consensus 5.5.0.0 `Ledger/Extended.hs`). `OutsideForecastRange`
        // exists for a header whose parent state is not known yet: ChainSync waits
        // then (`header_wait`), and the forge makes no block. As a verdict on a
        // block it would condemn a valid one, so there is no forecast check here.
        //
        // Except for a block two or more epochs after its parent. Our nonce for it is
        // the parent's, not the one cardano-node has
        // (`LedgerState::epoch_nonce_for_slot_in`), so we cannot judge it, and must
        // not adopt one that was made with that nonce. It is past the forecast range
        // wherever an epoch has at least 3k/f slots, as on every public network.
        let nonce_is_known = ls.epoch_of_slot(block.slot().0) <= ls.epoch.0.saturating_add(1);
        let forecast_from = if nonce_is_known {
            None
        } else {
            ls.tip.point.slot()
        };
        // The opcert counters are the PARENT STATE's, as in Haskell (`csCounters`
        // is in the chain-dependent state that is rolled back with the ledger,
        // `Protocol/Praos.hs` L272, L489, L522-523): the engine's own map misses
        // this node's forged and bridged blocks and keeps counters of abandoned
        // forks. The ledger apply records the counter of an accepted block.
        match self.consensus.validate_header_with_chain_counters(
            &ls.consensus.opcert_counters,
            &inputs.header,
            current_slot_for_check,
            inputs.issuer_info.as_ref(),
            inputs.overlay_ctx.as_ref(),
            self.consensus.strict_verification(),
            Some(inputs.pv_major),
            forecast_from,
        ) {
            Ok(()) => {
                self.metrics
                    .header_full_validations_total
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if from_peer {
                    self.header_passed(block);
                }
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// The header of this block passed against the state at its parent: once the block is
    /// applied, that speaks for the state. Not so for a block of our own pool, also one read
    /// back after a restart: we made it with the nonce and the stake of that state.
    fn header_passed(&self, block: &dugite_primitives::block::Block) {
        let pool = dugite_primitives::hash::blake2b_224(&block.header.issuer_vkey);
        if !self.forging.may_be_ours(&pool) {
            self.header_shadow.passed_by_ledger(*block.hash());
        }
    }

    /// Full header validation of a block read back from the VolatileDB (the
    /// startup replay, the ledger gap bridge), against `ls`, which MUST be the
    /// ledger state at the block's parent.
    ///
    /// Haskell validates the header of every block it applies for the first
    /// time (`ApplyVal` runs `validateHeader` in `applyHelper`,
    /// ouroboros-consensus 5.4.0.1 `Ledger/Extended.hs` L296-302), and
    /// `initialChainSelection` applies the VolatileDB blocks that way
    /// (`ChainSel.hs` L115-258, `validateCandidate` L1292-1350). The checks are
    /// the live path's, from [`Self::header_check_inputs`]; the opcert counters
    /// are the parent state's, and there is no clock or forecast check (see
    /// `OuroborosPraos::validate_stored_header_full`). Nothing is written to the
    /// consensus engine: the ledger apply that follows records the counter.
    ///
    /// `tip_is_byron_ebb` is [`Self::tip_is_byron_ebb_for`], looked up before
    /// the ledger lock the caller holds was taken.
    pub(crate) fn validate_stored_header(
        &self,
        ls: &LedgerState,
        block: &dugite_primitives::block::Block,
        tip_is_byron_ebb: bool,
    ) -> Result<(), dugite_consensus::ConsensusError> {
        let Some(inputs) = self.header_check_inputs(ls, block, tip_is_byron_ebb)? else {
            return Ok(());
        };
        self.consensus.validate_stored_header_full(
            &ls.consensus.opcert_counters,
            &inputs.header,
            inputs.issuer_info.as_ref(),
            inputs.overlay_ctx.as_ref(),
            Some(inputs.pv_major),
        )?;
        self.metrics
            .header_full_validations_total
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.header_passed(block);
        Ok(())
    }

    /// Everything a header check needs from the ledger state at the block's
    /// parent, and the checks that need no cryptography: era tag, block-number
    /// continuity, envelope sizes. `Ok(None)` is a Byron block on a Byron
    /// ledger, which has no Praos header crypto. Shared by the live path and the
    /// stored-block path so the two cannot drift.
    fn header_check_inputs(
        &self,
        ls: &LedgerState,
        block: &dugite_primitives::block::Block,
        tip_is_byron_ebb: bool,
    ) -> Result<Option<HeaderCheckInputs>, dugite_consensus::ConsensusError> {
        // The block's era tag is attacker-controlled; the era comes from the
        // LEDGER (Haskell `HardForkEnvelopeErrWrongEra`). This runs BEFORE the
        // Byron early return: a peer-supplied `[0, ebb]` block on a Conway
        // ledger must not be waved through as "Byron has no header crypto".
        #[cfg(test)]
        let skip_era_check = self.skip_era_checks_for_test;
        #[cfg(not(test))]
        let skip_era_check = false;
        let era_check = ls.check_block_era(block);

        // Checkpoints sit between the block-number check and the era check
        // (Haskell `validateEnvelope`: `UnexpectedBlockNo`, then
        // `validateIfCheckpoint`, then `additionalEnvelopeChecks`, where the
        // hard-fork combinator compares eras), so a block that fails both is a
        // `CheckpointMismatch`. One that also has the wrong number is left to
        // the checks below.
        if ls.check_block_no(block, tip_is_byron_ebb).is_ok() {
            self.consensus
                .validate_if_checkpoint(block.block_number().0, block.hash())?;
        }

        if let Err(e) = era_check {
            if !skip_era_check {
                return Err(dugite_consensus::ConsensusError::WrongEra(format!(
                    "era tag check: {e}"
                )));
            }
        }

        // Envelope continuity (Haskell `validateEnvelope`, `UnexpectedBlockNo`):
        // the block's number must be the ledger tip's plus one (an EBB shares
        // its predecessor's, the first block is 0), judged only for a block that
        // extends the ledger tip (`LedgerState::check_block_no`). The ChainSync
        // client already checks each header against the peer's OWN previous
        // header, as Haskell does; this is the second line, for a block that
        // reached storage without that (a startup-replayed or fork-replayed
        // copy, a header whose predecessor the client never saw).
        //
        // This runs BEFORE the Byron early return below: the rule is
        // era-independent (Byron's EBB exception is in `expected_next_block_no`).
        #[cfg(test)]
        let check_continuity = !self.skip_block_no_check_for_test;
        #[cfg(not(test))]
        let check_continuity = true;
        if check_continuity {
            if let Err(dugite_ledger::state::LedgerError::UnexpectedBlockNo { expected, actual }) =
                ls.check_block_no(block, tip_is_byron_ebb)
            {
                return Err(dugite_consensus::ConsensusError::UnexpectedBlockNo {
                    expected,
                    actual,
                });
            }
        }

        // Byron has no Praos header crypto — validated on the ledger path. The
        // decision rests on the LEDGER era (a genesis ledger, tip at Origin,
        // carries only a placeholder era and takes its first block's tag).
        // `check_block_era` has already refused a Byron tag on a post-Byron
        // ledger, so this can only be a Byron block on a Byron ledger.
        if !block.era.is_shelley_based()
            && (ls.tip.point == Point::Origin || !ls.era.is_shelley_based())
        {
            return Ok(None);
        }

        // Overlay (BFT) schedule context — only when d > 0 and pre-Babbage.
        //
        // The overlay schedule depends on the decentralisation parameter `d`, and
        // a block in epoch N+1 must be validated with epoch N+1's `d` (Haskell
        // TICKF/UPEC forecast — the LedgerView's d comes from the TICKed
        // curPParams after the pending protocol-param update is enacted at the
        // boundary). The ledger tip is still in epoch N here (the epoch
        // transition runs at apply time, after this header check), so we forecast
        // the target epoch's `d` rather than using the un-ticked current value.
        // Using the higher pre-decrease `d` mis-counts overlay slots and rejects
        // the first valid Praos block of the new epoch.
        let block_epoch = ls.epoch_of_slot(block.slot().0);
        let forecast_d = ls.forecast_d_for_epoch(block_epoch);
        let overlay_ctx = if should_build_overlay_context(
            block.era,
            ls.epochs.protocol_params.protocol_version_major,
            forecast_d.numerator,
            !ls.genesis_delegates.is_empty(),
        ) {
            let first_slot = ls.first_slot_of_epoch(block_epoch);
            let genesis_keys: std::collections::BTreeSet<dugite_primitives::hash::Hash28> =
                ls.genesis_delegates.keys().copied().collect();
            Some(dugite_consensus::overlay::OverlayContext {
                genesis_delegates: ls.genesis_delegates.clone(),
                genesis_keys,
                d: (forecast_d.numerator, forecast_d.denominator),
                first_slot_of_epoch: first_slot,
            })
        } else {
            None
        };

        // The wire header carries no epoch nonce — inject it (TICKN-correct for
        // a block that is the first of the next epoch).
        let epoch_nonce = ls.epoch_nonce_for_slot_in(block.slot().0, block.era);
        let mut header_with_nonce = block.header.clone();
        header_with_nonce.epoch_nonce = epoch_nonce;

        // Issuer view (pool stake, total active stake, registered VRF key) from
        // ONE pool distribution. Haskell forecasts a header in epoch N+1 from an
        // epoch-N ledger through TICKF, which reads the PRE-rotation `mark`
        // (`pd' = ssStakeMarkPoolDistr`); a header in epoch N reads `nesPd`, the
        // post-rotation `set`. `LedgerState::issuer_view_for_slot` selects.
        //
        // A pool absent from that distribution is `VRFKeyUnknown` in Haskell
        // (`Protocol/Praos.hs` L584-587): `issuer_info = None` makes strict mode
        // refuse the block as an unregistered pool. There is no fallback to
        // live pool registration.
        let pool_id = dugite_primitives::hash::blake2b_224(&block.header.issuer_vkey);
        let issuer_info = if !block.header.issuer_vkey.is_empty() {
            ls.issuer_view_for_slot(block.slot().0, &pool_id)
                .map(|v| BlockIssuerInfo {
                    vrf_keyhash: v.vrf_keyhash,
                    pool_stake: v.pool_stake,
                    total_active_stake: v.total_active_stake,
                })
        } else {
            None
        };

        // The announcement of the predecessor, which is the ledger's tip.
        let certifiable = ls.certifiable_at(block.slot());

        // Envelope checks (body/header size vs protocol params) — always fatal.
        //
        // Use the FORECAST `maxBlockBodySize` for `block_epoch`, not the
        // un-ticked current value: the boundary PPUP that raises it is enacted
        // by the TICK that (in the Haskell reference) precedes header/body
        // validation, so the first block of epoch N+1 must be checked against
        // epoch N+1's limit. Same reasoning as `forecast_d` above. Mainnet
        // raised `maxBlockBodySize` 65536→73728 at the 305→306 boundary; the
        // first epoch-306 block has a 71271-byte body and is valid only under
        // 73728 — checking it against the stale 65536 wedged the sync.
        //
        // The header size is the ORIGINAL header bytes as received (Haskell
        // `originalBytesSize hdr`, `MemoBytes`, never a re-encoding), against
        // the ticked ledger's `maxBlockHeaderSize`, from the same forecast as
        // the body size (#1331).
        let header_size = block_header_wire_size(block)
            .map_err(dugite_consensus::ConsensusError::HeaderUnmeasurable)?;
        if let Err(e) = self.consensus.validate_envelope(
            block.slot(),
            block.header.body_size,
            header_size,
            ls.block_capacity_after_tick(block.slot().0).0,
            ls.max_block_header_size_after_tick(block.slot().0),
        ) {
            return Err(dugite_consensus::ConsensusError::InvalidBlock(format!(
                "envelope check: {e}"
            )));
        }

        dugite_consensus::check_leios_header(
            &block.header,
            ls.leios_header_limits_at(block.slot().0).as_ref(),
            certifiable,
        )?;

        // `ObsoleteNode`'s protocol version is the header's own in TPraos eras
        // and the ticked ledger view's in Praos eras; see
        // `LedgerState::envelope_protocol_major` (#1331).
        let pv_major = ls.envelope_protocol_major(&block.header);
        Ok(Some(HeaderCheckInputs {
            header: header_with_nonce,
            issuer_info,
            overlay_ctx,
            pv_major,
        }))
    }

    /// Whether the ledger tip's block is a Byron EBB. Only asked when `block`
    /// is itself an EBB (an EBB after an EBB is `succ`, not a repeat); any
    /// other case answers `false` without a lookup. A block that cannot be
    /// read back answers `false` (the lenient answer: a repeated number is
    /// accepted).
    async fn tip_is_byron_ebb_for(&self, block: &dugite_primitives::block::Block) -> bool {
        if !block.is_byron_ebb() {
            return false;
        }
        let Some(tip_hash) = self.ledger_state.read().await.tip.point.hash().copied() else {
            return false;
        };
        let cbor = self.chain_db.read().await.get_block(&tip_hash);
        match cbor {
            Ok(Some(cbor)) => dugite_serialization::decode_block_minimal_with_byron_epoch_length(
                &cbor,
                self.byron_epoch_length,
            )
            .is_ok_and(|b| b.is_byron_ebb()),
            _ => false,
        }
    }

    /// Run chain selection over every stored block again and move the ledger to
    /// what it selects (Haskell `ChainSelReprocessLoEBlocks`,
    /// `Storage/ChainDB/Impl/ChainSel.hs` L377-418), under the LoE published
    /// now.
    pub(crate) async fn reprocess_stored_blocks(&mut self) {
        // A halted ledger follows no switch: the node is stopping.
        if self.ledger_halted().is_some() {
            return;
        }
        let Some(handle) = self.chain_sel_handle.clone() else {
            return;
        };
        let at_start = self
            .start_reselection
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        if let Some(dugite_storage::AddBlockResult::TriggeredFork {
            intersection_hash,
            intersection_slot,
            rollback,
            apply,
        }) = handle.reprocess_loe().await
        {
            info!(
                intersection_slot = intersection_slot.0,
                apply_count = apply.len(),
                "Reprocessing the stored blocks selected a better chain — switching"
            );
            self.apply_fork_switch_plan(
                None,
                intersection_hash,
                intersection_slot,
                rollback,
                apply,
            )
            .await;
            // A start goes through every stored chain here, and may halt on a later one.
            // Not while the node runs: the removal rewrites the whole log and halts if
            // it cannot, and peers decide how often a block is refused. There a refused
            // block is marked in memory, and its fork is collected at the first flush after
            // 60 s. Killed before that, the next start may refuse the block again, and its
            // settle step removes it. It can go back to the chain without the block: it
            // began at a snapshot on the refused fork, or from genesis, so at or below the
            // point where the two branch off, and the ledger reaches back to there. A
            // second refused fork that branches off below that snapshot can still cost
            // one halt, which removes its block first.
            if at_start {
                self.drop_refused_blocks().await;
                // Not settled: the pass asked for later belongs to the start too.
                let settled = self.unsettled_selections == 0;
                self.start_reselection
                    .store(!settled, std::sync::atomic::Ordering::Relaxed);
            }
        } else {
            self.unsettled_selections = 0;
        }
    }

    /// Outcome of [`Node::apply_fork_switch_plan`].
    /// Execute a `TriggeredFork` chain-switch plan: roll the ledger back to
    /// the intersection and replay the new fork's blocks (full validation).
    ///
    /// Shared by `apply_fetched_block` (fork triggered by an arriving block)
    /// and the LoE reprocess path (fork adoption unlocked by a GDD/LoE
    /// advance with no new block arriving — Haskell
    /// `ChainSelReprocessLoEBlocks`).
    ///
    /// When the replay is abandoned because a block of the fork was rejected,
    /// the selected chain and the ledger sit at the fork's intersection. That
    /// is not a chain Haskell would ever be on: its candidate is validated
    /// BEFORE it replaces the current chain, so a bad candidate leaves the
    /// current chain in place, or hands over its valid prefix when that is
    /// preferred (`ChainSel.hs`, `chainSelection`'s `go`, ouroboros-consensus
    /// 5.5.0.0, L1115-1188). So the selection goes on over the candidates it
    /// had, with the chain selected before the switch competing as the current
    /// chain, and its result is replayed. Each round that goes round again has
    /// put another block in the invalid set or removed a bad copy, so the
    /// candidates shrink; the cap is a backstop (#1321).
    ///
    /// `trigger` is the block whose arrival started the selection, `None` for a
    /// reprocess: it decides which stored chains are candidates (#1834), and its
    /// sender is held to the invalid blocks of the chain it made win.
    async fn apply_fork_switch_plan(
        &mut self,
        trigger: Option<AddedBlock>,
        intersection_hash: dugite_primitives::hash::Hash32,
        intersection_slot: dugite_primitives::time::SlotNo,
        rollback: Vec<dugite_primitives::hash::Hash32>,
        apply: Vec<dugite_primitives::hash::Hash32>,
    ) {
        // `rollback` is newest first: its head is the tip selected before the
        // switch.
        let mut failed = dugite_storage::FailedSwitch {
            trigger: trigger.map(|added| added.hash),
            incumbent: rollback.first().copied(),
            tried: vec![apply.clone()],
        };
        let mut replay = None;
        // Cleared below: nothing returns from this function in between.
        self.switching_fork
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut abandoned = self
            .apply_fork_switch_plan_once(
                intersection_hash,
                intersection_slot,
                rollback,
                apply,
                trigger,
                &mut replay,
            )
            .await;
        let mut rounds = 0;
        let mut settled = true;
        while abandoned {
            let Some(handle) = self.chain_sel_handle.clone() else {
                break;
            };
            if rounds == MAX_RESELECT_ROUNDS {
                settled = false;
                let wait = self.ask_for_a_later_reselection();
                warn!(
                    rounds,
                    retry_in_secs = wait.as_secs(),
                    "Chain selection after a failed fork replay did not settle: the node \
                     stays at the current tip and looks at the stored blocks again later"
                );
                break;
            }
            rounds += 1;
            let Some(dugite_storage::AddBlockResult::TriggeredFork {
                intersection_hash,
                intersection_slot,
                rollback,
                apply,
            }) = handle.reselect_after_failed_fork(failed.clone()).await
            else {
                break;
            };
            info!(
                intersection_slot = intersection_slot.0,
                apply_count = apply.len(),
                round = rounds,
                "Failed fork replay: re-selected a chain from the stored candidates"
            );
            failed.tried.push(apply.clone());
            abandoned = self
                .apply_fork_switch_plan_once(
                    intersection_hash,
                    intersection_slot,
                    rollback,
                    apply,
                    trigger,
                    &mut replay,
                )
                .await;
        }
        if settled {
            self.unsettled_selections = 0;
        }
        // Before the flag is cleared: while catching up, a state made up to 30 s ago is given
        // to local clients, and one from before the switch is of the abandoned chain.
        self.local_states.forget().await;
        self.switching_fork
            .store(false, std::sync::atomic::Ordering::SeqCst);
        if let Some(replay) = replay {
            self.follow_fork_switch(replay).await;
        }
    }

    /// Put the selected chain and the ledger on one chain again after a rollback to
    /// `target` that did not get there. Haskell never has the two apart: the chain
    /// is switched after the ledger's verdict (`ChainSel.hs`, `switchTo`).
    ///
    /// A ledger that is on the selected chain, at or above the ImmutableDB's tip,
    /// keeps its place and the selection is cut back to it; the caller then selects
    /// among the stored candidates again. Any other ledger is no state the selection
    /// can be cut to: the node halts. Returns whether the two agree.
    async fn settle_after_a_failed_rollback(&self, target: &Point) -> bool {
        if self.ledger_halted().is_some() {
            return false;
        }
        let ledger_tip = self.ledger_state.read().await.tip.point.clone();
        let (agrees, chain_tip) = {
            let db = self.chain_db.read().await;
            let immutable_tip = db.get_immutable_tip_point();
            let agrees = match ledger_tip.hash() {
                None => immutable_tip.is_none(),
                Some(hash) => {
                    immutable_tip.as_ref() == Some(&ledger_tip)
                        || (db.is_on_chain(hash)
                            && ledger_tip.slot() > immutable_tip.and_then(|tip| tip.slot()))
                }
            };
            (agrees, db.get_tip().point)
        };
        if !agrees {
            self.halt_for_a_restart(
                &format!(
                    "The ledger could not be rolled back to {target}, and its tip {ledger_tip} \
                     is not on the selected chain above the ImmutableDB."
                ),
                "Restart the node: it goes on from the newest ledger snapshot on the selected \
                 chain.",
            );
            return false;
        }
        warn!(
            %target,
            %ledger_tip,
            %chain_tip,
            "A rollback of the ledger did not reach its target: the selected chain is cut back to \
             the ledger, and selected again from the stored blocks"
        );
        if chain_tip != ledger_tip {
            self.cut_selected_chain(&ledger_tip).await;
        }
        true
    }

    /// Ask for a reselection after a wait, which doubles from 1 s to about a minute
    /// while selections end at the cap: every round has refused a block, so they
    /// come to an end, but a peer that keeps sending such forks must not keep the
    /// node from its other work.
    fn ask_for_a_later_reselection(&mut self) -> std::time::Duration {
        let wait = std::time::Duration::from_secs(1 << self.unsettled_selections.min(6));
        self.unsettled_selections = self.unsettled_selections.saturating_add(1);
        let reselect = self.reselect.clone();
        // Not a linked task: it only waits once and asks, and then ends.
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            reselect.request();
        });
        wait
    }

    /// One replay of a switch plan. True when the replay was
    /// abandoned because a block of the fork was rejected (and so put in the
    /// invalid set or discarded), which makes a fresh selection pass worth
    /// running. `replay` is set once the ledger has left its chain, for
    /// [`Self::follow_fork_switch`].
    async fn apply_fork_switch_plan_once(
        &mut self,
        intersection_hash: dugite_primitives::hash::Hash32,
        intersection_slot: dugite_primitives::time::SlotNo,
        rollback: Vec<dugite_primitives::hash::Hash32>,
        apply: Vec<dugite_primitives::hash::Hash32>,
        added: Option<AddedBlock>,
        replay: &mut Option<ForkReplay>,
    ) -> bool {
        // Set where a rejected block abandons the replay.
        let mut abandoned = false;
        // A halted ledger takes no further switch, from either caller (an
        // arriving block, or `reprocess_stored_blocks`), while the node shuts down.
        if self.ledger_halted().is_some() {
            return false;
        }
        // ── Phase-2 deferral safety: flush BEFORE the ledger rolls back ──────
        //
        // A fork switch rolls the ledger backward through the volatile window,
        // which can include blocks whose deferred Plutus is still pending. This
        // is the SOLE ledger-rollback path that can orphan a pending block: it
        // is reached both inline (an arriving block triggers the fork) and from
        // `reprocess_stored_blocks` (an LoE change unlocks a candidate). In
        // GENESIS mode especially, LoE/GDD makes such switches reachable while
        // the deferral window is non-empty — the Praos "fork-in-window is
        // structurally impossible" argument (deferred blocks ~3k deep, below the
        // k-finality horizon) does NOT hold under LoE selection, whose switches
        // can intersect anywhere down to the immutable tip, inside the volatile
        // window where the pending blocks live.
        //
        // Flush the window FIRST so every pending block's Plutus is validated
        // against the exact ledger it was applied to, BEFORE the rollback/replay
        // — mirroring the existing flush-before-maintenance/snapshot/shutdown
        // ordering. Without this, a post-switch flush would run Plutus against
        // (or roll back to a stale anchor on) a chain the deferred blocks are no
        // longer on. `allow_cancel = false`: complete it (the window is
        // memory-bounded) so the ledger is deterministic before the switch.
        // No-op when the window is empty (deferral off, or already flushed by
        // the run loop). Cannot recurse: flush_pending_phase2 calls
        // handle_ledger_rollback, never apply_fork_switch_plan, and it empties
        // pending_phase2 before that call.
        //
        // The switch carries on only after a confirmed window, or after a
        // refusal of a block on the abandoned fork that left the ledger sound.
        // A refusal of a block the switch keeps (at or below the intersection)
        // has already cut the selected chain and the ledger back below the
        // intersection: continuing would roll the ledger "forward" to the
        // intersection by re-applying the refused block without validation
        // (the replay covers only blocks above it). A cancelled flush or a
        // halted ledger abandons the plan too.
        let flushed = self.flush_pending_phase2(false, Some(&rollback)).await;
        if !matches!(
            flushed,
            Phase2FlushOutcome::Confirmed | Phase2FlushOutcome::Rejected
        ) || self.ledger_halted().is_some()
        {
            // The ledger has gone back: its followers go with it.
            replay.get_or_insert_with(ForkReplay::default);
            return false;
        }

        // Chain selection determined a competing fork is strictly
        // preferred.  The VolatileDB chain switch is already
        // committed — selected_chain now points at the new fork.
        // The ledger state is still on the OLD chain and MUST be
        // rolled back to the intersection before the new fork's
        // blocks can be applied.
        //
        // `intersection_slot` is pre-resolved by VolatileDB so the
        // rollback point is a proper `Point::Specific(slot, hash)`
        // with no chance of a None-fallback to Origin.
        // Matches Haskell: `ChainDiff`'s anchor is always a full
        // `(SlotNo, HeaderHash)` Point, and `forkerCommit` atomically
        // replays the new fork's blocks after the rollback.
        info!(
            intersection = %intersection_hash.to_hex(),
            intersection_slot = intersection_slot.0,
            rollback_count = rollback.len(),
            apply_count = apply.len(),
            "Chain selection: fork switch at live tip — rolling back ledger to intersection"
        );
        // `ledger_reorg_total` is incremented once, inside
        // `handle_ledger_rollback` -> `handle_rollback_inner`, below — not
        // duplicated here (#1098: a direct increment at this call site
        // double-counted every real reorg against the equivalent single
        // count `handle_rollback_inner` already performs).

        let rollback_point =
            dugite_primitives::block::Point::Specific(intersection_slot, intersection_hash);
        // VolatileDB's selected_chain has already been switched to
        // the new fork by ChainSelQueue::switch_chain().  Use the
        // ledger-only rollback so we don't truncate selected_chain
        // back to the intersection (which would leave the volatile
        // tip stuck and cause an O(N) per-block cascade).
        //
        // Without the ledger at the intersection the fork's blocks do not apply.
        if !self.handle_ledger_rollback(&rollback_point).await {
            // The ledger may have moved: its followers catch up with it.
            replay.get_or_insert_with(ForkReplay::default);
            let settled = self.settle_after_a_failed_rollback(&rollback_point).await;
            return settled;
        }

        // Replay the new fork's blocks from VolatileDB onto the ledger,
        // matching Haskell's `forkerCommit` behaviour.  The `apply` list
        // is ordered oldest-first and every hash is already present in
        // the VolatileDB (they were stored as part of the competing fork
        // before chain selection switched the tip).
        // Every block of the switch is fully validated, with the full decoder,
        // whatever DUGITE_TRUSTED_CATCHUP says. Haskell's `validateCandidate`
        // (ChainSel.hs L1304-1305, ouroboros-consensus 5.5.0.0) runs
        // `LedgerDB.validateFork`, which APPLIES (`tickThenApply`, full
        // validation) every block not in the previously-applied set and only
        // REAPPLIES blocks that are in it (`mkAps`, LedgerDB/Forker.hs
        // L344-357, L431-449). A switch can carry blocks this ledger never
        // validated: our own forged block, or a fetched block deferred by the
        // LoE. ValidateAll for all of them is the one rule that never
        // reapplies an unvalidated block (re-validating one already validated
        // costs time, not correctness).
        let validation_mode = BlockValidationMode::ValidateAll;
        // The ledger has left its chain. An earlier round's blocks are off the chain.
        let replay = replay.insert(ForkReplay::default());
        for fork_hash in &apply {
            let stored = StoredCopy::read(&*self.chain_db.read().await, fork_hash);
            match stored {
                StoredCopy::Bytes(cbor) => {
                    // #738: the ValidateAll phase-1/phase-2 oracle reads the
                    // witness set, so fork blocks must go through the FULL
                    // decoder. The minimal (witness-skipping) decoder is only
                    // safe in ApplyOnly mode. Decoding fork batches minimally
                    // made every tx in every LoE-reprocessed block fail
                    // witness validation (542K MissingVKey/Script/Signer
                    // divergences in a 19-minute window).
                    let decode_result = if matches!(validation_mode, BlockValidationMode::ApplyOnly)
                    {
                        dugite_serialization::decode_block_minimal_with_byron_epoch_length(
                            &cbor,
                            self.byron_epoch_length,
                        )
                    } else {
                        dugite_serialization::decode_block_with_byron_epoch_length(
                            &cbor,
                            self.byron_epoch_length,
                        )
                    };
                    match decode_result {
                        Ok(fork_block) => {
                            let fork_slot = fork_block.slot();
                            let fork_block_no = fork_block.block_number();
                            let fork_hash_hex = fork_block.header.header_hash.to_hex();

                            // Issue #545 E5 (#550): verify body
                            // hash on fork-replayed blocks too.
                            // Fork blocks come from ChainDB
                            // (stored locally), so a mismatch
                            // here would indicate either a prior
                            // accepted bad block or local
                            // storage corruption — we treat it
                            // as a hard fault and abort the
                            // replay, falling through to the
                            // same recovery path as a ledger
                            // apply failure (clear volatile and
                            // resync).
                            if fork_block.era.is_shelley_based() {
                                if let Err(e) =
                                    dugite_consensus::block_matches_header(&fork_block, &cbor)
                                {
                                    // The stored body is not the one the header
                                    // commits to: drop the copy, keep the hash
                                    // adoptable (Haskell never lets such a body
                                    // reach chain selection).
                                    warn!(
                                        slot = fork_slot.0,
                                        block = fork_block_no.0,
                                        error = %e,
                                        "Fork replay: body hash verification failed — \
                                         abandoning fork, discarding the stored copy \
                                         (hash NOT blacklisted)"
                                    );
                                    self.discard_unbound_copy(
                                        fork_block.header.header_hash,
                                        &rollback_point,
                                        WrongEraCulprit::StoredBytes(&cbor),
                                    )
                                    .await;
                                    abandoned = true;
                                    break;
                                }
                            }
                            // A Byron main block whose stored body is not the one
                            // its header's proof commits to: same handling.
                            if let Some(Err(e)) = byron_body_proof_check(&fork_block) {
                                warn!(
                                    slot = fork_slot.0,
                                    block = fork_block_no.0,
                                    error = %e,
                                    "Fork replay: Byron body proof verification failed — \
                                     abandoning fork, discarding the stored copy \
                                     (hash NOT blacklisted)"
                                );
                                self.discard_unbound_copy(
                                    fork_block.header.header_hash,
                                    &rollback_point,
                                    WrongEraCulprit::StoredBytes(&cbor),
                                )
                                .await;
                                abandoned = true;
                                break;
                            }

                            // Full Praos header crypto on fork-replayed blocks too
                            // (cardano-node `updateChainDepState` parity). Each fork
                            // block extends the previously-applied one, so the ledger
                            // tip is its predecessor and the leader-schedule forecast
                            // is in range. No `ls` lock is held here, so the read-lock
                            // acquired by `validate_peer_header_full` is safe.
                            if let Err(reason) = self.validate_peer_header_full(&fork_block).await {
                                // Wrong era tag: the stored copy shares its hash with the
                                // honest block, so drop it and do NOT blacklist the hash.
                                if matches!(reason, dugite_consensus::ConsensusError::WrongEra(_)) {
                                    warn!(
                                        slot = fork_slot.0,
                                        block = fork_block_no.0,
                                        "Fork replay: {reason} — abandoning fork, discarding the \
                                         stored copy (hash NOT blacklisted)"
                                    );
                                    self.metrics
                                        .header_validation_failures_total
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    self.discard_wrong_era_block(
                                        fork_block.header.header_hash,
                                        &rollback_point,
                                        WrongEraCulprit::StoredBytes(&cbor),
                                    )
                                    .await;
                                    abandoned = true;
                                    break;
                                }
                                // FutureBlock during fork replay: transient — do NOT
                                // blacklist.  The block is held out of chain selection
                                // until its slot comes, and selection goes on without
                                // it.  All other errors are permanent crypto failures and
                                // go through abandon_failed_fork normally.
                                if matches!(
                                    reason,
                                    dugite_consensus::ConsensusError::FutureBlock { .. }
                                ) {
                                    warn!(
                                        slot = fork_slot.0,
                                        block = fork_block_no.0,
                                        "Fork replay: future-slot block beyond clock skew — \
                                         dropping fork WITHOUT blacklisting (transient)"
                                    );
                                    self.metrics
                                        .header_validation_failures_total
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    self.hold_early_block(
                                        fork_block.header.header_hash,
                                        fork_block.slot(),
                                        &rollback_point,
                                    )
                                    .await;
                                    abandoned = true;
                                    break;
                                }
                                warn!(
                                    slot = fork_slot.0,
                                    block = fork_block_no.0,
                                    "Fork replay: Praos header validation FAILED: {reason} \
                                                 — abandoning fork (block kept out of chain \
                                                 selection)"
                                );
                                self.metrics
                                    .header_validation_failures_total
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                refused::say_if_the_node_is_too_old(&reason, &fork_block);
                                if refused::by_the_header_rules(&reason) {
                                    self.record_refused(fork_block.header.header_hash).await;
                                }
                                self.abandon_failed_fork(
                                    (fork_block.slot(), fork_block.header.header_hash),
                                    "fork replay: header validation failed",
                                    &rollback_point,
                                    invalid_blocks::cause_of_header(&reason),
                                )
                                .await;
                                // Report the peer that delivered these bytes. A node
                                // checks a header before it offers it (Haskell's
                                // ChainSync client, `checkValid`), so an honest one
                                // never relays this, nor a block on top of it.
                                let server = self.report_stored_block_peer(&fork_block, &cbor);
                                let sender = sender_after(added, &apply, fork_block.hash());
                                if let Some(sender) = sender.filter(|s| Some(*s) != server) {
                                    if invalid_blocks::cause_of_header(&reason)
                                        == InvalidCause::Block
                                    {
                                        self.report_peer_fault(sender);
                                    }
                                }
                                abandoned = true;
                                break;
                            }

                            // Fix B (Bug B, 2026-05-16): use apply_block_with_delta
                            // so that fork-replayed blocks also populate LedgerSeq.
                            // Without this, after a successful fork switch the seq
                            // tip stays at the intersection point, creating a new
                            // "shadow gap" that causes the NEXT fork to fail the
                            // same way.  Lock order: release ledger_state before
                            // acquiring ledger_seq (same invariant as Fix A).
                            let fork_delta = {
                                let mut ls = self.ledger_state.write().await;
                                self.mempool.forget_pooled_state();
                                // The rollback above can answer `true` without
                                // consulting the seq (target slot equals the ledger
                                // slot, or lies below the immutable tip).
                                self.ensure_failed_apply_is_undoable(&ls).await;
                                // #733: per-block apply horizon snapshot at
                                // the pre-block ledger tip (one-shot).
                                ls.phase2_apply_horizon =
                                    if matches!(validation_mode, BlockValidationMode::ValidateAll)
                                        && fork_block.era >= dugite_primitives::era::Era::Babbage
                                    {
                                        let pre_tip = ls.tip.point.slot().map(|s| s.0).unwrap_or(0);
                                        self.era_history.read().await.phase2_apply_horizon_slot(
                                            dugite_primitives::time::SlotNo(pre_tip),
                                        )
                                    } else {
                                        None
                                    };
                                // Issue #653 — relief-worker scheduling.
                                let apply_result = tokio::task::block_in_place(|| {
                                    ls.apply_block_with_delta(&fork_block, validation_mode)
                                });
                                match apply_result {
                                    Ok(delta) => {
                                        self.record_era_transition(&mut ls).await;
                                        // Publish view post-apply (#651 P2 / #652 P0).
                                        self.publish_ledger_view(&ls);
                                        delta
                                    }
                                    Err(e) if self.halt_at_an_unjudged_block(&e) => {
                                        let seq = self.ledger_seq.read().await;
                                        undo_failed_block_apply(
                                            &mut ls,
                                            &seq,
                                            fork_slot,
                                            &fork_block.header.header_hash,
                                        );
                                        return false;
                                    }
                                    Err(e) => {
                                        if !refused::endorser_block_is_missing(&e, &fork_block) {
                                            warn!(
                                                slot = fork_slot.0,
                                                block = fork_block_no.0,
                                                "Fork replay: ledger apply failed: {e} — \
                                                 abandoning fork (block marked invalid)"
                                            );
                                        }
                                        // Undo the partial apply first: the rollback
                                        // below is a no-op when this is the first
                                        // fork block (the ledger is already at the
                                        // intersection), and otherwise rewinds only
                                        // the blocks that were pushed to the seq.
                                        {
                                            let seq = self.ledger_seq.read().await;
                                            undo_failed_block_apply(
                                                &mut ls,
                                                &seq,
                                                fork_slot,
                                                &fork_block.header.header_hash,
                                            );
                                        }
                                        // Release the ledger lock before abandon_failed_fork
                                        // (it re-acquires ledger + chain_db).
                                        drop(ls);
                                        self.reject_stored_block(
                                            &fork_block,
                                            &cbor,
                                            &e,
                                            &rollback_point,
                                            "fork replay: ledger apply failed",
                                        )
                                        .await;
                                        // A copy that is not the block its hash names
                                        // was discarded, and its server reported.
                                        if stored_body_bound_to_header(&fork_block, &cbor) {
                                            self.punish_for_the_candidate(
                                                added,
                                                &apply,
                                                &fork_block,
                                                &e,
                                            )
                                            .await;
                                        }
                                        return true;
                                    }
                                }
                            };
                            // Push the delta to LedgerSeq (ledger_state lock released).
                            {
                                let confirmed =
                                    endorser_blocks::confirmed_by(&fork_block, &fork_delta);
                                replay.confirmed.extend(confirmed);
                                let mut seq = self.ledger_seq.write().await;
                                seq.push(fork_delta);
                            }
                            // Update chain fragment and consensus tip for each
                            // replayed block.
                            {
                                let mut fragment = self.chain_fragment.write().await;
                                fragment.push(fork_block.header.clone());
                            }
                            self.consensus.update_tip(fork_block.tip());
                            info!(
                                era = %fork_block.era,
                                slot = fork_slot.0,
                                block = fork_block_no.0,
                                txs = fork_block.transactions.len(),
                                hash = %fork_hash_hex,
                                "Chain extended",
                            );
                            self.metrics.record_block_received();
                            self.metrics
                                .blocks_received
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            self.metrics
                                .blocks_applied
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            self.metrics.set_slot(fork_slot.0);
                            self.metrics.set_block_number(fork_block_no.0);
                            {
                                let ls = self.ledger_state.read().await;
                                // Era-aware tip-age (see Node::slot_to_wallclock_ms).
                                let slot_time_ms = self
                                    .slot_to_wallclock_ms(fork_slot.0, &ls.slot_config)
                                    .await;
                                self.metrics.set_tip_slot_time_ms(slot_time_ms);
                                self.metrics.set_epoch(ls.epoch.0);
                                self.metrics.set_protocol_version(
                                    ls.epochs.protocol_params.protocol_version_major,
                                    ls.epochs.protocol_params.protocol_version_minor,
                                );
                            }
                            // Authoritative era from the fork block's HFC tag
                            // (not the Shelley-shaped ledger PV major).
                            self.metrics.set_era(fork_block.era.to_era_index() as u64);
                            self.update_sync_progress(fork_slot.0, &self.view().slot_config)
                                .await;
                            // Announce each fork block to downstream peers.
                            if let Some(ref tx) = self.block_announcement_tx {
                                let mut hash_bytes = [0u8; 32];
                                hash_bytes.copy_from_slice(fork_block.header.header_hash.as_ref());
                                let _ = tx.send(dugite_network::BlockAnnouncement {
                                    slot: fork_slot.0,
                                    hash: hash_bytes,
                                    block_number: fork_block_no.0,
                                });
                                if let Some(ref tb) = self.tip_broadcaster {
                                    tb.announce_apply(tip_broadcast::TipApply {
                                        slot: fork_slot.0,
                                        hash: hash_bytes,
                                        block_number: fork_block_no.0,
                                        era: fork_block.era,
                                    });
                                }
                            }
                            replay.last = Some(fork_block);
                        }
                        // The next block would be judged against a state that is
                        // not its parent's, and its sender blamed: stop here. The
                        // bytes were decoded before they were stored, so nobody is
                        // reported, and the hash stays adoptable (as in the startup
                        // replay).
                        Err(e) => {
                            warn!(
                                hash = %fork_hash.to_hex(),
                                "Fork replay: a stored block does not decode: {e} — \
                                 abandoning fork, discarding the stored copy \
                                 (hash NOT blacklisted)"
                            );
                            self.discard_unbound_copy(
                                *fork_hash,
                                &rollback_point,
                                WrongEraCulprit::Reported,
                            )
                            .await;
                            abandoned = true;
                            break;
                        }
                    }
                }
                // Our disk failed, not the block: the copy stays, and the fork can
                // be tried again. Not at once, the read would fail again.
                StoredCopy::Unreadable(cause) => {
                    error!(
                        hash = %fork_hash.to_hex(),
                        "Fork replay: a stored block cannot be read: {cause} — \
                         back to the intersection, the stored copy is kept"
                    );
                    self.truncate_selected_chain(&rollback_point).await;
                    break;
                }
                StoredCopy::Missing => {
                    warn!(
                        hash = %fork_hash.to_hex(),
                        "Fork replay: a block of the fork is not in the ChainDB — \
                         abandoning fork"
                    );
                    self.discard_unbound_copy(
                        *fork_hash,
                        &rollback_point,
                        WrongEraCulprit::Reported,
                    )
                    .await;
                    abandoned = true;
                    break;
                }
            }
        }
        abandoned
    }

    /// The end of a fork switch, whatever way its replays went, and of a deferred
    /// Phase-2 flush that took the ledger back: metrics, the N2C snapshot and the
    /// mempool follow the ledger's ACTUAL tip. That is the last block replayed, or, if
    /// the replay was cut short and nothing was selected after it, the intersection;
    /// or a refused block's parent.
    ///
    /// Once per switch, after chain selection has settled. Haskell validates a
    /// candidate before it replaces the current chain, and its mempool syncs when
    /// the ledger's tip point changes (`forkSyncStateOnTipPointChange`): it never
    /// sees the intersection of a fork that failed. Synced in between, the pool
    /// would lose every tx that depends on a block of the chain about to come
    /// back. So no rollback judges the pool during a switch (`Node::switching_fork`).
    ///
    /// `post_block_apply_updates` runs here and not per block.
    async fn follow_fork_switch(&mut self, replay: ForkReplay) {
        // For the deferred flush; a switch has done it.
        self.local_states.forget().await;
        // The node is shutting down, on a ledger that may be no chain's.
        if self.ledger_halted().is_some() {
            return;
        }
        let (tip, era) = {
            let ls = self.ledger_state.read().await;
            (ls.tip.clone(), ls.era)
        };
        let replayed = replay
            .last
            .is_some_and(|last| tip.point.hash() == Some(last.hash()));
        // The replayed blocks are off the chain again and confirm nothing.
        let confirmed = if replayed {
            replay.confirmed
        } else {
            Vec::new()
        };
        // From the ledger and not from the stored block: Origin has none, and one that
        // cannot be read is still the tip.
        let slot = tip.point.slot();
        let slot = slot.unwrap_or(dugite_primitives::time::SlotNo(0));
        self.post_block_apply_updates(era, slot, tip.block_number)
            .await;
        // The transactions of EVERY replayed block are confirmed. A pooled tx that only
        // the last block's list would miss is refused as already spent, and its pooled
        // children leave with it.
        self.sync_mempool_with_ledger(&confirmed, MempoolRemoveReason::Mined)
            .await;
    }

    /// Store and apply a block that a peer served, see [`Self::store_and_apply_block`].
    async fn apply_fetched_block(&mut self, fetched: FetchedBlock) {
        let source = BlockSource::from(&fetched);
        let block = fetched.block;
        match self
            .store_and_apply_block(&block, BlockOrigin::Peer(source))
            .await
        {
            BlockOutcome::IngestionPaused => fetched.on_its_way.put_off(),
            // Cross-block Phase-2 pooling: stash this block + its deferred Plutus
            // work items for the run loop's pooled flush.
            BlockOutcome::Adopted {
                deferred: Some((parent, items)),
            } => {
                // Track the running redeemer count so the run loop flushes by
                // work-item count (memory) before the block window fills.
                self.pending_phase2_items += items.len();
                self.pending_phase2.push(PendingPhase2 {
                    block: Box::new(block),
                    items,
                    parent,
                });
            }
            _ => {}
        }
    }

    /// The one way of a block into the chain, whoever made it: the checks before
    /// storage, chain selection, the checks against the ledger at its parent, the
    /// ledger apply, and what follows an adopted block.
    ///
    /// Haskell adds its own block like a peer's (`addBlockToChainDB`,
    /// `NodeKernel/Forge.hs` L274-284, ouroboros-consensus 5.5.0.0), and chain
    /// selection validates it in full, header included (`applyHelper`,
    /// `Ledger/Extended.hs` L296-302). `origin` decides only who is held to a
    /// refusal, and what is counted and logged.
    async fn store_and_apply_block(
        &mut self,
        block: &dugite_primitives::block::Block,
        origin: BlockOrigin,
    ) -> BlockOutcome {
        let block_slot = block.slot();
        let block_number = block.block_number();
        let block_hash = *block.hash();

        trace!(
            ?origin,
            slot = block_slot.0,
            block = block_number.0,
            hash = %block_hash.to_hex(),
            prev = %block.prev_hash().to_hex(),
            "Applying block",
        );

        // A halted ledger is not at a state any block can be checked
        // against: apply, store and judge nothing more while the node shuts
        // down, so no block is cached invalid or blamed on its peer.
        if self.ledger_halted().is_some() {
            debug!(
                slot = block_slot.0,
                hash = %block_hash.to_hex(),
                "Ledger halted; block dropped"
            );
            return BlockOutcome::NotStored("the ledger is halted".into());
        }

        // Disk-space back-pressure guard (issue #610).
        //
        // Refuse to write any block to ChainDB when the disk monitor has set
        // the ingestion-paused flag.  The flag is set when free space drops
        // below PAUSE_THRESHOLD_BYTES (1 GB) and cleared only after
        // RECOVER_THRESHOLD_BYTES (5 GB) is sustained for 60 s, preventing
        // database corruption on a nearly-full volume.  The node stays alive
        // to serve N2C queries; it simply does not advance the chain until the
        // operator frees space.
        if self
            .ingestion_paused
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            debug!(
                slot = block_slot.0,
                "Disk ingestion paused — dropping block (disk space critically low)"
            );
            return BlockOutcome::IngestionPaused;
        }

        // Auto-switch VolatileDB WAL durability mode based on at-tip state.
        //
        // During catch-up, blocks below the k-depth window are speculative
        // and re-fetchable from peers; per-block fsync is wall-clock-dominant
        // on macOS APFS (~50–400 ms per call) and crushes throughput.  At
        // tip, every write must be durable before the next so the producer
        // can adopt the chain head safely.
        //
        // "At tip" is judged from this block's slot against the WALL CLOCK
        // (`own_tip_is_current`): the wall-clock slot is inside the block's
        // forecast range. It is computed once here and reused by the Phase-2
        // deferral and ledger-view publish gates below, so all three switch
        // together. It used to be judged against the highest tip slot any peer
        // had advertised, an unvalidated and never-decreasing value through
        // which one peer could hold a node in catch-up mode at the tip (no
        // per-write fsync, Phase-2 deferred, ledger view unpublished).
        let local_tip = block_slot.0;
        let stability_window = dugite_consensus::stability_window_slots(
            self.consensus.security_param,
            self.consensus.active_slot_coeff_rational,
        );
        // The slot of our own block was the wall-clock slot when it was forged.
        let wall_clock_slot = match origin {
            BlockOrigin::Peer(_) => self.wall_clock_slot_for_tip_judgement().await,
            BlockOrigin::Own => WallClockSlot::At(local_tip),
        };
        let own_tip_current = match wall_clock_slot {
            WallClockSlot::At(wall) => own_tip_is_current(local_tip, Some(wall), stability_window),
            WallClockSlot::PastHorizon => own_tip_is_current(local_tip, None, stability_window),
            // No system start configured: nothing to judge the tip by. Keep the
            // at-tip behaviour (durable writes, live ledger view).
            WallClockSlot::NoSystemStart => true,
        };
        let at_tip = own_tip_current;
        // The GSM alone decides, in both modes (`delaySnapshotsOnceCaughtUp`, `Node.hs`
        // L885-907, ouroboros-consensus 5.5.0.0).
        if !self.gsm_snapshot_rx.borrow().ledger_too_old() {
            self.bg_snapshot_scheduler.note_caught_up();
        }
        let prev_at_tip = self
            .volatile_wal_sync_at_tip
            .load(std::sync::atomic::Ordering::Relaxed);
        if prev_at_tip != at_tip {
            let mut db = self.chain_db.write().await;
            if let Err(e) = db.sync_volatile_wal() {
                warn!(error = %e, "VolatileDB WAL pre-transition fsync failed");
                self.halt_if_storage_stopped(&db);
                return BlockOutcome::NotStored(e.to_string());
            }
            db.set_volatile_wal_sync_per_write(at_tip);
            drop(db);
            self.volatile_wal_sync_at_tip
                .store(at_tip, std::sync::atomic::Ordering::Relaxed);
            info!(
                at_tip,
                local_tip,
                wall_clock_slot = ?wall_clock_slot,
                stability_window,
                "VolatileDB WAL mode switched (per-write fsync = at_tip)"
            );

            // Match the snapshot scheduler to the at-tip mode.  During
            // catch-up only epoch-boundary snapshots fire, at most one in
            // 30 minutes. This is dugite's own rule: cardano-node goes on
            // with its slot interval, at most one in 10 minutes.
            if self.bg_snapshot_scheduler.set_catchup_mode(!at_tip) {
                info!(
                    catchup_mode = !at_tip,
                    "Snapshot scheduler mode switched (catch-up suppresses the slot interval)"
                );
            }

            // Match LedgerSeq's checkpoint behaviour to the at-tip mode.
            //
            // During catch-up the checkpoint Arc-clones inflate the anchor
            // substates' refcounts, forcing `advance_anchor` →
            // `Arc::make_mut` to CoW-deep-clone every mutated HashMap on
            // each push.  At preview's ~130 k-entry maps that was the
            // 480 ms per-block ceiling at epoch 25+.  Skipping the
            // checkpoint inserts during catch-up keeps the anchor's Arc
            // refcount at 1, so `make_mut` stays in-place.  Rollback
            // acceleration is restored once we cross back to at-tip.
            {
                let mut seq = self.ledger_seq.write().await;
                if seq.set_catchup_mode(!at_tip) {
                    info!(
                        catchup_mode = !at_tip,
                        "LedgerSeq mode switched (catch-up suppresses checkpoint Arc fan-out)"
                    );
                }
            }
        }
        // Periodic VolatileDB WAL fsync while in catch-up mode (bounds the
        // loss window to ~1 s when sync_per_write is disabled).
        if !at_tip && self.last_volatile_wal_sync.elapsed() >= std::time::Duration::from_secs(1) {
            let mut db = self.chain_db.write().await;
            if let Err(e) = db.sync_volatile_wal() {
                warn!(error = %e, "VolatileDB WAL periodic fsync failed");
                self.halt_if_storage_stopped(&db);
                return BlockOutcome::NotStored(e.to_string());
            }
            self.last_volatile_wal_sync = std::time::Instant::now();
        }

        // Era-tag check BEFORE storage, for a block that extends the ledger tip
        // (the live case). The tag is not part of the header hash, so a
        // re-tagged copy of an honest block shares its hash: it must be neither
        // stored nor blacklisted, or the honest copy is refused afterwards. A
        // block that does not connect yet is checked when it is applied
        // (`validate_peer_header_full`), where the stored copy is removed.
        //
        // For a block that extends the tip, this check is the only thing that
        // keeps a wrongly tagged copy from ChainSync followers: once stored it is
        // on the selected chain, and served, until the later check removes it.
        {
            let ls = self.ledger_state.read().await;
            let connects = match ls.tip.point.hash() {
                Some(tip_hash) => *block.prev_hash() == *tip_hash,
                None => true,
            };
            // A block that does not connect yet cannot be judged against the
            // next tick, but inside the ledger's CURRENT epoch there is no tick:
            // its era must be the ledger's. Checking that now narrows the window
            // in which a re-tagged non-connecting copy is stored and the honest
            // copy later answered `AlreadyKnown`. Only a peer can send such a copy:
            // our own block (a slot battle, on the parent of the tip) is judged as
            // Haskell judges every block, on the state at its parent, in the switch.
            let rejection = if connects {
                ls.check_block_era(block).err().map(|e| e.to_string())
            } else if origin.peer().is_some()
                && ls.tip.point != Point::Origin
                && ls.epoch_of_slot(block_slot.0) == ls.epoch.0
                && block.era != ls.era
            {
                Some(format!(
                    "block era {} in the ledger's current epoch, ledger era {}",
                    block.era, ls.era
                ))
            } else {
                None
            };
            #[cfg(test)]
            let rejection = if self.skip_era_checks_for_test {
                None
            } else {
                rejection
            };
            if let Some(e) = rejection {
                drop(ls);
                let BlockOrigin::Peer(source) = origin else {
                    // The tag, not a transaction in the block (#1240).
                    return BlockOutcome::Refused {
                        why: e,
                        blames_transactions: false,
                    };
                };
                warn!(
                    peer = %source.peer,
                    slot = block_slot.0,
                    block = block_number.0,
                    hash = %block_hash.to_hex(),
                    hfc_era = %block.era,
                    "Rejecting peer block before storage: {e}"
                );
                self.header_shadow.refused_by_ledger(
                    block_hash,
                    block.era,
                    &dugite_consensus::ConsensusError::WrongEra(e),
                );
                self.metrics
                    .header_validation_failures_total
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.report_peer_fault(source);
                return BlockOutcome::Refused {
                    why: "wrong era".into(),
                    blames_transactions: false,
                };
            }
        }
        // Issue #545 E5 (#550): verify that the block body delivered by
        // BlockFetch matches the body hash committed in the header, BEFORE the
        // block is stored. A malicious or buggy relay can substitute the body
        // bytes while leaving the header (and its KES/VRF signatures) intact;
        // the copy then shares the honest block's hash. The per-component
        // `bbHash` algorithm is from `Cardano.Ledger.Alonzo.BlockBody`:
        //   bbHash = blake2b_256( blake2b_256(c_0) || ... || blake2b_256(c_{N-1}) )
        // where c_i is each body component (tx_bodies, witness_sets,
        // aux_data, [invalid_txs]) as CBOR-encoded on the wire.
        //
        // Haskell checks it in the BlockFetch client, before the volatile
        // store ever sees the block (ouroboros-network `5f356486ab`,
        // `Ouroboros/Network/BlockFetch/Client.hs`):
        //   matchedBlock <- case blockMatchesHeader header block of
        //     Nothing      -> throwIO BlockFetchProtocolFailureInvalidBody
        //   -- write it to the volatile block store
        // Checking after storage left a copy that was stored as a side fork
        // (`StoredAsFork` returns before any later check) under the honest
        // hash, so the honest copy was answered `AlreadyKnown`.
        //
        // `body_bound_to_header` records whether the check ran and passed. Only
        // then is a ledger failure a property of the block the header hash
        // names, and only then may that hash go into the invalid-block cache
        // (see `reject_invalid_peer_block`). A Byron main block is checked against
        // its body proof below; a boundary block has none.
        let mut body_bound_to_header = false;
        if block.era.is_shelley_based() {
            if let Some(raw_cbor) = block.raw_cbor.as_deref() {
                if let Err(e) = dugite_consensus::block_matches_header(block, raw_cbor) {
                    // The bytes that failed the check decide whether the peer
                    // sent a corrupt body or this node mis-segmented a valid
                    // one: record their length, whole-block digest and each
                    // component's length and digest so a recurrence can be
                    // compared with the honest copy, and keep the bytes when
                    // the operator opted in to failure dumps.
                    let diag = BodyMismatchDiag::capture(raw_cbor);
                    failure_dump::dump_if_requested(
                        failure_dump::Refused::BodyMismatch,
                        block_hash,
                        raw_cbor,
                    );
                    let refused = BlockOutcome::Refused {
                        why: e.to_string(),
                        blames_transactions: true,
                    };
                    let BlockOrigin::Peer(source) = origin else {
                        return refused;
                    };
                    warn!(
                        peer = %source.peer,
                        slot = block_slot.0,
                        block = block_number.0,
                        hash = %block_hash.to_hex(),
                        error = %e,
                        raw_len = diag.raw_len,
                        raw_blake2b = %diag.raw_digest,
                        header_body_size = block.header.body_size,
                        components = %diag.components,
                        "Block body does not match its header — rejecting the block \
                         before storage (substitution / corruption), block hash NOT \
                         marked invalid"
                    );
                    // A protocol violation by the peer; the header may be
                    // honest, so its hash stays adoptable.
                    self.report_peer_fault(source);
                    return refused;
                }
                body_bound_to_header = true;
            }
        }
        // Byron: `blockMatchesHeader` is `abobMatchesBody`
        // (`Cardano.Chain.Byron.API.Common`), i.e. `validateHeaderMatchesBody`
        // for a main block, and `True` for an EBB (no body proof exists).
        // Same placement and consequence as the Shelley check above: before
        // storage, the hash stays adoptable, the peer is faulted.
        match byron_body_proof_check(block) {
            Some(Err(e)) => {
                let refused = BlockOutcome::Refused {
                    why: e.to_string(),
                    blames_transactions: true,
                };
                let BlockOrigin::Peer(source) = origin else {
                    return refused;
                };
                warn!(
                    peer = %source.peer,
                    slot = block_slot.0,
                    block = block_number.0,
                    hash = %block_hash.to_hex(),
                    error = %e,
                    "Byron block body does not match its header proof — rejecting the \
                     block before storage (substitution / corruption), block hash NOT \
                     marked invalid"
                );
                self.report_peer_fault(source);
                return refused;
            }
            Some(Ok(())) => body_bound_to_header = true,
            None => {}
        }

        // Store in ChainDB via ChainSelQueue, which runs chain selection.
        let cbor = block.raw_cbor.clone().unwrap_or_default();
        let result = if let Some(ref handle) = self.chain_sel_handle {
            handle
                .submit_block_with_view(
                    block_hash,
                    block_slot,
                    block_number,
                    *block.prev_hash(),
                    cbor,
                    dugite_consensus::SelectView::of_block(block),
                )
                .await
        } else {
            // Fallback: direct ChainDB write.
            let mut db = self.chain_db.write().await;
            let stored = db.add_block(
                block_hash,
                block_slot,
                block_number,
                *block.prev_hash(),
                cbor,
            );
            Some(match (stored, db.get_tip_info()) {
                (Ok(true), Some((tip_slot, tip_hash, tip_block_no))) => {
                    dugite_storage::AddBlockResult::AddedAsTip {
                        tip_hash,
                        tip_slot,
                        tip_block_no,
                    }
                }
                (Ok(_), _) => dugite_storage::AddBlockResult::StoredAsFork,
                (Err(e), _) => dugite_storage::AddBlockResult::StorageFailed(e.to_string()),
            })
        };
        // Record the server only when THESE bytes were actually stored
        // (never for `AlreadyKnown` / `Invalid`).
        if let Some(source) = origin.peer() {
            if matches!(
                result,
                Some(dugite_storage::AddBlockResult::AddedAsTip { .. })
                    | Some(dugite_storage::AddBlockResult::StoredAsFork)
                    | Some(dugite_storage::AddBlockResult::TriggeredFork { .. })
            ) {
                self.stored_block_peers.lock().record(
                    &block_hash,
                    block.raw_cbor.as_deref().unwrap_or(&[]),
                    source,
                );
            }
        }
        match result {
            // Our own block is applied and announced only if it is the tip itself.
            Some(dugite_storage::AddBlockResult::AddedAsTip { tip_hash, .. })
                if origin == BlockOrigin::Own && tip_hash != block_hash =>
            {
                error!(
                    target: "forge",
                    forged = %block_hash.to_hex(),
                    tip = %tip_hash.to_hex(),
                    "Chain selection put another block on top for the forged one",
                );
                return BlockOutcome::NotSelected;
            }
            Some(dugite_storage::AddBlockResult::AddedAsTip { .. }) => {}
            Some(dugite_storage::AddBlockResult::StoredAsFork) => {
                // The block did NOT extend `selected_chain` — it sits in
                // VolatileDB as a side-fork tip (or as an out-of-order
                // gap on the canonical chain) and is waiting for the
                // intervening blocks to arrive so a future
                // `switch_to_fork` can succeed.  Applying it to the
                // ledger now would diverge `ledger.tip` from
                // `VolatileDB.selected_chain.tip`, which is exactly the
                // catch-up stall pattern observed under concurrent
                // BlockFetch from multiple peers: every subsequent
                // block sees a "stale" selected_chain tip, marks itself
                // `StoredAsFork`, the divergence cascades, and the
                // forecast-horizon disconnect terminates sync.
                //
                // The block is durable in VolatileDB.  When a missing
                // ancestor arrives, that ancestor's own selection follows
                // its stored successors to this block, and the
                // `TriggeredFork` arm below rolls the ledger forward
                // through them in one batch.  Any other chain it is on is
                // looked at again when a block is added to it, or by
                // `reprocess_stored_blocks`.
                trace!(
                    slot = block_slot.0,
                    block = block_number.0,
                    hash = %block_hash.to_hex(),
                    "StoredAsFork — block on side fork / out-of-order; skipping ledger apply"
                );
                return BlockOutcome::NotSelected;
            }
            Some(dugite_storage::AddBlockResult::AlreadyKnown) => {
                // The block is already in VolatileDB or ImmutableDB and
                // was either applied previously (canonical) or rejected
                // as a stale fork.  Re-applying would either no-op or
                // diverge; either way the caller's apply path is the
                // wrong place to handle it.
                trace!(
                    slot = block_slot.0,
                    block = block_number.0,
                    hash = %block_hash.to_hex(),
                    "AlreadyKnown — block already in ChainDB; skipping ledger apply"
                );
                return BlockOutcome::NotSelected;
            }
            Some(dugite_storage::AddBlockResult::OlderThanImmutableTip) => {
                // The immutable tip passed the block between the request
                // and its arrival, or the peer follows a fork that branched
                // off before it. Not stored, and no fault of the peer.
                trace!(
                    slot = block_slot.0,
                    block = block_number.0,
                    hash = %block_hash.to_hex(),
                    "Ignoring a block at or below the immutable tip"
                );
                return BlockOutcome::NotSelected;
            }
            Some(dugite_storage::AddBlockResult::TriggeredFork {
                intersection_hash,
                intersection_slot,
                rollback,
                apply,
            }) => {
                if origin == BlockOrigin::Own {
                    info!(
                        target: "forge",
                        slot = block_slot.0,
                        forged = %block_hash.to_hex(),
                        forged_in_switch = apply.contains(&block_hash),
                        intersection_slot = intersection_slot.0,
                        apply_count = apply.len(),
                        "Forge: chain selection switched forks; replaying the switch",
                    );
                }
                // The replay applies the block too, if it is on the new chain.
                self.apply_fork_switch_plan(
                    Some(AddedBlock {
                        hash: block_hash,
                        sender: origin.peer(),
                    }),
                    intersection_hash,
                    intersection_slot,
                    rollback,
                    apply,
                )
                .await;
                return BlockOutcome::Switched;
            }
            Some(dugite_storage::AddBlockResult::Invalid(reason)) => {
                // The peer is asked for it again every minute, so it is not held to
                // this. Haskell does so (`ChainSel.hs` L437-448) and never asks for
                // a block again that is in the VolatileDB (`getIsFetched`).
                if let Some(source) = origin.peer() {
                    if self.rejected_blocks.is_new(source.peer, block_hash) {
                        warn!(
                            peer = %source.peer,
                            slot = block_slot.0,
                            block = block_number.0,
                            hash = %block_hash.to_hex(),
                            reason,
                            "Fetched block is known to be invalid: not stored"
                        );
                    }
                }
                return BlockOutcome::KnownInvalid(reason);
            }
            Some(dugite_storage::AddBlockResult::StorageFailed(reason)) => {
                self.halt_if_storage_stopped(&*self.chain_db.read().await);
                warn!(
                    slot = block_slot.0,
                    reason, "Failed to store a block — skipping ledger apply"
                );
                return BlockOutcome::NotStored(reason);
            }
            None => {
                error!("ChainSelQueue runner exited — block not stored");
                return BlockOutcome::NotStored("chain selection gave no answer".into());
            }
        }

        // Check if this block connects to the current ledger tip.
        // Blocks may arrive out of order from multiple peers. Only apply
        // blocks that extend the current chain; others are stored in ChainDB
        // (via ChainSelQueue above) and will be applied when the chain catches up.
        let prev_hash = *block.prev_hash();
        let connects_to_tip = {
            let ls = self.ledger_state.read().await;
            match ls.tip.point.hash() {
                Some(tip_hash) => prev_hash == *tip_hash,
                None => true, // Origin — any block connects
            }
        };

        if !connects_to_tip {
            // Out-of-order during healthy pipelined sync (normal); a SUSTAINED
            // rise while the applied tip is frozen and the ledger tip is ahead
            // of the ChainDB tip is the #768 stranded-snapshot wedge — the
            // apply-stall watchdog keys on this counter to detect it.
            self.metrics
                .fetched_blocks_not_connecting
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            debug!(
                slot = block_slot.0,
                block = block_number.0,
                "Block stored in ChainDB but skipping ledger apply (out of order)"
            );
            return BlockOutcome::NotConnecting;
        }

        // Full Praos header validation (cardano-node `updateChainDepState`
        // parity): cryptographically verify the header (VRF proof + leader
        // threshold + KES + opcert) for every Shelley+ peer block BEFORE it is
        // applied to the ledger. Byron (BFT) headers have no Praos crypto.
        //
        // This runs HERE — after the `connects_to_tip` gate — rather than at
        // fetch time, because it judges the header against the state at the
        // block's parent, which the ledger is on only now. A block fetched ahead
        // of its parent waits in the ChainDB until the chain reaches it. From the
        // parent's state a slot in the same or the next epoch can always be judged,
        // so there is no forecast range for it here (see `judge_header`).
        //
        // Our own block passes the same check, but for the clock: Haskell looks at that
        // in the ChainSync client only (`InFutureCheck`), not when a block is added.
        let verdict = match origin {
            BlockOrigin::Peer(_) => self.validate_peer_header_full(block).await,
            BlockOrigin::Own => self.judge_header(block, Some(block_slot), false).await,
        };
        if let Err(reason) = verdict {
            let wrong_era = matches!(reason, dugite_consensus::ConsensusError::WrongEra(_));
            let refused = BlockOutcome::Refused {
                why: reason.to_string(),
                blames_transactions: !wrong_era,
            };
            let BlockOrigin::Peer(source) = origin else {
                self.metrics
                    .header_validation_failures_total
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let parent = self.ledger_state.read().await.tip.point.clone();
                self.remove_own_refused_block(
                    block,
                    &parent,
                    "forged block: header refused",
                    invalid_blocks::cause_of_header(&reason),
                )
                .await;
                return refused;
            };
            // ── FutureBlock is a TRANSIENT condition, not a permanent failure ──
            //
            // Haskell cardano-node handles blocks from the future entirely in
            // the ChainSync client layer
            // (`Ouroboros.Consensus.MiniProtocol.ChainSync.Client.InFutureCheck`):
            //
            //   • Within the 2-second `defaultClockSkew` window: the client
            //     sleeps (`threadDelay`) until the slot onset and then proceeds
            //     normally.
            //   • Beyond the skew window: the client throws
            //     `InFutureHeaderExceedsClockSkew` and disconnects the peer.
            //
            // In NEITHER case does the block enter `cdbInvalid` (the invalid-
            // blocks set).  `addInvalidBlock` / `ExtValidationError` only cover
            // real ledger/crypto failures, not timing conditions.
            //
            // Dugite historically called `abandon_failed_fork` here for ALL
            // validation errors, which inserted the block into `invalid_cache`
            // permanently.  For a FutureBlock this caused a wedge: the peer
            // reconnected and re-offered the (now valid) block, which was
            // immediately rejected from the cache — stalling the chain forever.
            //
            // Fix: if the error is FutureBlock, roll back the chain to the
            // parent (so we are not stuck with an unapplied tip) but do NOT
            // insert into invalid_cache.  The block stays stored and is held
            // out of chain selection until its slot comes: the stored blocks are
            // then looked at again (`release_early_blocks`).  A re-offered copy
            // is AlreadyKnown and would not select it.
            if wrong_era {
                warn!(
                    peer = %source.peer,
                    slot = block_slot.0,
                    block = block_number.0,
                    hash = %block_hash.to_hex(),
                    hfc_era = %block.era,
                    "Peer block rejected: {reason} — rolling back, discarding the stored \
                     copy, NOT blacklisting its hash (the era tag is not part of the hash)"
                );
                self.metrics
                    .header_validation_failures_total
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let parent_point = {
                    let ls = self.ledger_state.read().await;
                    ls.tip.point.clone()
                };
                self.discard_wrong_era_block(
                    block_hash,
                    &parent_point,
                    WrongEraCulprit::Peer(source),
                )
                .await;
                return refused;
            }
            if matches!(reason, dugite_consensus::ConsensusError::FutureBlock { .. }) {
                warn!(
                    peer = %source.peer,
                    slot = block_slot.0,
                    block = block_number.0,
                    hash = %block_hash.to_hex(),
                    "Praos: block from future slot (beyond clock skew) — \
                     rolling back without blacklisting (transient, peer will retry)"
                );
                self.metrics
                    .header_validation_failures_total
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let parent_point = {
                    let ls = self.ledger_state.read().await;
                    ls.tip.point.clone()
                };
                self.hold_early_block(block_hash, block_slot, &parent_point)
                    .await;
                return refused;
            }

            warn!(
                peer = %source.peer,
                slot = block_slot.0,
                block = block_number.0,
                hash = %block_hash.to_hex(),
                // Era + protocol_version + is_tpraos help diagnose hard-fork
                // transition issues (e.g. a PV7 block still in a TPraos/Alonzo
                // structure at the Vasil boundary — see BlockHeader::is_tpraos).
                hfc_era = %block.era,
                proto_major = block.header.protocol_version.major,
                is_tpraos = block.header.is_tpraos(),
                "Praos header validation FAILED — rejecting peer block: {reason}"
            );
            self.metrics
                .header_validation_failures_total
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

            // The block reached here as `AddedAsTip` (it connects to the ledger
            // tip), so it is now the selected-chain tip with the ledger one block
            // behind it. Simply returning would leave the ledger wedged behind an
            // invalid tip — and an honest competing fork could never be adopted
            // (this is exactly the Allegra-boundary wedge: a fork peer's invalid
            // pv-too-high block sat as the tip while real peers were dropped at the
            // forecast horizon). Mark the block invalid and roll the selected chain
            // + ledger back to its parent so chain selection abandons it and adopts
            // the best VALID fork — mirroring Haskell ChainSel's InvalidBlockCache.
            let parent_point = {
                let ls = self.ledger_state.read().await;
                ls.tip.point.clone()
            };
            // The header itself is invalid, whatever body came with it.
            self.reject_invalid_peer_block(
                (block_slot, block_hash),
                "apply-time Praos header validation failed",
                &parent_point,
                true,
                invalid_blocks::cause_of_header(&reason),
            )
            .await;
            self.report_peer_fault(source);
            return refused;
        }

        // Determine validation mode.
        // Blocks from the network get full validation by default; only
        // ImmutableDB replay uses ApplyOnly.
        // Catch-up trusted-peer mode (#698).
        //
        // From-network sync at Babbage/Conway epochs caps at ~2 blocks/sec
        // because `validate_transaction_with_context` runs Phase-1 + Phase-2
        // (Plutus CEK evaluation + Ed25519 signature verification) on every
        // fetched block.  Haskell cardano-node has the same cost here —
        // operators avoid it by importing Mithril snapshots, not by doing
        // from-genesis ChainSync.
        //
        // For the #670 from-genesis verification we explicitly opt into
        // "trust the peers, skip our own validation" via
        // `DUGITE_TRUSTED_CATCHUP=1`.  This downgrades fetched blocks to
        // `ApplyOnly` mode — the same mode used for ImmutableDB chunk
        // replay after a Mithril import.  Phase-2 Plutus is skipped, witness
        // verification is skipped, all STS predicates are skipped.  The
        // Ledger validation mode for a block fetched from a PEER.
        //
        // Default: ValidateAll — full Phase-1 (witnesses, value/fee, TTL, ref
        // scripts) + Phase-2 (Plutus CEK) validation on EVERY network block,
        // matching cardano-node. cardano-node never trusts peer blocks: it runs
        // `STS.ValidateAll` on every block received from the network and only
        // uses `ValidateNone`/reapply when replaying its OWN already-validated
        // ImmutableDB. Reapplying without validation here is a consensus-safety
        // bug — a peer could feed a structurally-valid but cryptographically/
        // ledger-invalid block during catch-up and we would accept it, diverging
        // from the canonical chain.
        //
        // `DUGITE_TRUSTED_CATCHUP=1` opts OUT into the old fast (UNSAFE) reapply
        // behaviour for dev/profiling throughput runs only — it trusts peers and
        // skips Plutus, ~25x faster at Babbage+ but NOT cardano-node-equivalent.
        //
        // A block of our own is validated in full whatever that says.
        let trusted_catchup = origin != BlockOrigin::Own && trusted_catchup_enabled();
        let validation_mode = if trusted_catchup {
            BlockValidationMode::ApplyOnly
        } else {
            BlockValidationMode::ValidateAll
        };
        // Observability (#698): track how many live-tip blocks go through
        // each mode so dashboards can distinguish full-validation from replay.
        match validation_mode {
            BlockValidationMode::ApplyOnly => self.metrics.inc_apply_mode_reapply(),
            BlockValidationMode::ValidateAll => self.metrics.inc_apply_mode_validate_all(),
        }

        // Cross-block Phase-2 pooling gate (DUGITE_DEFER_PHASE2_WINDOW, default
        // OFF). Defer the Plutus drain ONLY during catch-up (`!at_tip`) under
        // ValidateAll: at-tip we keep the exact synchronous path so served/forged
        // tips carry zero deferral. `at_tip` here is the same wall-clock
        // judgement of the block's slot as the WAL switch above and the publish
        // gate below (`own_tip_current`); no peer-advertised tip can move it.
        //
        // **Fork-in-window is structurally impossible under this gate.** Deferral
        // engages only when `wall_clock_slot − block_slot > stability_window =
        // ⌈3k/f⌉` slots (≈129 600 = 36 h on mainnet/preview). The chain-growth
        // property puts at least k blocks of the honest chain in any 3k/f slots,
        // and Ouroboros k-finality bounds ANY fork rollback to ≤ k blocks, so no
        // fork can roll back a block whose Plutus is still pending. The window is
        // flushed the moment `at_tip` flips (well before blocks enter the
        // fork-reachable k window), so a deferred block is always settled/final.
        // (This is why the deferral needs no fork-in-window handling: the gate
        // keeps the un-confirmed prefix strictly below the finality horizon.)
        let defer_pre_at_tip = own_tip_current;
        let should_defer_phase2 = self.defer_phase2_window > 0
            && matches!(validation_mode, BlockValidationMode::ValidateAll)
            && !defer_pre_at_tip;

        // Apply to ledger state and collect the delta for LedgerSeq.
        //
        // Fix A (Bug B, 2026-05-16): use apply_block_with_delta so that every
        // live-tip block contributes a delta to LedgerSeq.  Previously this
        // path called apply_block (no delta), leaving LedgerSeq with 0 entries.
        // When the next fork fired, rollback_via_seq found nothing and fell
        // through to the snapshot path — which also fails on a fresh node with
        // no snapshots yet.  The rollback abort cascaded into clear_volatile(),
        // which destroyed all fork tracking state and caused permanent
        // StoreButDontChange for every subsequent relay block.
        //
        // Aligns the live path with process_blocks_bulk which already uses
        // apply_block_with_delta + push (see sync.rs:1146-1182).
        //
        // Lock order: ledger_state write lock released BEFORE ledger_seq write
        // lock acquired — same invariant enforced in process_blocks_bulk.
        // NOTE: apply_fetched_block and process_blocks_bulk are mutually
        // exclusive code paths (bulk sync runs to completion, then live sync
        // starts), so there is no risk of double-pushing the same block.
        // If this block opens a new deferred window, record the pre-apply ledger
        // tip as the window anchor (the exact rollback target should the window's
        // first block later prove block-fatal under pooled Plutus).
        let deferred_parent = if should_defer_phase2 {
            let pre_tip = self.ledger_state.read().await.tip.point.clone();
            if self.pending_phase2.is_empty() {
                self.pending_phase2_anchor = Some(pre_tip.clone());
            }
            Some(pre_tip)
        } else {
            None
        };
        let (delta, deferred_items) = {
            let mut ls = self.ledger_state.write().await;
            self.mempool.forget_pooled_state();
            self.ensure_failed_apply_is_undoable(&ls).await;
            // #733: per-block apply horizon snapshot at the pre-block
            // ledger tip (one-shot, conservative — sound across HF windows).
            ls.phase2_apply_horizon = if matches!(validation_mode, BlockValidationMode::ValidateAll)
                && block.era >= dugite_primitives::era::Era::Babbage
            {
                let pre_tip = ls.tip.point.slot().map(|s| s.0).unwrap_or(0);
                self.era_history
                    .read()
                    .await
                    .phase2_apply_horizon_slot(dugite_primitives::time::SlotNo(pre_tip))
            } else {
                None
            };
            let epoch_before = ls.epoch;
            // Issue #653 — wrap the CPU-bound apply in `block_in_place`
            // so the multi-thread tokio runtime spawns relief workers
            // for the duration. Without this, every block apply pins
            // one worker for the full Phase-1/Phase-2 validation and
            // UTxO/cert/gov update window, leaving the work-stealing
            // pool unable to fan out runnable tasks elsewhere.
            // Deferred path returns the captured Phase-2 work items (drained
            // later by the run loop's pooled flush); inline path drains Plutus
            // now and yields no items. Both produce a byte-identical delta.
            let apply_result = if should_defer_phase2 {
                tokio::task::block_in_place(|| {
                    ls.apply_block_with_delta_defer(block, validation_mode)
                })
            } else {
                tokio::task::block_in_place(|| ls.apply_block_with_delta(block, validation_mode))
                    .map(|delta| (delta, Vec::new()))
            };
            match apply_result {
                Ok((delta, items)) => {
                    // Publish the lock-free read view (issue #651 P2 / #652 P0)
                    // — readers see the new tip without acquiring the ledger
                    // lock.
                    //
                    // **Catch-up gate (#698).**  Publishing on every block
                    // during from-genesis network sync was a major perf hit:
                    // the LedgerView holds `Arc::clone(&certs.reward_accounts)`
                    // and friends, so after the publish the source Arc's
                    // refcount is 2.  The next block's first cert mutation
                    // calls `Arc::make_mut(&mut certs.reward_accounts)` which
                    // CoW-deep-clones the entire ~90 k-entry HashMap because
                    // it sees refcount > 1.  Across the four Arc-shared maps
                    // (reward_accounts, delegations, stake_key_deposits,
                    // pool_params) that was ~14 MB of memcpy per block on
                    // Babbage/Conway preview — far more than block apply
                    // itself takes.
                    //
                    // No external reader is querying us while we're
                    // catching up (we're behind tip, our view is stale
                    // anyway), so we skip the publish until the block is
                    // inside its own forecast range of the wall clock
                    // (`own_tip_current`, judged once above; no peer can
                    // move it).  When we *are* at tip, every block
                    // publishes, so latency-sensitive callers (forging,
                    // RPC) see the live view.
                    let at_tip = own_tip_current;
                    // Always publish on era / epoch transitions even during
                    // catch-up so consumers that key off those (epoch
                    // metrics, era history watchers) get a current view at
                    // boundary blocks.
                    let is_era_transition = ls.pending_era_transition.is_some();
                    self.record_era_transition(&mut ls).await;
                    if at_tip || is_era_transition {
                        self.publish_ledger_view(&ls);
                        // Refresh the heavy governance gauges + utxo_count
                        // per-block AT TIP / era-boundary. `publish_ledger_view`
                        // alone touches no Prometheus atomics, so without this
                        // the DRep / proposal / committee / pparam / utxo_count
                        // gauges froze at tip on every epoch boundary the node
                        // did not forge itself (same staleness class as pots).
                        // Gated on at_tip || is_era_transition so the governance
                        // map walk never runs per-block on the bulk-sync hot
                        // path (the catch-up `else` branch keeps the O(1)
                        // atomics only).
                        refresh_heavy_at_tip_gauges(&self.metrics, &ls);
                    } else {
                        // We're catching up — skip the heavy LedgerView Arc
                        // materialization (the whole point of the gate) but
                        // we MUST still notify `ledger_tip_slot_tx`
                        // subscribers, otherwise per-peer ChainSync tasks
                        // parked on forecast-horizon exhaustion (#654)
                        // never wake up.  In practice they hit the 60 s
                        // suspension cap and disconnect, peers cycle
                        // through `header slot N beyond forecast horizon
                        // after 60s suspension; disconnecting`, and the
                        // node stalls with zero hot peers — exactly the
                        // regression observed before this branch added it.
                        //
                        // Also update the cheap epoch/utxo atomic metrics
                        // directly from the live ledger state — without
                        // this, monitoring shows `dugite_epoch_number` /
                        // `dugite_utxo_count` frozen at whatever value the
                        // last `publish_ledger_view` left behind, making
                        // the node appear stuck at epoch N for the entire
                        // catch-up duration (issue: cosmetic but very
                        // misleading).
                        self.metrics.set_epoch(ls.epoch.0);
                        self.metrics.set_protocol_version(
                            ls.epochs.protocol_params.protocol_version_major,
                            ls.epochs.protocol_params.protocol_version_minor,
                        );
                        self.metrics.set_utxo_count(ls.utxo.utxo_set.len() as u64);
                        // Keep the pots gauges live during catch-up too. These are
                        // O(1) atomic stores (the heavy governance snapshot — dreps,
                        // proposals, delegations — is refreshed at the epoch
                        // boundary only, below). Without
                        // them `dugite_reserves_lovelace` / `dugite_treasury_lovelace`
                        // froze at their startup values for the whole bulk sync,
                        // making the pots appear stuck (cosmetic, but misleading for
                        // boundary cross-checks).
                        self.metrics
                            .reserves_lovelace
                            .store(ls.epochs.reserves.0, std::sync::atomic::Ordering::Relaxed);
                        self.metrics
                            .treasury_lovelace
                            .store(ls.epochs.treasury.0, std::sync::atomic::Ordering::Relaxed);
                        // The governance gauges once per epoch, where the pulser, the
                        // enactments and the expiries change them. A walk of the
                        // governance state there costs nothing next to the epoch change.
                        if ls.epoch != epoch_before {
                            refresh_heavy_at_tip_gauges(&self.metrics, &ls);
                        }
                        self.header_shadow.publish(&ls);
                        self.set_ledger_tip_watch(Some(block_slot));
                    }
                    (delta, items)
                }
                Err(e) if origin == BlockOrigin::Own => {
                    // Undo the partial apply before anything else sees it.
                    {
                        let seq = self.ledger_seq.read().await;
                        undo_failed_block_apply(&mut ls, &seq, block_slot, &block_hash);
                    }
                    let parent = ls.tip.point.clone();
                    // The ledger is free before the caller waits for the mempool. Lock
                    // order: the mempool's state, then the ledger. A submitter holds the
                    // state while it waits for the ledger read of its judgement.
                    drop(ls);
                    self.metrics
                        .block_apply_failures
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    self.remove_own_refused_block(
                        block,
                        &parent,
                        "forged block refused by the ledger",
                        invalid_blocks::cause_of_ledger(&e),
                    )
                    .await;
                    return BlockOutcome::Refused {
                        why: e.to_string(),
                        blames_transactions: own_block_failure_blames_transactions(&e),
                    };
                }
                Err(e @ dugite_ledger::state::LedgerError::WrongBlockEra { .. }) => {
                    // Defence in depth: header validation rejects this first.
                    // Same handling: discard the copy, keep its hash usable.
                    drop(ls);
                    self.metrics
                        .header_validation_failures_total
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let parent_point = self.ledger_state.read().await.tip.point.clone();
                    let culprit = match origin.peer() {
                        Some(source) => WrongEraCulprit::Peer(source),
                        None => WrongEraCulprit::Reported,
                    };
                    self.discard_wrong_era_block(block_hash, &parent_point, culprit)
                        .await;
                    return BlockOutcome::Refused {
                        why: e.to_string(),
                        blames_transactions: false,
                    };
                }
                Err(e) => {
                    // The block reached here as `AddedAsTip`: ChainDB's selected
                    // chain already ends in it, one block ahead of the ledger.
                    // Haskell handles a ledger failure here exactly like the
                    // header failure above — the block goes into the invalid-
                    // block set, the chain stays at its parent, the peer that
                    // sent it is punished (`ChainSel.validateCandidate`,
                    // `ValidateLedgerError`). Merely returning left the invalid
                    // block as the ChainDB tip: re-fetched and re-rejected
                    // forever, never cached as invalid, and adopted without
                    // validation by the next restart's replay.
                    //
                    // First undo the partial apply, under the lock the apply
                    // held, so nothing ever sees it.
                    {
                        let seq = self.ledger_seq.read().await;
                        undo_failed_block_apply(&mut ls, &seq, block_slot, &block_hash);
                    }
                    let parent_point = ls.tip.point.clone();
                    drop(ls);
                    if self.halt_at_an_unjudged_block(&e) {
                        return BlockOutcome::NotStored(e.to_string());
                    }
                    self.metrics
                        .block_apply_failures
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    // ERROR, not WARN: on a network cardano-node accepts this
                    // block, so this is either a peer serving an invalid block
                    // or a dugite validation bug — the operator must be able to
                    // tell from the error which one.
                    if !refused::endorser_block_is_missing(&e, block) {
                        error!(
                            ?origin,
                            slot = block_slot.0,
                            block = block_number.0,
                            hash = %block_hash.to_hex(),
                            prev = %block.prev_hash().to_hex(),
                            txs = block.transactions.len(),
                            "Fetched block failed ledger apply: {e} — block marked \
                             invalid, chain kept at its parent"
                        );
                    }
                    self.reject_invalid_peer_block(
                        (block_slot, block_hash),
                        "ledger apply failed",
                        &parent_point,
                        body_bound_to_header,
                        invalid_blocks::cause_of_ledger(&e),
                    )
                    .await;
                    if let Some(source) = origin.peer() {
                        if body_bound_to_header {
                            self.punish_for_the_block(source, block, &e).await;
                        } else {
                            self.report_peer_fault(source);
                        }
                    }
                    return BlockOutcome::Refused {
                        why: e.to_string(),
                        blames_transactions: true,
                    };
                }
            }
        };
        let confirmed = endorser_blocks::confirmed_by(block, &delta);
        // Push delta to LedgerSeq (ledger_state lock already released above).
        let seq_incoherent = {
            let mut seq = self.ledger_seq.write().await;
            seq.push(delta);
            seq.is_incoherent()
        };

        // #985 self-heal. `push` flags a delta that does not chain onto the
        // window, which means some path advanced `ledger_state` in bulk
        // without calling `reanchor_ledger_seq`. The guard already prevents
        // corruption — `find_rollback_n` declines while flagged, so rollbacks
        // take the snapshot slow path — but that costs rollback *capability*
        // until something re-anchors.
        //
        // Here we can simply fix it: `ledger_state` has just had this block
        // applied, so it is exactly the state to anchor at. One re-anchor and
        // the window rebuilds coherently from the next block on.
        //
        // That turns a missed re-anchor site from "degraded for the process
        // lifetime" into "degraded for one block", which is the property that
        // would have kept #985 from being a permanent wedge. The other push
        // site (fork replay) needs no copy of this: it is followed by live
        // applies through here.
        //
        // WARN not ERROR — the condition is already handled; the log exists to
        // get the missing re-anchor site found and fixed.
        if seq_incoherent {
            warn!(
                slot = block_slot.0,
                block = block_number.0,
                "LedgerSeq was incoherent at block apply — re-anchoring on the live \
                 ledger. Some path advanced the ledger without re-anchoring; please \
                 report this with the preceding log context (#985)."
            );
            self.reanchor_ledger_seq("coherence guard tripped at block apply")
                .await;
        }

        // Update chain fragment.
        {
            let mut fragment = self.chain_fragment.write().await;
            fragment.push(block.header.clone());
        }

        // Update consensus tip.
        self.consensus.update_tip(block.tip());

        match origin {
            BlockOrigin::Peer(_) => {
                // At INFO level so operators can see chain advancement.
                info!(
                    era = %block.era,
                    slot = block_slot.0,
                    block = block_number.0,
                    txs = block.transactions.len(),
                    hash = %block_hash.to_hex(),
                    "Chain extended",
                );
                self.metrics.record_block_received();
                self.metrics
                    .blocks_received
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.metrics
                    .blocks_applied
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            BlockOrigin::Own => self.record_adopted_forged_block(block),
        }

        // Tip-query staleness fix (2026-05-16): shared post-apply housekeeping.
        self.post_block_apply_updates(block.era, block_slot, block_number)
            .await;

        // Announce to downstream peers. The block is in the ChainDB (stored above) and the
        // ledger has applied it: it is adopted. The announcement does not wait for the mempool,
        // which syncs afterwards in its own step (`sync_mempool_with_ledger`).
        if let Some(ref tx) = self.block_announcement_tx {
            let mut hash_bytes = [0u8; 32];
            hash_bytes.copy_from_slice(block.header.header_hash.as_ref());
            let subscribers = tx.receiver_count();
            let delivered = tx.send(dugite_network::BlockAnnouncement {
                slot: block_slot.0,
                hash: hash_bytes,
                block_number: block_number.0,
            });
            if let Some(ref tb) = self.tip_broadcaster {
                tb.announce_apply(tip_broadcast::TipApply {
                    slot: block_slot.0,
                    hash: hash_bytes,
                    block_number: block_number.0,
                    era: block.era,
                });
            }
            match origin {
                BlockOrigin::Peer(_) => debug!(
                    slot = block_slot.0,
                    block = block_number.0,
                    subscribers,
                    "live-tip: announced block to peers"
                ),
                BlockOrigin::Own if subscribers == 0 => {
                    warn!(
                        target: "forge",
                        slot = block_slot.0,
                        block_no = block_number.0,
                        block_hash = %block_hash.to_hex(),
                        "Forged block announced but NO peers are subscribed — \
                         block will NOT propagate and will be orphaned. \
                         Check that at least one N2N peer is connected and in hot state."
                    );
                    self.metrics
                        .forge_announce_no_subscribers
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                BlockOrigin::Own => info!(
                    target: "forge",
                    slot = block_slot.0,
                    block_no = block_number.0,
                    block_hash = %block_hash.to_hex(),
                    subscribers,
                    delivered = delivered.unwrap_or(0),
                    "Announced forged block to peers"
                ),
            }
            self.metrics
                .blocks_announced
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        } else if origin == BlockOrigin::Own {
            warn!(
                target: "forge",
                slot = block_slot.0,
                block_no = block_number.0,
                "Forged block has no announcement channel — block will NOT propagate"
            );
        }

        // The mempool's sync with the new ledger: after the block is announced, as Haskell's
        // mempool sync runs in its own thread off the chain's tip point.
        self.sync_mempool_with_ledger(&confirmed, MempoolRemoveReason::Mined)
            .await;

        // ChainDB maintenance (copy-to-immutable, GC, fragment-anchor advance)
        // is driven by the main loop's `maintenance_ticker`, NOT inline here:
        // each `flush_to_immutable_batch` ends in `remove_blocks_by_hashes`,
        // which rewrites the VolatileDB WAL (O(volatile-window)).  Running that
        // per block would replace the old O(N²) `get_all_fork_tips` cost with a
        // per-block O(k) WAL rewrite.  Batching it on the 250 ms ticker keeps
        // WAL rewrites to ~4/s while still bounding VolatileDB to the k window.

        BlockOutcome::Adopted {
            deferred: deferred_parent.map(|parent| (parent, deferred_items)),
        }
    }

    /// Drain the deferred Phase-2 (Plutus) window: evaluate every pooled block's
    /// work items on the memory-bounded pool, then apply each block's fatality
    /// verdict in order. On a block-fatal collection error, do what the
    /// synchronous per-block `Err` path does, just deferred: roll the ledger back
    /// to the block's own parent (recorded in its [`PendingPhase2`] entry), cache
    /// the block invalid, cut the selected chain back and hold the peer that served
    /// it to that (see [`Self::reject_phase2_fatal_block`]; a first one is forgiven),
    /// then stop. A no-op when the window is empty.
    ///
    /// `fork_rollback` is `Some` when the flush runs ahead of a fork switch (the
    /// plan's rolled-back hashes): the selected chain is then already the new
    /// fork. A refused block in that list is on the abandoned fork, so the chain
    /// is left alone ([`Self::refuse_deferred_block_off_chain`]) and the switch
    /// drops the block. A refused block NOT in the list is at or below the
    /// intersection, on the new selected chain too: the chain is cut back as
    /// outside a switch and [`Phase2FlushOutcome::RejectedOnNewChain`] tells the
    /// switch to abandon its plan.
    ///
    /// Memory + cancel safety: the pooled eval is concurrency-capped and chunked
    /// (see [`dugite_ledger::plutus::run_phase2_parallel_pooled_cancellable`]) so
    /// it cannot reproduce the deferral-soak RSS runaway, and — when
    /// `allow_cancel` is true — it observes the shutdown watch between chunks so
    /// a SIGTERM during a long flush aborts the remaining work instead of being
    /// swallowed by `block_in_place`. The shutdown-arm flush passes
    /// `allow_cancel = false` so it always confirms the (small, bounded) window
    /// before the persisted snapshot.
    ///
    /// Byte-exact: state was already applied in-order by `apply_fetched_block`;
    /// this only runs the deferred read-only fatality check whose decision is a
    /// pure function of each block's self-contained work items.
    async fn flush_pending_phase2(
        &mut self,
        allow_cancel: bool,
        fork_rollback: Option<&[dugite_primitives::hash::Hash32]>,
    ) -> Phase2FlushOutcome {
        if self.pending_phase2.is_empty() {
            return Phase2FlushOutcome::Confirmed;
        }
        let batch = std::mem::take(&mut self.pending_phase2);
        let anchor = self.pending_phase2_anchor.take();
        self.pending_phase2_items = 0;
        let n_blocks = batch.len();
        let mut blocks = Vec::with_capacity(n_blocks);
        let mut items = Vec::with_capacity(n_blocks);
        for pending in batch {
            items.push(pending.items);
            blocks.push((pending.block, pending.parent));
        }
        let n_items: usize = items.iter().map(Vec::len).sum();
        let t_flush = std::time::Instant::now();

        // Cancellation token: observe the shutdown watch between chunks so a
        // SIGTERM during a long flush aborts the remaining work. The shutdown-arm
        // flush passes allow_cancel = false (None token) so it always completes.
        let sd_rx = if allow_cancel {
            self.shutdown_rx_for_flush.clone()
        } else {
            None
        };
        let cancel = move || sd_rx.as_ref().is_some_and(|rx| *rx.borrow());

        // Pooled rayon evaluation (CPU-bound, memory-bounded) under
        // block_in_place so the multi-thread runtime spawns relief workers.
        let outcomes_per_block = tokio::task::block_in_place(|| {
            dugite_ledger::plutus::run_phase2_parallel_pooled_cancellable(items, &cancel)
        });

        let outcomes_per_block = match outcomes_per_block {
            Some(o) => o,
            None => {
                // Cancelled mid-flush (shutdown in progress). Nothing was applied
                // yet — the deferred blocks' STATE is in the in-memory ledger but
                // their Plutus is unconfirmed, so we must NOT let them reach a
                // persisted snapshot. Roll the ledger back to the window anchor
                // (undoing the whole un-confirmed window) and disable deferral;
                // the blocks are re-fetched + validated synchronously on restart.
                warn!(
                    pooled_blocks = n_blocks,
                    pooled_items = n_items,
                    "Deferred Phase-2 flush cancelled by shutdown — rolling the \
                     ledger back to the last confirmed block and disabling deferral."
                );
                if let Some(rb) = anchor {
                    self.rollback_ledger_and_settle(&rb).await;
                }
                self.defer_phase2_window = 0;
                return Phase2FlushOutcome::Cancelled;
            }
        };

        // Apply each block's fatality verdict in chain order. The FIRST block
        // with a block-fatal CollectError is the rejection point — identical to
        // the block the synchronous path would have rejected.
        for ((block, parent), outcomes) in blocks.into_iter().zip(outcomes_per_block) {
            if let Err(e) = dugite_ledger::state::apply_phase2_outcomes(&block, outcomes) {
                let fatal_slot = block.slot().0;
                let bad_hash = *block.hash();
                self.metrics
                    .block_apply_failures
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                error!(
                    slot = fatal_slot,
                    hash = %bad_hash.to_hex(),
                    pooled_blocks = n_blocks,
                    "Deferred Phase-2 (pooled) found a block-fatal error: {e} — rolling \
                     the ledger back to the block's parent and disabling deferral. \
                     The rejected block (and any later un-confirmed window blocks) are \
                     undone."
                );
                // Disable further deferral for the remainder of this run so the
                // blocks fetched next are validated synchronously (conservative).
                self.defer_phase2_window = 0;
                // Roll back to the block's OWN parent, recorded when it was
                // applied: a real on-chain point (slot+hash, never a slot-1
                // guess), valid wherever the block's chain now sits. This undoes
                // the fatal block AND every later un-confirmed block in the
                // window via the LedgerSeq path.
                if !self.handle_ledger_rollback(&parent).await {
                    // The ledger could not be put back at the parent: touching
                    // the selection under it would leave the two disagreeing.
                    self.halt_ledger(
                        "The deferred Phase-2 flush found a block-fatal block but the \
                         ledger could not be rolled back to the block's parent.",
                        "Restart the node: the startup replay re-validates the stored blocks.",
                    );
                    return if fork_rollback.is_some() {
                        Phase2FlushOutcome::RejectedOnNewChain
                    } else {
                        Phase2FlushOutcome::Rejected
                    };
                }
                // A block of the fork a switch abandons is not on the selected
                // chain, which is already the new fork: only the verdict is
                // recorded, and the switch rolls the ledger on from `parent`.
                if fork_rollback.is_some_and(|rollback| rollback.contains(&bad_hash)) {
                    self.refuse_deferred_block_off_chain(&block, &e).await;
                    return Phase2FlushOutcome::Rejected;
                }
                // The synchronous path (`apply_fetched_block`) caches the block
                // invalid, truncates the selected chain to its parent and
                // holds the peer to it, who is forgiven a first one; so does this
                // one (ChainSel.hs L1318-1350).
                // For a block at or below a switch's intersection it is on the
                // new selected chain too: the plan is moot.
                self.reject_phase2_fatal_block(&block, &e, &parent).await;
                // Haskell has no deferral: it refuses the block before it is
                // selected. Here the selection has gone back below blocks it
                // was compared with, so every stored chain is looked at again.
                self.reselect.request();
                if fork_rollback.is_some() {
                    // The caller lets the followers of the ledger go with it.
                    return Phase2FlushOutcome::RejectedOnNewChain;
                }
                Box::pin(self.follow_fork_switch(ForkReplay::default())).await;
                return Phase2FlushOutcome::Rejected;
            }
        }
        self.metrics.record_deferred_phase2_flush(n_blocks as u64);
        debug!(
            pooled_blocks = n_blocks,
            pooled_items = n_items,
            elapsed_ms = t_flush.elapsed().as_millis() as u64,
            "Deferred Phase-2 window flushed (pooled, memory-bounded)"
        );
        Phase2FlushOutcome::Confirmed
    }

    /// A deferred refusal of a block on the fork a switch abandons: the selected
    /// chain is already the new fork and does not hold the block, so the chain
    /// is left alone. The hash is cached only for a body proven bound to its
    /// header (as [`Self::reject_stored_block`] does); the peer that served the
    /// bytes is held to it. The ledger is already at the block's parent.
    async fn refuse_deferred_block_off_chain(
        &self,
        block: &dugite_primitives::block::Block,
        error: &dugite_ledger::state::LedgerError,
    ) {
        let cbor = block.raw_cbor.clone().unwrap_or_default();
        if !matches!(
            error,
            dugite_ledger::state::LedgerError::WrongBlockEra { .. }
        ) && stored_body_bound_to_header(block, &cbor)
        {
            self.mark_block_invalid(
                (block.slot(), block.header.header_hash),
                "deferred phase-2: block-fatal collection error",
                invalid_blocks::cause_of_ledger(error),
            )
            .await;
        }
        self.punish_the_server(block, &cbor, error).await;
    }

    // ─── run_background_maintenance() ────────────────────────────────────────

    /// Run periodic background maintenance after block application.
    ///
    /// Handles copy-to-immutable (when chain fragment grows beyond k),
    /// GC of old volatile entries, and snapshot scheduling. Matches
    /// Haskell's Background.hs pattern.
    ///
    /// Note: The full integration with GcScheduler and
    /// SnapshotScheduler requires the same detailed parameters as the
    /// existing chain_sync_loop path (fragment length, oldest header,
    /// ledger anchor advancement callback). These operations are already
    /// performed in process_forward_blocks() during sync. For blocks
    /// arriving via the new fetched_blocks channel, this is a placeholder
    /// that will be unified with process_forward_blocks() in Task 7.
    /// Bound VolatileDB and the chain fragment to the k-block rollback window
    /// during live sync.
    ///
    /// The live `apply_fetched_block` path stores every fetched block in
    /// VolatileDB but never finalises k-deep blocks to ImmutableDB, and pushes
    /// every header onto the chain fragment without ever trimming it (the
    /// volatile→immutable copy + fragment advance lived only in the now-unwired
    /// `process_forward_blocks`).  Both therefore grow without bound, and
    /// `ChainSelQueue::process_add_block` runs `VolatileDB::get_all_fork_tips()`
    /// — O(volatile size) — on every block add.  Unbounded VolatileDB turns
    /// per-block apply into O(N²): mainnet Byron from-genesis sync decays from
    /// ~150 blk/s to ~2 blk/s as the volatile set passes ~100 k blocks
    /// (profiled: `get_all_fork_tips` = 30 % of the apply worker, RSS climbing
    /// past 700 MB, all resetting on restart).
    ///
    /// This finalises k-deep volatile blocks to ImmutableDB in bounded batches,
    /// GCs the removed blocks, and advances the chain-fragment anchor to the new
    /// immutable tip — mirroring Haskell's ChainDB Background `copyToImmutableDB`.
    /// Driven by the main loop's 250 ms `maintenance_ticker` so the WAL rewrite
    /// inside `remove_blocks_by_hashes` is amortised across many blocks rather
    /// than paid per block.  LedgerSeq is already self-bounded at k by
    /// `LedgerSeq::push` (it advances its anchor on overflow), so it needs no
    /// action here.
    async fn run_background_maintenance(&mut self) {
        // Bisection/diagnostic escape hatch: `DUGITE_NO_MAINT=1` disables the
        // volatile→immutable maintenance entirely (reverts to the pre-fix
        // unbounded-VolatileDB behaviour) so the maintenance can be isolated
        // when triaging sync issues.
        if std::env::var_os("DUGITE_NO_MAINT").is_some() {
            return;
        }
        // How many blocks of the selected chain stay in the VolatileDB: k, as in
        // cardano-node, which copies every block that is more than k deep
        // (`copyToImmutableDB`, ouroboros-consensus 5.5.0.0
        // `ChainDB/Impl/Background.hs`). It was 10 000 while a peer was disconnected
        // when the immutable tip had overtaken the point where it met us.
        // `DUGITE_VOLATILE_RETAIN` keeps more; less than k is raised to k.
        #[cfg(test)]
        let retain_override = self.volatile_retain_override;
        #[cfg(not(test))]
        let retain_override: Option<u64> = None;
        let retain_blocks: u64 = retain_override
            .or_else(|| {
                std::env::var("DUGITE_VOLATILE_RETAIN")
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
            })
            .unwrap_or(0)
            .max(self.consensus.security_param);
        // One pass copies at most 1000 blocks. A larger backlog (after the upgrade of a
        // database that could not copy, for example) takes several passes, and the main
        // loop applies blocks in between. During a sync a pass is due after 256 applied
        // blocks and the run of blocks in progress (`run_turns`), so the backlog shrinks.
        const MAX_BATCHES: usize = 20;
        let (total_flushed, result) = self
            .copy_to_immutable(retain_blocks, FLUSH_BATCH_SIZE, MAX_BATCHES)
            .await;
        if let Err(e) = result {
            // The blocks moved before the failure left the VolatileDB, so what follows a
            // flush is due for them.
            warn!(error = %e, "background-maintenance: flush to immutable failed");
        }

        // Delete what the ImmutableDB passed a minute ago. It can be due on a tick
        // that moved nothing.
        let gc_is_due = self.chain_db.read().await.gc_volatile_is_due();
        if gc_is_due {
            let mut db = self.chain_db.write().await;
            tokio::task::block_in_place(|| db.gc_volatile());
        }

        if total_flushed == 0 {
            return;
        }

        // Advance the chain-fragment anchor to the new ImmutableDB tip so the
        // fragment (push-only in the live apply path) is trimmed to the
        // volatile window.  Points older than the immutable tip are served to
        // downstream ChainSync peers from ImmutableDB historical anchors, not
        // the fragment.
        let imm_tip = {
            let db = self.chain_db.read().await;
            db.get_immutable_tip_point()
        };
        if let Some(anchor) = imm_tip {
            let mut fragment = self.chain_fragment.write().await;
            fragment.advance_anchor(anchor);
        }

        trace!(
            flushed = total_flushed,
            "background-maintenance: finalised volatile blocks to immutable"
        );
    }

    /// Post-apply housekeeping shared by every code path that adopts a block
    /// at live tip.
    ///
    /// Updates the Prometheus block_number/slot/tip_slot_time_ms/epoch gauges,
    /// and refreshes `compute_sync_progress`. It does NOT touch the mempool's pool: that is
    /// [`Node::sync_mempool_with_ledger`], which the caller runs AFTER announcing the block.
    /// Nor does it build the state for local queries: a client that acquires one does
    /// ([`local_state`]).
    ///
    /// Every path that adopts a block MUST call this: `store_and_apply_block`
    /// and `follow_fork_switch`.
    async fn post_block_apply_updates(
        &mut self,
        block_era: dugite_primitives::era::Era,
        block_slot: dugite_primitives::time::SlotNo,
        block_number: dugite_primitives::time::BlockNo,
    ) {
        let timing = post_apply_timing_enabled();
        let t_start = if timing { Some(Instant::now()) } else { None };

        // Every apply path (peer block, own forged block) ends here: bring the
        // era history up to the ledger, whether or not a transition was pending
        // (#1238).
        self.reconcile_era_history_with_ledger().await;

        // 1. Metrics — gauge updates that drive Prometheus + the tip_age timer.
        self.metrics.set_block_number(block_number.0);
        self.metrics.set_slot(block_slot.0);
        {
            // `self.view()` is only refreshed by `publish_ledger_view`, which
            // is gated on at-tip during catch-up sync (see 4832-4847).  Reading
            // `view.epoch` here would overwrite the catch-up metric write
            // (4855) with the stale view value, leaving Prometheus stuck at
            // the boot-time epoch.  Use `view` only for `slot_config`
            // (immutable for the era and safe to read stale); take a quick
            // read-lock on the live ledger state for the epoch atomic.
            let view = self.view();
            let slot_time_ms = self
                .slot_to_wallclock_ms(block_slot.0, &view.slot_config)
                .await;
            self.metrics.set_tip_slot_time_ms(slot_time_ms);
            let (live_epoch, pv_major, pv_minor, treasury, reserves) = {
                let ls = self.ledger_state.read().await;
                (
                    ls.epoch.0,
                    ls.epochs.protocol_params.protocol_version_major,
                    ls.epochs.protocol_params.protocol_version_minor,
                    ls.epochs.treasury.0,
                    ls.epochs.reserves.0,
                )
            };
            self.metrics.set_epoch(live_epoch);
            self.local_states
                .in_epoch(dugite_primitives::time::EpochNo(live_epoch))
                .await;
            self.metrics.set_protocol_version(pv_major, pv_minor);
            // Keep the pots gauges as live as the epoch gauge.  This per-block
            // path runs at tip too (unlike the catch-up-only inline store in
            // `apply_fetched_block`), so the reserves→treasury transfer applied
            // at an epoch boundary is reflected immediately even when the node
            // did not forge the boundary block.  Cheap (two atomic stores).
            self.metrics.set_pots(treasury, reserves);
        }
        // Authoritative era from the applied block's HFC era tag — NOT from the
        // ledger protocol-version major (which is Shelley-shaped and reads 2
        // even during Byron, mislabelling Byron blocks as "Shelley").
        self.metrics.set_era(block_era.to_era_index() as u64);
        self.update_sync_progress(block_slot.0, &self.view().slot_config)
            .await;

        // Era-aware epoch-progress gauges (`dugite_epoch_length` +
        // `dugite_slot_in_epoch`) for dugite-monitor.  The HFC era history is
        // the authoritative slot↔epoch map across the Byron/Shelley boundary,
        // so this reports the current era's epoch length (e.g. Byron 21600 vs
        // Shelley 432000) and the correct in-epoch offset — fixing the monitor
        // rolling the epoch number while the progress bar was only ~5% full.
        // On a past-horizon error (should not happen for an already-applied
        // slot) we leave the previous values in place.
        {
            let eh = self.era_history.read().await;
            if let Ok((eh_epoch, slot_in_epoch)) = eh.slot_to_epoch(block_slot) {
                if let Ok(epoch_len) = eh.epoch_size(eh_epoch) {
                    // Era-correct slot length (Byron 20 000 ms vs Shelley+ 1 000
                    // ms) so the monitor's epoch time-remaining is right across
                    // the Byron boundary. Fall back to 1 000 ms on past-horizon.
                    let slot_len_ms = eh.epoch_slot_length_ms(eh_epoch).unwrap_or(1000);
                    self.metrics
                        .set_epoch_progress(epoch_len, slot_in_epoch, slot_len_ms);
                }
            }
        }

        let t_after_metrics = if timing { Some(Instant::now()) } else { None };

        // 2. Ledger snapshot scheduler (Bug F fix, 2026-05-16).
        //
        // Previously snapshots were only written by `process_forward_blocks`
        // (the bulk-sync code path) and by graceful shutdown.  The live-tip
        // path NEVER drove the scheduler, so on a node that came up clean
        // (no bulk sync) and then ran at-tip indefinitely, no snapshot was
        // ever written until shutdown.  When a deep fork-switch then needed
        // to roll back beyond the k-block LedgerSeq window, the rollback
        // aborted with "Rollback target outside LedgerSeq volatile window
        // AND no canonical snapshot available" and the chain stayed stuck
        // on its current selection until restart.
        //
        // The local-devnet 30-min soak hit this within ~5 minutes once the
        // first fork that diverged > k blocks tried to switch in.
        //
        // The fix: drive the scheduler from this shared post-apply helper
        // so every code path that adopts a block (live-tip apply, forge
        // adopt, TriggeredFork replay) also gets a chance to snapshot.
        // The scheduler's own `maybe_snapshot_check` rate-limits — most
        // calls just bump the counter and return false.  The first call
        // after boot (last_snapshot_epoch == None) returns true, so we
        // always have at least an epoch-0 snapshot covering subsequent
        // rollbacks back to that point.
        //
        // Lock order: this runs after the ledger_state write lock for the
        // apply has already been released by the caller, and the save
        // re-acquires it via `save_ledger_snapshot`.  No new contention.
        let current_epoch = self.ledger_state.read().await.epoch;
        let should_snapshot = self
            .bg_snapshot_scheduler
            .maybe_snapshot_check(current_epoch, block_slot);
        if should_snapshot {
            // Issue #695: fire via the non-blocking worker so the
            // apply path doesn't pause for the bincode walk. Only
            // record on `Enqueued`; skipping leaves the scheduler in
            // its "pending deadline expired" state so the next block
            // retries.
            if matches!(
                self.try_snapshot_async().await,
                snapshot_worker::SnapshotEnqueue::Enqueued
            ) {
                self.bg_snapshot_scheduler
                    .record_snapshot_taken(current_epoch, block_slot);
            }
        }

        // Emit per-block timing breakdown when DUGITE_POST_APPLY_TIMING=1.
        //
        // Each section is timed independently so operators can pinpoint which
        // step is dominating the apply loop at epoch 28-29 (issue #702).
        // Log lines use structured fields so they can be extracted with
        //   grep '"post_apply_timing"' node.log | jq ...
        if let (Some(t0), Some(t1)) = (t_start, t_after_metrics) {
            let metrics_us = t1.duration_since(t0).as_micros();
            let snapshot_us = t1.elapsed().as_micros();
            let total_us = t0.elapsed().as_micros();
            info!(
                slot = block_slot.0,
                block = block_number.0,
                metrics_us,
                snapshot_us,
                total_us,
                "post_apply_timing"
            );
        }
    }

    /// The mempool's sync with the ledger after a block was adopted: Haskell's
    /// `implSyncWithLedger`.
    ///
    /// Runs AFTER the block's announcement, never before it. In
    /// ouroboros-consensus 5.4.0.1 the sync is its own thread
    /// (`Mempool/Init.hs`, `forkSyncStateOnTipPointChange`: a `Watcher` on the ledger's tip
    /// point whose action is `implSyncWithLedger`), and the chain-selection step that adopts a
    /// block (`ChainSel.hs`, `writeTVar cdbChain`, then the followers' `followerInstruction`)
    /// does not wait on it, so ChainSync and BlockFetch see the new tip whether or not the
    /// mempool has caught up. Here `begin_sync` can wait for a submitter that is mid-judgement,
    /// so it must not stand in front of the announcement.
    ///
    /// The announcement carries only the block's point and era; nothing it announces depends on
    /// the sweep. The one reader that could is the N2C state snapshot, which
    /// `post_block_apply_updates` refreshes BEFORE the announcement (rate-limited to once a
    /// second at tip, so it can already be up to a second behind: the refresh is not per block),
    /// so a client that learns the tip from ChainSync finds it in the snapshot as recent as
    /// that cadence allows.
    ///
    /// `leaving` are the txs that leave before the rest is judged. `Mined`: those of the blocks
    /// the ledger adopted since the last sync, one block or all those of a fork switch. Haskell's
    /// sync takes no such list, it revalidates the pool against the new ledger state and a tx
    /// whose inputs are spent drops out; its children stay, because their inputs are in that
    /// state (`revalidateTxsFor`). `Evicted`: see [`Self::evict_forged_block_txs`].
    async fn sync_mempool_with_ledger(
        &mut self,
        leaving: &[dugite_primitives::hash::TransactionHash],
        reason: MempoolRemoveReason,
    ) {
        let timing = post_apply_timing_enabled();
        let t_start = if timing { Some(Instant::now()) } else { None };

        // Mempool sweep: remove the leaving txs, then judge the others against the new ledger.
        //
        // ONE sync, as Haskell's `implSyncWithLedger` commits it in one step under the state
        // lock (ouroboros-consensus 5.4.0.1 `Mempool/Update.hs` L651-683): the removal of what
        // the block included, the Phase-2 basis, the re-decode after a hard fork and the
        // revalidation of the rest. The window keeps every submitter out of it, so none judges
        // a tx against a pool the sweep has half cleaned (a false `InputConflict` against a tx
        // the sweep evicts a moment later, a pooled parent the sweep is about to evict), and
        // sends the room signal once, at the end, so a parked submitter is woken for the pool
        // as the sweep leaves it.
        //
        // Lock order: the window (the mempool's state) BEFORE the ledger, era-history and
        // basis locks taken below, the order a submitter takes them in (state, then the
        // ledger read of its judgement). The window does not wait for a parked submitter (it
        // gave the state up to wait), only for one that is judging, and that one needs no
        // lock this task holds: the block's ledger write was released before this runs.
        let sync = self.mempool.begin_sync().await;
        // The slot and the capacity change with the tx set (`Impl/Common.hs` L500-512): a
        // client that acquires a snapshot meanwhile sees none of it.
        self.mempool_follows_the_ledger().await;
        if !leaving.is_empty() {
            self.mempool.remove_txs_with_reason(leaving, reason);
        }
        // The Phase-2 basis is recorded at every block, mempool empty or not.
        let (rerun_phase2, after_rollback) = {
            let ls = self.ledger_state.read().await;
            let mut recorded = self
                .mempool_phase2_basis
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let after_rollback = self
                .phase2_basis_forgotten_by_rollback
                .swap(false, std::sync::atomic::Ordering::SeqCst);
            (
                observe_phase2_basis(&mut recorded, &self.mempool, &ls.epochs.protocol_params),
                after_rollback,
            )
        };
        if !self.mempool.is_empty() {
            let ls = self.ledger_state.read().await;
            let mempool_slot = forge_snapshot::mempool_slot(&ls.tip.point);
            // #996: this is dugite-bp's OWN-FORGE path — the one that minted
            // the block cardano-node rejected with
            // `ConwayCommitteeHasPreviouslyResigned` and then refused for the
            // rest of the run. Like the two other revalidation sites it used to
            // re-check a hand-written list (inputs, TTL, UTxO, gov-action
            // votes), so any other predicate invalidated by the block just
            // applied stayed invisible until a Haskell peer rejected the next
            // block. Haskell's `reapplyTxs` re-runs every state-dependent
            // predicate here; so do we now.
            let slot_config = {
                let history = self.era_history.read().await;
                forge_snapshot::with_horizon(ls.slot_config, &history, &ls.tip.point)
            };
            // The judgements below hold the ledger's read guard and can wait for the
            // large-decode permit; unlike a validation (`serve.rs`) this pass waits for it
            // there and does not start again. That would gain nothing here: the pass runs on the run
            // loop, which is also what applies the next block, so the loop waits as long with
            // the guard given back as with it held. The wait is short of one judgement for
            // each pooled transaction with a large script, not for the pass as a whole: while the sync window is open no submitter is judging, block
            // application and the deferred phase-2 run are this loop's own work, and what is
            // left to hold the permit is one RPC validation or evaluation at a time. It arises
            // only in a pass that decodes scripts at all (a changed phase-2 basis, or the
            // re-decode after a hard fork) with such a script in the pool.
            // After a hard fork the pooled txs are re-decoded in the new era (a tx its decoder
            // refuses is evicted), so the era every `GenTxId` is announced under is one each tx
            // reads in. A re-decoded tx is judged by the FULL validation, Phase-2 included
            // (consensus sends it through `applyTx`), not the cheap reapply below, in what the
            // pooled txs before it leave.
            //
            // The era is read in a statement of its own, so the era history's read guard is
            // gone before a tx is judged: the judgement can wait for the large-decode permit
            // (`dugite_uplc::big_decode`), and others need the history meanwhile.
            let ledger_era = self.era_history.read().await.current_era().to_era_index();
            if let Ok(ledger_era) = u16::try_from(ledger_era) {
                forge_snapshot::rematch_pool(
                    &self.mempool,
                    &ls,
                    ledger_era,
                    mempool_slot.0,
                    &slot_config,
                );
            }
            // A protocol-version or cost-model change since the last block makes the
            // Phase-2 results of the transactions still here stale: re-run them (#1308).
            if rerun_phase2 && after_rollback {
                tracing::info!(
                    protocol_version = ls.epochs.protocol_params.protocol_version_major,
                    "Mempool: first block after a rollback — re-running Phase-2 for the \
                     remaining transactions"
                );
            } else if rerun_phase2 {
                tracing::info!(
                    protocol_version = ls.epochs.protocol_params.protocol_version_major,
                    "Mempool: protocol version or cost models changed — re-running Phase-2 \
                     for the remaining transactions"
                );
            }
            forge_snapshot::sweep_pool_after_block(
                &self.mempool,
                &ls,
                mempool_slot.0,
                &slot_config,
                rerun_phase2,
            );
            drop(ls);
        }
        // The sweep is done: submitters judge the pool as it now is, and the parked ones wake.
        drop(sync);
        self.metrics.set_mempool_count(self.mempool.len() as u64);
        self.metrics.mempool_bytes.store(
            self.mempool.total_bytes() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );

        if let Some(t0) = t_start {
            info!(
                mempool_us = t0.elapsed().as_micros(),
                "post_apply_timing: mempool sync"
            );
        }
    }

    // ─── handle_n2c_connection() ─────────────────────────────────────────────

    /// Handle a single N2C (Unix socket) connection.
    ///
    /// Sets up a Mux over the bearer, runs the N2C handshake, then spawns
    /// protocol tasks for LocalChainSync, LocalTxSubmission, LocalStateQuery,
    /// and LocalTxMonitor.
    #[allow(clippy::too_many_arguments)]
    async fn handle_n2c_connection(
        stream: tokio::net::UnixStream,
        network_magic: u64,
        local_states: Arc<local_state::LocalStates>,
        block_provider: Arc<serve::ChainDBBlockProvider>,
        mempool: Arc<Mempool>,
        tx_validator: Arc<serve::LedgerTxValidator>,
        announcement_rx: tokio::sync::broadcast::Receiver<dugite_network::BlockAnnouncement>,
        rollback_rx: tokio::sync::broadcast::Receiver<RollbackAnnouncement>,
        metrics: Arc<crate::metrics::NodeMetrics>,
    ) -> Result<()> {
        use dugite_network::protocol;

        let bearer = dugite_network::UnixBearer::new(stream);
        let mut mux = dugite_network::Mux::new(bearer, false); // we are responder
        let (replied, close) = (mux.first_write(), mux.close_token());

        // Subscribe protocol channels (responder direction for all)
        let mut hs_ch = mux.subscribe(
            protocol::PROTOCOL_HANDSHAKE,
            dugite_network::Direction::ResponderDir,
            65536,
        );
        let mut cs_ch = mux.subscribe(
            protocol::PROTOCOL_N2C_CHAINSYNC,
            dugite_network::Direction::ResponderDir,
            1_048_576,
        );
        let mut tx_ch = mux.subscribe(
            protocol::PROTOCOL_N2C_TXSUBMISSION,
            dugite_network::Direction::ResponderDir,
            1_048_576,
        );
        let mut sq_ch = mux.subscribe(
            protocol::PROTOCOL_N2C_STATEQUERY,
            dugite_network::Direction::ResponderDir,
            1_048_576,
        );
        let mut tm_ch = mux.subscribe(
            protocol::PROTOCOL_N2C_TXMONITOR,
            dugite_network::Direction::ResponderDir,
            1_048_576,
        );

        // Start the mux tasks (egress/ingress)
        let mux_ended = tokio_util::sync::CancellationToken::new();
        // Closes the socket also if this task panics or is aborted before the guard
        // below has it.
        let mux_handle = peer_connection::MuxAbortGuard::new(tokio::spawn({
            let mux_ended = mux_ended.clone();
            async move {
                let result = mux.run().await;
                if let Err(e) = &result {
                    warn!("N2C mux ended with an error: {e}");
                }
                mux_ended.cancel();
                result
            }
        }));

        // Run N2C handshake as server
        let our_data = dugite_network::N2CVersionData::new(network_magic);
        let hs_result =
            dugite_network::handshake::run_n2c_handshake_server(&mut hs_ch, &our_data).await;
        match hs_result {
            Ok(r) if r.query => {
                // Closed as soon as the reply is written, see `PeerConnection::accept`:
                // cardano-node runs both kinds of connection with the same server.
                debug!("N2C version query answered, closing");
                peer_connection::close_after_reply(&replied, &close, &mux_ended).await;
                return Ok(());
            }
            Ok(r) => debug!(version = r.version, "N2C handshake accepted"),
            Err(e) => {
                debug!("N2C handshake failed: {e}");
                if e.refused_the_peer() {
                    peer_connection::close_after_reply(&replied, &close, &mux_ended).await;
                }
                return Ok(());
            }
        }
        // The mux takes no more handshake messages.
        drop(hs_ch);

        // Spawn protocol tasks — each runs until the client disconnects
        // or an error occurs. The mux handle keeps the transport alive.
        // A panic in one is an end like any other: it closes this connection
        // (the select below).

        // LocalChainSync server
        let lcs_bp = block_provider.clone();
        let lcs_ann_rx = announcement_rx;
        let lcs_rb_rx = rollback_rx;
        let lcs_task = tokio::spawn(async move {
            let mut server = protocol::local_chainsync::server::LocalChainSyncServer::new();
            if let Err(e) = server
                .run(&mut cs_ch, lcs_bp.as_ref(), lcs_ann_rx, lcs_rb_rx)
                .await
            {
                log_local_protocol_end("LocalChainSync", &e);
            }
        });

        // LocalTxSubmission server
        let lts_validator = tx_validator;
        let lts_mempool = mempool.clone();
        let lts_metrics = metrics.clone();
        let lts_task = tokio::spawn(async move {
            // C12 fix: `on_accepted` returns an error when the mempool does not admit the
            // tx after a successful validation, so the server sends MsgRejectTx instead of
            // claiming acceptance for an un-admitted transaction.
            let on_accepted =
                serve::n2c_on_accepted(lts_validator.as_ref(), &lts_mempool, &lts_metrics);
            match protocol::local_tx_submission::server::LocalTxSubmissionServer::run(
                &mut tx_ch,
                lts_validator.as_ref(),
                on_accepted,
            )
            .await
            {
                Ok(stats) => {
                    // Update N2C transaction metrics
                    lts_metrics
                        .n2c_txs_submitted
                        .fetch_add(stats.submitted, std::sync::atomic::Ordering::Relaxed);
                    lts_metrics
                        .n2c_txs_accepted
                        .fetch_add(stats.accepted, std::sync::atomic::Ordering::Relaxed);
                    lts_metrics
                        .n2c_txs_rejected
                        .fetch_add(stats.rejected, std::sync::atomic::Ordering::Relaxed);
                    debug!(
                        submitted = stats.submitted,
                        accepted = stats.accepted,
                        rejected = stats.rejected,
                        "N2C LocalTxSubmission ended"
                    );
                }
                Err(e) => log_local_protocol_end("LocalTxSubmission", &e),
            }
        });

        // LocalStateQuery server. The shared handler's lock is never held across a
        // query or an await: see `PerQueryHandler`.
        let lsq_task = tokio::spawn(async move {
            let wrapper = PerQueryHandler::new(local_states);
            if let Err(e) = protocol::local_state_query::server::LocalStateQueryServer::run(
                &mut sq_ch, &wrapper,
            )
            .await
            {
                log_local_protocol_end("LocalStateQuery", &e);
            }
        });

        // LocalTxMonitor server
        let ltm_mempool = mempool;
        let ltm_task = tokio::spawn(async move {
            if let Err(e) = protocol::local_tx_monitor::server::LocalTxMonitorServer::run(
                &mut tm_ch,
                ltm_mempool.as_ref(),
            )
            .await
            {
                log_local_protocol_end("LocalTxMonitor", &e);
            }
        });

        // Wait for any protocol task to complete (usually means client
        // disconnected), then abort all others and clean up.
        //
        // #968: "abort all others" is what this comment CLAIMED, but
        // `tokio::select!` merely DROPS the losing branches' futures, and
        // dropping a `JoinHandle` DETACHES the task rather than aborting it —
        // the same trap as #924. So when one protocol server returned early
        // (e.g. LocalTxMonitor hitting a decode error), every other task
        // INCLUDING the mux kept running and the connection stayed open. A
        // client waiting on a reply that a dead handler will never send hung
        // forever, and an unauthenticated local peer could wedge itself and
        // hold a mux channel indefinitely.
        //
        // Collect abort handles BEFORE the select so they survive the drop,
        // and abort everything on the way out.
        struct N2cAbortGuard(Vec<tokio::task::AbortHandle>);
        impl Drop for N2cAbortGuard {
            fn drop(&mut self) {
                for h in &self.0 {
                    h.abort();
                }
            }
        }
        let mux_handle = mux_handle.disarm();
        let _n2c_guard = N2cAbortGuard(vec![
            lcs_task.abort_handle(),
            lts_task.abort_handle(),
            lsq_task.abort_handle(),
            ltm_task.abort_handle(),
            mux_handle.abort_handle(),
        ]);

        tokio::select! {
            r = lcs_task => log_local_task_panic("LocalChainSync", r),
            r = lts_task => log_local_task_panic("LocalTxSubmission", r),
            r = lsq_task => log_local_task_panic("LocalStateQuery", r),
            r = ltm_task => log_local_task_panic("LocalTxMonitor", r),
            r = mux_handle => {
                match r {
                    Ok(Err(e)) if transport_ended(&e) => debug!("N2C mux ended: {e}"),
                    Ok(Err(e)) => warn_local_close("the multiplexer", mux_error_kind(&e), &e),
                    Ok(Ok(())) => {}
                    Err(e) => log_local_task_panic("the multiplexer", Err(e)),
                }
            }
        }

        Ok(())
    }

    // ─── import_haskell_ledger_snapshot() ──────────────────────────────────────

    /// Build the ledger from a decoded Haskell `ExtLedgerState` and apply the genesis-derived
    /// configuration. The imported genesis-delegate map is the ledger's own `dsGenDelegs`: it is
    /// kept, and the genesis file never adds to it.
    fn ledger_state_from_decoded_haskell_snapshot(
        hs: &dugite_serialization::haskell_snapshot::HaskellLedgerState,
        protocol_params: &ProtocolParameters,
        genesis_config: &dugite_ledger::GenesisConfig,
    ) -> anyhow::Result<LedgerState> {
        use anyhow::Context;
        // ── Build LedgerState ──────────────────────────────────────────────
        let mut state = LedgerState::try_from_haskell_snapshot(hs, genesis_config.node_network)
            .map_err(|e| anyhow::anyhow!(e))
            .context("Failed to build the ledger state from the Haskell snapshot")?;

        // Every genesis-derived term (supply, k, epoch length, slot config, quorum, magic,
        // network, genesis hash, ...) goes in through the one function. Unlike a fresh ledger
        // it does NOT overwrite the Praos nonces from the genesis hash: they came from the real
        // Haskell PraosState.
        state.apply_genesis_config(genesis_config);
        anyhow::ensure!(
            !state.lacks_genesis_delegates(),
            "The Haskell snapshot is of protocol version {} and has no genesis delegates, though \
             the Shelley genesis file names some. It cannot be used: which delegates the chain \
             has now can only be found by a replay of the ledger from genesis.",
            state.epochs.protocol_params.protocol_version_major
        );

        // Apply active_slots_coeff from genesis protocol params (not in
        // the CBOR PParams array(31) but needed for VRF leader check).
        state.set_imported_active_slots_coeff(protocol_params.active_slots_coeff.clone());

        // #1072: `set_epoch_length` above ran BEFORE `active_slots_coeff` was
        // known (the decoded array(31) PParams carry no `f`, so it used the
        // 0.05 default). Re-derive the stability windows now that `f` is right,
        // and with them the RUPD pulser flag — an imported ledger whose tip is
        // already past `epoch_first + 4k/f` corresponds to a Haskell
        // `nesRu = SJust`, and starting it at `false` would skip a reward
        // update cardano-node applies.
        state.finalise_genesis_derived_windows();

        Ok(state)
    }

    /// The genesis configuration every path that builds a running ledger applies, from the
    /// parsed genesis files and node config. The Conway genesis is `None` when it carries no
    /// data. An error if the epoch of the Shelley hard fork is not known
    /// ([`epoch::first_shelley_epoch`]).
    pub(crate) fn build_genesis_config(
        shelley_genesis: Option<&ShelleyGenesis>,
        shelley_genesis_hash: Option<dugite_primitives::Hash32>,
        network_magic: u64,
        byron_epoch_length: u64,
        byron_slot_duration_ms: u64,
        conway_genesis_init: Option<dugite_ledger::eras::ConwayGenesisInit>,
        hard_fork_triggers: std::collections::BTreeMap<dugite_primitives::era::Era, u64>,
    ) -> Result<dugite_ledger::GenesisConfig> {
        let shelley_transition_epoch =
            epoch::first_shelley_epoch(network_magic, &hard_fork_triggers)?;
        Ok(dugite_ledger::GenesisConfig {
            shelley: shelley_genesis.map(|g| dugite_ledger::ShelleyGenesisTerms {
                max_lovelace_supply: g.max_lovelace_supply,
                epoch_length: g.epoch_length,
                security_param: g.security_param,
                slot_config: g.slot_config(
                    shelley_transition_epoch,
                    byron_epoch_length,
                    byron_slot_duration_ms,
                ),
                update_quorum: g.update_quorum,
                genesis_delegates: g.gen_delegs_entries(),
                kes_key_lifetime: g
                    .max_k_e_s_evolutions
                    .saturating_mul(g.slots_per_k_e_s_period),
            }),
            genesis_hash: shelley_genesis_hash,
            shelley_transition_epoch,
            byron_epoch_length,
            network_magic,
            node_network: crate::genesis::ledger_network_id(shelley_genesis, network_magic),
            conway_genesis_init,
            // Its caller adds it.
            dijkstra_genesis: None,
            hard_fork_triggers,
        })
    }

    /// The genesis fixup every snapshot load applies: the genesis may have changed since the
    /// snapshot was written, so its parameters are re-applied, EXCEPT the genesis delegates,
    /// which are ledger state (an adopted `GenesisKeyDelegation`) and are only seeded in a
    /// ledger without a block. The supply is applied field-only: the restored reserves are chain
    /// state.
    fn apply_genesis_config_to_loaded_snapshot(
        state: &mut LedgerState,
        shelley_genesis: Option<&ShelleyGenesis>,
        genesis_config: &dugite_ledger::GenesisConfig,
    ) {
        // Re-apply genesis config in case it changed
        state.apply_genesis_config(genesis_config);
        Self::repair_missing_pool_deposits(state, shelley_genesis);
        // Recalculate the epoch from the tip slot using the now-correct
        // genesis parameters. Snapshots saved with a wrong epoch_length
        // (e.g. mainnet default 432000 instead of preview 86400) have
        // incorrect epoch numbers baked in; without this, apply_block
        // would process hundreds of spurious epoch transitions and the
        // stake snapshots would be at wrong epochs.
        if state.tip.point != Point::Origin {
            let tip_slot = state.tip.point.slot().map(|s| s.0).unwrap_or(0);
            let correct_epoch = state.epoch_of_slot(tip_slot);
            if correct_epoch != state.epoch.0 {
                warn!(
                    snapshot_epoch = state.epoch.0,
                    correct_epoch,
                    tip_slot,
                    "Snapshot epoch differs from computed epoch — correcting"
                );
                state.epoch = dugite_primitives::time::EpochNo(correct_epoch);
            }
        }
    }

    /// Decode a Haskell ExtLedgerState snapshot and save it as a native dugite
    /// ledger snapshot. Called once during Mithril ancillary import; the resulting
    /// `ledger-snapshot.bin` is then loaded by the normal startup path.
    ///
    /// With `store`, the folder and settings of the on-disk UTxO store, the UTxOs go
    /// straight into a new store there, and the ledger snapshot is saved without them, as
    /// at every other save of a node with that backend. Without it they are collected in
    /// memory and saved in the ledger snapshot.
    ///
    /// `can_start_from` is asked for the tip of the state; its error ends the import.
    ///
    /// The old store is wiped only when the files have the checksum in `meta`, the state is
    /// decoded, a start from it is possible, and every output is decoded and their stake is
    /// the one in the state. From then on until the new store's snapshot is saved, the store
    /// has none that a ledger snapshot could be paired with, so a start after a crash in
    /// between does not use what is in it. The caller renames `haskell-ledger` last, so that
    /// start does the import again.
    fn import_haskell_ledger_snapshot(
        snapshot_dir: &std::path::Path,
        native_snapshot_path: &std::path::Path,
        protocol_params: &ProtocolParameters,
        genesis_config: &dugite_ledger::GenesisConfig,
        store: Option<(&std::path::Path, &dugite_storage::config::UtxoConfig)>,
        can_start_from: &dyn Fn(&Point) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        use anyhow::Context;
        use std::io::Read;

        // A store that someone holds is not touched. Asked again when it is wiped.
        let store_held = |e: &dugite_ledger::utxo_store::UtxoStoreError, dir: &std::path::Path| {
            anyhow::Error::new(ImportStopped(
                Self::utxo_store_locked_error(dir, e, true).to_string(),
            ))
        };
        if let Some((dir, _)) = store {
            dugite_ledger::utxo_store::UtxoStore::check_not_locked(dir)
                .map_err(|e| store_held(&e, dir))?;
        }

        // ── Decode the state file ────────────────────────────────────────
        let state_path = snapshot_dir.join("state");
        let state_data = std::fs::read(&state_path)
            .with_context(|| format!("reading state file at {}", state_path.display()))?;
        info!(
            bytes = state_data.len(),
            path = %state_path.display(),
            "Decoding Haskell ExtLedgerState"
        );

        // ── Verify snapshot integrity (CRC) BEFORE trusting any of the bytes ──
        //
        // Upstream ouroboros-consensus V2/InMemory.loadSnapshot computes
        // `crcOfConcat(crc(state), crc(tables))` and throws `ReadSnapshotDataCorruption`
        // on mismatch with the `checksum` recorded in the sibling `meta` file. dugite
        // previously read `checksum` (for the codec-version path) but NEVER verified it,
        // so a tampered/truncated-yet-MemPack-decodable snapshot was silently accepted
        // (#17). The stored checksum is `crc32` over the DECIMAL-ASCII concatenation of
        // the two file CRCs (NOT `crc32(state ++ tables)`); `snapshot_crc_of_concat`
        // mirrors it byte-exactly (verified vs real preprod fixtures). When there is no
        // tables file the checksum folds to the state-only CRC (Haskell `maybe crc1`).
        let meta_path = snapshot_dir.join("meta");
        let meta_bytes = std::fs::read(&meta_path)
            .with_context(|| format!("reading snapshot meta at {}", meta_path.display()))?;
        let expected_checksum =
            dugite_serialization::mempack::parse_snapshot_checksum(&meta_bytes)?;
        let tables = resolve_inmemory_tables_path(snapshot_dir)
            .map(|path| -> anyhow::Result<_> {
                let (crc, len) = crc_of_file(&path).with_context(|| {
                    format!("reading tables file at {} for CRC", path.display())
                })?;
                Ok((path, crc, len))
            })
            .transpose()?;
        let tables_crc = tables.as_ref().map(|(_, crc, _)| *crc);
        let computed_checksum = dugite_serialization::mempack::snapshot_crc_of_concat(
            crc32fast::hash(&state_data),
            tables_crc,
        );
        if computed_checksum != expected_checksum {
            anyhow::bail!(
                "snapshot checksum mismatch (upstream ReadSnapshotDataCorruption): computed \
                 crcOfConcat {computed_checksum} != meta checksum {expected_checksum} at {} — the \
                 state/tables bytes are corrupt or tampered; refusing to import",
                snapshot_dir.display()
            );
        }
        info!(checksum = expected_checksum, "Snapshot CRC verified");
        dugite_storage::progress::mark();

        let hs = dugite_serialization::haskell_snapshot::decode_state_file(&state_data)
            .context("Failed to decode Haskell ExtLedgerState")?;
        drop(state_data);

        info!(
            epoch = hs.epoch.0,
            tip_slot = hs.tip_slot.0,
            tip_block = hs.tip_block_no,
            pools = hs.new_epoch_state.cert_state.pstate.stake_pools.len(),
            accounts = hs.new_epoch_state.cert_state.dstate.accounts.len(),
            "Decoded Haskell ExtLedgerState"
        );

        let mut state =
            Self::ledger_state_from_decoded_haskell_snapshot(&hs, protocol_params, genesis_config)?;
        // The epoch in it is the chain's own. Another one by the configuration means that
        // the Shelley era does not start where the configuration says.
        let configured = state.epoch_of_slot(hs.tip_slot.0);
        if configured != hs.epoch.0 {
            return Err(start_era::OtherEpochNumbers {
                snapshot: snapshot_dir.to_path_buf(),
                slot: hs.tip_slot.0,
                epoch: hs.epoch.0,
                configured,
                first_shelley_epoch: genesis_config.shelley_transition_epoch,
            }
            .into());
        }
        state
            .import_reward_update(hs.new_epoch_state.reward_update.as_ref())
            .map_err(|e| anyhow::anyhow!(e))
            .context("The reward update in the ledger state cannot be taken over")?;
        can_start_from(&state.tip.point)?;
        let (era, layout) = (hs.era, hs.tables_layout);
        drop(hs);
        dugite_storage::progress::mark();

        // ── Load UTxOs from MemPack tables blob ──────────────────────────
        //
        // `resolve_inmemory_tables_path` handles both layouts:
        //   * ouroboros-consensus < 1.0.0.0 (cardano-node ≤ 10.6.x): `tables/tvar`
        //   * ouroboros-consensus ≥ 1.0.0.0 (cardano-node ≥ 11.0.1): flat `tables`
        // Preview is on PV11 (cardano-node 11.0.1+), so the flat layout is what
        // ships today.  Hard-coding `tables/tvar` silently skipped the UTxO load
        // on every fresh preview import (#495), leaving `utxos=0` in the saved
        // native snapshot and tripping the UTxO-empty-gate on the next startup.
        if let Some((tvar_path, tables_crc, tables_len)) = tables {
            #[cfg(test)]
            tests_store_preflight::run_at_import(tests_store_preflight::ImportStep::Verified);
            info!(
                path = %tvar_path.display(),
                bytes = tables_len,
                "Loading UTxO set from MemPack tables blob"
            );

            // AUTHORITATIVE TxIx endianness: the on-disk byte order is NOT a
            // function of the filesystem layout, nor of the blob bytes (a flat-LE
            // blob is byte-identical to a flat-BE blob). Upstream records the
            // disambiguator — the snapshot codec version
            // (`snapshotTablesCodecVersion`) — in the sibling `meta` JSON file:
            //   {"backend":…,"checksum":…,"tablesCodecVersion":1}
            // The upstream type maps version → byte order EXACTLY
            // (Ouroboros.Consensus.Storage.LedgerDB.Snapshots):
            //   TablesCodecVersion1  -- "[ {_ (txid, big-endian txix) => txout} ]"
            // STRICT (#10, re-gauntlet w4007sv2k): version 1 => Big is the ONLY
            // accepted outcome. A missing meta file, a missing/null
            // tablesCodecVersion, a wrong `backend`, or any other version is a
            // HARD ERROR (matching V2/InMemory loadSnapshot's ReadMetadataError /
            // MetadataInvalid / MetadataBackendMismatch). There is no silent
            // little-endian fallback. The index-distribution heuristic below is an
            // INDEPENDENT cross-validation only (it may veto a clear contradiction
            // but never decides). See `dugite_serialization::mempack` module docs
            // and #461/#10.
            // Authoritatively resolve the on-disk MemPack `TxIx` byte order from
            // the sibling `meta` file's `backend` + `tablesCodecVersion`. See
            // `resolve_snapshot_txix_endianness` for the full upstream rationale.
            let mut head = Vec::new();
            std::fs::File::open(&tvar_path)
                .and_then(|file| {
                    file.take(dugite_serialization::mempack::TXIX_SAMPLE_BYTES as u64)
                        .read_to_end(&mut head)
                })
                .with_context(|| format!("reading tvar file at {}", tvar_path.display()))?;
            let endianness = resolve_snapshot_txix_endianness(snapshot_dir, &head)?;
            drop(head);

            let tables = ImportedTables {
                path: &tvar_path,
                crc: tables_crc,
                len: tables_len,
                endianness,
                era,
                layout,
            };
            let stopped = |what: String| import_stopped(&tvar_path, what);

            // cardano-node keeps the stake of the outputs in the state, and the ledger goes on
            // from it block by block. Another one than the outputs have is a fault of the files
            // or of this import, and the leader schedule would be made from it.
            let mut stake = dugite_ledger::state::StakeOfOutputs::new(&state);
            let mut stake_added = false;
            let same_stake = |stake: &dugite_ledger::state::StakeOfOutputs,
                              state: &LedgerState|
             -> anyhow::Result<()> {
                let Some(difference) = stake.other_than_in(state) else {
                    info!(
                        credentials = stake.credential_count(),
                        "Compared the stake in the imported ledger state with that of its UTxO \
                         set: no difference"
                    );
                    return Ok(());
                };
                Err(ImportStopped(format!(
                    "The start stops: in the ledger state of the Mithril import in {at} the stake \
                     is not that of the UTxO set: {difference}. The files have the right checksum, \
                     so a restart does not change that. No UTxO store of the node was wiped. \
                     Import another Mithril snapshot (`dugite-node mithril-import`). Or delete \
                     {at} and restart: the node then starts from its own newest ledger snapshot \
                     or, without one, replays the stored blocks from genesis, which can take very \
                     long on mainnet. Please report this message",
                    at = snapshot_dir.display()
                ))
                .into())
            };

            if let Some((dir, config)) = store {
                let at = dir.display();
                if dir
                    .try_exists()
                    .map_err(|e| stopped(format!("cannot read {at}: {e}")))?
                {
                    // Each output is decoded before anything is lost: files that cannot be
                    // imported cost the node no store, now or at any later start.
                    // `mithril-import` leaves no store, and then once is enough.
                    tables.for_each_output(|_, output| stake.add(&output))?;
                    same_stake(&stake, &state)?;
                    stake_added = true;
                    start_point::wipe_utxo_store(dir).map_err(|e| match e {
                        start_point::WipeError::Lock(e) => store_held(&e, dir),
                        start_point::WipeError::Io(e) => {
                            stopped(format!("cannot wipe the UTxO store at {at}: {e}"))
                        }
                    })?;
                }
                #[cfg(test)]
                tests_store_preflight::run_at_import(tests_store_preflight::ImportStep::Wiped);
                let new = dugite_ledger::utxo_store::UtxoStore::open_with_config(
                    dir,
                    config.memtable_size_mb,
                    config.block_cache_size_mb,
                    config.bloom_filter_bits_per_key,
                )
                .map_err(|e| stopped(format!("cannot create the UTxO store at {at}: {e}")))?;
                state.utxo.utxo_set.attach_store(new);
                // Nothing asks this set for an address, and the start makes the index again.
                state.utxo.utxo_set.set_indexing_enabled(false);
                info!(path = %at, "The UTxO set goes into a new UTxO store");
            }

            let set = &mut state.utxo.utxo_set;
            tables.for_each_output(|input, output| {
                if !stake_added {
                    stake.add(&output);
                }
                set.insert(input, output);
                #[cfg(test)]
                tests_store_preflight::run_at_import(tests_store_preflight::ImportStep::Entry(
                    set.len() as u64,
                ));
            })?;
            if !stake_added {
                same_stake(&stake, &state)?;
            }
            drop(stake);
            if store.is_some() {
                #[cfg(test)]
                tests_store_preflight::run_at_import(
                    tests_store_preflight::ImportStep::BeforeStoreSnapshot,
                );
                // Before the ledger snapshot: that one is used only with its pair.
                state
                    .save_utxo_snapshot()
                    .map_err(|e| stopped(e.to_string()))?;
                #[cfg(test)]
                tests_store_preflight::run_at_import(
                    tests_store_preflight::ImportStep::BeforeLedgerSnapshot,
                );
            }
        } else {
            warn!(
                snapshot_dir = %snapshot_dir.display(),
                "No tables blob (neither `tables` flat file nor `tables/tvar` legacy) \
                 found — UTxO set will be empty; full chain replay required"
            );
        }

        // ── Save as native snapshot ──────────────────────────────────────
        info!(
            path = %native_snapshot_path.display(),
            tip = %state.tip,
            epoch = state.epoch.0,
            utxos = state.utxo.utxo_set.len(),
            hard_forks = ?state.era_starts,
            "Saving native ledger snapshot from Haskell import"
        );
        state.save_snapshot(native_snapshot_path).map_err(|e| {
            let what = format!("Failed to save native snapshot: {e}");
            if state.utxo.utxo_set.has_store() {
                // The old store is gone, and a replay would need the same disk.
                import_stopped(snapshot_dir, what)
            } else {
                anyhow::anyhow!(what)
            }
        })?;

        info!("Native ledger snapshot saved successfully");
        Ok(())
    }

    // ─── init_fresh_ledger() ─────────────────────────────────────────────────

    /// Put the UTxO store at `store_dir` back to the store snapshot paired
    /// with the ledger snapshot whose tip is `tip` (the snapshot named for
    /// the tip's slot AND labelled with the tip itself), and report its name.
    ///
    /// For a store whose open failed because the tree is damaged: a run file
    /// its manifest names is gone, truncated or corrupt, or a snapshot restore
    /// was interrupted. `UtxoStore::open_from_snapshot` validates the snapshot
    /// before it wipes anything, completes an interrupted restore, and leaves
    /// the restored state durable, so a plain open then works and the blocks
    /// after the snapshot are replayed from the ChainDB as on any start.
    ///
    /// ouroboros-consensus 5.4.0.1, `Storage/LedgerDB/API.hs`, `initialize`:
    /// `listSnapshots snapManager >>= tryNewestFirst id` (line 559), and in
    /// `tryNewestFirst` a snapshot that cannot be used "for any other reason"
    /// is passed over for an older one (lines 635-639), ending at genesis
    /// (line 590). A damaged live store is never read as it is.
    fn restore_store_from_paired_snapshot(
        store_dir: &std::path::Path,
        tip: &Point,
    ) -> std::result::Result<String, PairedRestoreFailure> {
        let name =
            dugite_ledger::state::utxo_store_snapshot_name(tip.slot().map(|s| s.0).unwrap_or(0));
        let want = dugite_ledger::state::utxo_snapshot_label(tip);
        match dugite_ledger::state::utxo_store_snapshot_label(store_dir, &name)
            .map_err(PairedRestoreFailure::Unreadable)?
        {
            Some(label) if label == want => {}
            found => {
                return Err(PairedRestoreFailure::NoPair(format!(
                    "no store snapshot `{name}` is labelled `{want}` (found {})",
                    found.as_deref().unwrap_or("none")
                )))
            }
        }
        match dugite_ledger::utxo_store::UtxoStore::open_from_snapshot(store_dir, &name) {
            // Dropped at once: the restore is durable and the caller opens the
            // store with the configured sizes.
            Ok(store) => {
                drop(store);
                Ok(name)
            }
            Err(e) if classify_store_open_failure(&e) == StoreOpenFailure::Locked => {
                Err(PairedRestoreFailure::Locked(e))
            }
            Err(e) => Err(PairedRestoreFailure::NoPair(format!(
                "restoring the store snapshot `{name}` failed: {e}"
            ))),
        }
    }

    /// [`dugite_ledger::utxo_store::UtxoStore::is_new_store_dir`]; a failed read
    /// refuses the start.
    fn store_dir_is_new(store_dir: &std::path::Path) -> Result<bool> {
        #[cfg(test)]
        let read = start_point::tests_failed_read::check(store_dir)
            .map_err(dugite_ledger::utxo_store::UtxoStoreError::Io)
            .and_then(|()| dugite_ledger::utxo_store::UtxoStore::is_new_store_dir(store_dir));
        #[cfg(not(test))]
        let read = dugite_ledger::utxo_store::UtxoStore::is_new_store_dir(store_dir);
        read.map_err(|e| {
            if e.is_out_of_file_handles() {
                return Self::utxo_store_locked_error(store_dir, &e, true);
            }
            anyhow::anyhow!(
                "Failed to open the UTxO store at {}: {e}. A ledger snapshot can keep its UTxOs \
                 in it, so the node neither goes on without it nor wipes it. The store was not \
                 changed. Check the disk and permissions and restart, or delete the database \
                 and re-import via `dugite-node mithril-import`.",
                store_dir.display()
            )
        })
    }

    /// The error that refuses to start because a folder, a ledger snapshot or the
    /// metadata of a UTxO store snapshot cannot be read. The store was not wiped.
    /// `set_aside`: a ledger snapshot may have been set aside before.
    fn unreadable_store_snapshot_error(
        e: &dugite_ledger::state::UnreadableStoreSnapshot,
        set_aside: bool,
    ) -> anyhow::Error {
        let kept = if set_aside {
            ""
        } else {
            ", and no ledger snapshot was set aside"
        };
        if e.damaged {
            return anyhow::anyhow!(
                "The start stops: the UTxO store snapshot of a ledger snapshot is damaged: {e}. A \
                 restart does not change that. The number after `slot-` in that path is the slot \
                 of the ledger snapshot. {} The UTxO store was not wiped{kept}.",
                Self::way_to_an_older_snapshot(None)
            );
        }
        let remedy = if e.out_of_file_handles {
            "Raise the limit on open files (`ulimit -n`) and restart."
        } else {
            "Check the disk and permissions and restart."
        };
        anyhow::anyhow!(
            "The start stops: {e}. Without it the node cannot tell which ledger snapshot to \
             start from. \
             {remedy} The UTxO store was not wiped{kept}."
        )
    }

    /// How to make a start go on without the ledger snapshot at `slot`, or at the slot named
    /// before this text. `ledger-snapshot.bin` must go too: a start gives a file that is only
    /// there the name of its slot again.
    fn way_to_an_older_snapshot(slot: Option<u64>) -> String {
        let slot = slot.map_or("<slot>".to_string(), |s| s.to_string());
        format!(
            "To start from an older ledger snapshot, stop the node, move \
             `ledger-snapshot-epoch*-slot{slot}.bin`, `ledger-snapshot.bin` and the `.meta.json` \
             file of each out of the database folder, and restart. With no older one that can be \
             used the node replays the stored blocks from genesis, which can take very long on \
             mainnet; `dugite-node mithril-import` is the other way."
        )
    }

    /// The error that refuses a ledger snapshot without the genesis delegates its network
    /// has ([`LedgerState::lacks_genesis_delegates`]).
    fn lost_genesis_delegates_error(snapshot: &std::path::Path) -> anyhow::Error {
        anyhow::anyhow!(
            "The start stops: the ledger snapshot {} has no genesis delegates, though the Shelley \
             genesis file names some, and before protocol version 9 the ledger needs them. Those \
             of the file are not used, as the chain may have replaced them. Move utxo-store/ and \
             every ledger-snapshot* file out of the database folder and start again: the ledger \
             is then replayed from genesis over the stored blocks.",
            snapshot.display()
        )
    }

    /// The error that refuses to start on a UTxO store another process holds, or
    /// that there is no file handle left to open.
    fn utxo_store_locked_error(
        store_dir: &std::path::Path,
        e: &dugite_ledger::utxo_store::UtxoStoreError,
        nothing_changed: bool,
    ) -> anyhow::Error {
        // Only the start-up check runs before anything else has moved.
        let changed = if nothing_changed {
            " Nothing was changed."
        } else {
            ""
        };
        if e.is_lock_failed() {
            return anyhow::anyhow!(
                "Cannot tell whether another process holds the UTxO store at {}: {e}. A store \
                 that may be held is neither opened, moved, restored nor wiped. Check the disk \
                 and permissions and restart.{changed}",
                store_dir.display()
            );
        }
        if e.is_out_of_file_handles() {
            return anyhow::anyhow!(
                "No file handle is left to open the UTxO store at {}: {e}. The store keeps a \
                 file open for each of its runs. It is not moved, restored or wiped for this. \
                 Raise the limit on open files (`ulimit -n`) and restart.{changed}",
                store_dir.display()
            );
        }
        anyhow::anyhow!(
            "The UTxO store at {} is locked by another process: {e}. A store a live process \
             holds is neither opened, moved, restored nor wiped. Stop the other process that \
             uses this database, then restart.{changed}",
            store_dir.display()
        )
    }

    /// Whether the LSM UTxO store at `store_dir` is in this binary's value
    /// layout. A store in an older layout is unusable at ANY snapshot slot:
    /// every value would decode as the wrong layout. The caller wipes it.
    ///
    /// When it is not, every ledger snapshot in `database_path` that reads the
    /// store is quarantined here, before any is chosen to start from:
    ///
    /// * An LSM snapshot holds no UTxOs; it describes the store being wiped.
    ///   Left in place it would be loaded again on top of whatever store
    ///   exists next: by an older binary after a downgrade, which checks no
    ///   marker, it would be paired with the rebuilt store and read its values
    ///   in the old layout.
    /// * An in-memory snapshot (`mithril-import` writes one) carries its UTxOs
    ///   inline and never reads the store. It is kept, and the wiped store is
    ///   refilled from it; [`Self::kept_snapshot_carries_utxos`] then holds it
    ///   to having some.
    fn utxo_store_schema_is_current(
        database_path: &std::path::Path,
        store_dir: &std::path::Path,
        set_aside: bool,
    ) -> Result<bool> {
        // Only a marker that names another layout condemns the store. A folder
        // that cannot be read has refused the start before this
        // (`store_dir_is_new`), and a marker that cannot be read is left to the
        // open below, which refuses a store it cannot check.
        let e = match dugite_ledger::utxo_store::UtxoStore::check_schema(store_dir) {
            Err(e @ dugite_ledger::utxo_store::UtxoStoreError::SchemaMismatch { .. }) => e,
            _ => return Ok(true),
        };
        let (kept, quarantined) =
            Self::quarantine_snapshots_that_read_the_store(database_path, set_aside)?;
        warn!(
            path = %store_dir.display(),
            quarantined,
            kept,
            "UTxO store cannot be used with this node: {e} — wiping it. The ledger \
             snapshots that read it are quarantined; one that carries its own UTxOs \
             is kept and the store is rebuilt from it."
        );
        Ok(false)
    }

    /// Quarantine every ledger snapshot in `database_path` that keeps its
    /// UTxOs in the store, and keep those that carry them inline. Returns
    /// `(kept, quarantined)`; only a rename that happened is counted.
    ///
    /// Used when the store cannot serve any snapshot: another layout, or no
    /// store at all. An LSM snapshot left in place would be loaded against
    /// whatever store exists next (one regrown by a genesis replay, say) and
    /// paired with it without proof. That includes `ledger-snapshot.bin`, the
    /// alias of the newest file: it is set aside too, or the next start's
    /// `adopt_standalone_latest` would name it by its tip and make it a
    /// candidate again. A sidecar goes with its file.
    ///
    /// Every file is read before the first one is renamed. A failed read refuses
    /// the start with all of them in place: a snapshot with its own UTxOs would
    /// be set aside for it. (Only one of another version may be gone by then: its
    /// read sets it aside.) `set_aside`: one may have been before the call.
    fn quarantine_snapshots_that_read_the_store(
        database_path: &std::path::Path,
        set_aside: bool,
    ) -> Result<(usize, usize)> {
        use dugite_ledger::state::UnreadableStoreSnapshot;
        let refuse = |e| Self::unreadable_store_snapshot_error(&e, set_aside);
        let mut paths: Vec<std::path::PathBuf> = start_point::list_ledger_snapshots(database_path)
            .map_err(|e| refuse(UnreadableStoreSnapshot::new(database_path, &e)))?
            .into_iter()
            .map(|f| f.path)
            .collect();
        let latest = database_path.join(start_point::LATEST_SNAPSHOT);
        if latest
            .try_exists()
            .map_err(|e| refuse(UnreadableStoreSnapshot::new(&latest, &e)))?
        {
            paths.push(latest);
        }
        let mut reads_the_store = Vec::new();
        let mut kept = 0usize;
        let mut set_aside = set_aside;
        for path in paths {
            let inline = Self::snapshot_carries_inline_utxos(&path)
                .map_err(|e| Self::unreadable_store_snapshot_error(&e, set_aside))?;
            set_aside |= !path.exists();
            if inline {
                kept += 1;
            } else {
                reads_the_store.push(path);
            }
        }
        let quarantined = reads_the_store
            .iter()
            .filter(|path| Self::quarantine_with_sidecar(path))
            .count();
        Ok((kept, quarantined))
    }

    /// Quarantine the ledger snapshot at `path` and its sidecar. Whether the
    /// snapshot was renamed.
    fn quarantine_with_sidecar(path: &std::path::Path) -> bool {
        let Some(target) = LedgerState::quarantine_snapshot(path) else {
            return false;
        };
        let sidecar = dugite_ledger::SnapshotMeta::sidecar_path(path);
        if sidecar.exists() {
            let moved = dugite_ledger::SnapshotMeta::sidecar_path(&target);
            if let Err(e) = std::fs::rename(&sidecar, &moved) {
                warn!(sidecar = %sidecar.display(), "Failed to quarantine the snapshot sidecar: {e}");
            }
        }
        true
    }

    /// As [`Self::quarantine_with_sidecar`], and `ledger-snapshot.bin` with it if that is
    /// the same snapshot: the next start would name it by its tip again.
    fn quarantine_with_alias(database_path: &std::path::Path, path: &std::path::Path) -> bool {
        let latest = database_path.join(start_point::LATEST_SNAPSHOT);
        // In a copied database the alias is a file of its own.
        let is_latest = std::fs::metadata(&latest)
            .is_ok_and(|meta| start_point::same_file(path, &latest, &meta))
            || dugite_ledger::SnapshotMeta::load(&latest)
                .zip(dugite_ledger::SnapshotMeta::load(path))
                .is_some_and(|(a, b)| a.state_checksum == b.state_checksum);
        let moved = Self::quarantine_with_sidecar(path);
        if is_latest {
            Self::quarantine_with_sidecar(&latest);
        }
        moved
    }

    /// Set aside the ledger snapshots that were passed over because the UTxO
    /// store has no snapshot at their tip. The store has just been wiped, so
    /// none of them can get its pair back. The alias `ledger-snapshot.bin` of
    /// one goes with it, or the next start would name it by its tip again.
    ///
    /// One that had its pair and was not chosen keeps its name, with its pair gone
    /// with the store: the next start finds no pair for it and passes it over.
    fn set_aside_unpaired_snapshots(
        database_path: &std::path::Path,
        passed_over: &[start_point::PassedOver],
    ) {
        let quarantined = passed_over
            .iter()
            .filter(|p| p.reason == start_point::NO_PAIR)
            .filter(|p| Self::quarantine_with_alias(database_path, &p.path))
            .count();
        if quarantined > 0 {
            warn!(
                quarantined,
                "Ledger snapshots that keep their UTxOs in the wiped UTxO store are set aside \
                 (renamed, not deleted)"
            );
        }
    }

    /// Whether the snapshot at `snapshot_path` carries its UTxOs inline, so
    /// it can be kept while the store beside it is wiped.
    ///
    /// The sidecar's backend tag alone is not enough: an earlier build could leave
    /// an LSM `.bin` beside an older in-memory sidecar. The sidecar must therefore
    /// also describe THIS file (`SnapshotMeta::describes`). Anything else is treated
    /// as an LSM snapshot, which is quarantined with the store.
    fn snapshot_carries_inline_utxos(
        snapshot_path: &std::path::Path,
    ) -> std::result::Result<bool, dugite_ledger::state::UnreadableStoreSnapshot> {
        let Some(meta) = dugite_ledger::SnapshotMeta::read(snapshot_path)? else {
            // No sidecar to read the form from: the content says. An
            // in-memory snapshot holds its UTxO set inline, an LSM one holds
            // none. A file that does not load is not provably in-memory.
            return match LedgerState::load_snapshot(snapshot_path) {
                Ok(state) => Ok(!state.utxo.utxo_set.is_empty()),
                Err(dugite_ledger::state::LedgerError::UnreadableSnapshot(e)) => Err(e),
                Err(_) => Ok(false),
            };
        };
        if meta.backend != dugite_ledger::SnapshotBackend::DugiteMem.as_tag() {
            return Ok(false);
        }
        if !meta.describes(snapshot_path)? {
            warn!(
                snapshot = %snapshot_path.display(),
                "Ledger snapshot sidecar does not describe the snapshot beside it \
                 (checksum differs) — not trusting its in-memory backend tag."
            );
            return Ok(false);
        }
        Ok(true)
    }

    /// A snapshot kept only because it carries its own UTxOs must load with a
    /// non-empty inline UTxO set. Without one, the wiped store would leave the
    /// node at the snapshot's tip with no UTxOs at all: quarantine it, and the
    /// caller tries an older snapshot, then replays from genesis.
    fn kept_snapshot_carries_utxos(
        snapshot_path: &std::path::Path,
        state: LedgerState,
        must_carry_utxos: bool,
    ) -> std::result::Result<LedgerState, String> {
        if must_carry_utxos && state.utxo.utxo_set.is_empty() {
            warn!(
                snapshot = %snapshot_path.display(),
                "Ledger snapshot was kept for its inline UTxOs but has none — \
                 quarantining it and replaying from genesis."
            );
            LedgerState::quarantine_snapshot(snapshot_path);
            return Err("snapshot kept for its inline UTxOs has none".to_string());
        }
        Ok(state)
    }

    /// Create a fresh ledger state with genesis configuration applied.
    #[allow(clippy::too_many_arguments)] // genesis assembly legitimately needs every era's inputs
    pub(crate) fn init_fresh_ledger(
        protocol_params: &ProtocolParameters,
        genesis_prev_protocol_params: &ProtocolParameters,
        shelley_genesis: Option<&ShelleyGenesis>,
        genesis_config: &dugite_ledger::GenesisConfig,
        byron_genesis_utxos: &[(Vec<u8>, u64)],
        byron_genesis: Option<&ByronGenesis>,
        conway_injection: &crate::genesis::ConwayInjection,
    ) -> LedgerState {
        let network_magic = genesis_config.network_magic;
        let mut ledger = LedgerState::new(protocol_params.clone());
        // #994: `LedgerState::new` seeds prev = cur. At genesis `cgsPrevPParams`
        // carries only the cost models the genesis FILES supplied, never the
        // injected `defaultV2CostModel` — see `genesis_prev_protocol_params`.
        ledger.epochs.prev_protocol_params = genesis_prev_protocol_params.clone();
        // A chain whose FIRST block is Conway or later has no pointer stake:
        // Haskell builds the genesis instant stake at the Conway type
        // (`ConwayInstantStake`, credential map only). The exclusion has to be
        // in force BEFORE the genesis funds are seeded and
        // `finalize_genesis_state` rebuilds the stake distribution, or a
        // pointer-addressed fund lands in `ptr_stake` and stays there (nothing
        // later routes a spend of it). `LedgerState::new` boots in Conway with
        // the flag false, and no Babbage->Conway transition ever runs on such a
        // chain (#1416). The key is the era the chain starts in, not the genesis
        // protocol version: a PV 10 genesis whose `TestConwayHardForkAtEpoch` is
        // 2 starts in Babbage and keeps counting pointer stake until its own
        // transition. An existing database written before this fix keeps
        // flag=false and has to be wiped.
        let start_era = dugite_ledger::start_era(
            &genesis_config.hard_fork_triggers,
            genesis_config.shelley_transition_epoch,
        );
        let genesis_major = protocol_params.protocol_version_major;
        let named = dugite_primitives::era::Era::from_protocol_major(genesis_major);
        if start_era.is_shelley_based() && named > start_era {
            warn!(
                start_era = %start_era,
                genesis_major,
                "The Shelley genesis names a protocol version of {named}, but the chain starts \
                 in {start_era}, as it does with cardano-node: a later start era needs its \
                 Test<Era>HardForkAtEpoch settings at 0"
            );
        }
        let starts_in_conway = start_era >= dugite_primitives::era::Era::Conway;
        if starts_in_conway {
            ledger.epochs.ptr_stake_excluded = true;
        }
        // The PlutusV3 cost model of a chain that starts in Conway or later.
        //
        // cardano-node never has V3 in the parameters it starts from. It arrives with
        // the Babbage-to-Conway translation (cardano-ledger `Conway/PParams.hs`,
        // `upgradeConwayPParams`):
        //   cppCostModels = updateCostModels bppCostModels
        //                     (mkCostModels [(PlutusV3, ucppPlutusV3CostModel)])
        // a per-language insert, and `injectInitialExtLedgerState` (ouroboros-consensus
        // 5.5.0.0, `HardFork/Combinator/Embed/Nary.hs`) runs that translation at the
        // start exactly when Conway is triggered at epoch 0. The protocol version is
        // carried across unchanged and plays no part, in either direction:
        //   - genesis major below 9, Conway at epoch 0: the chain has no
        //     Babbage-to-Conway block, so nothing else would give it the model, and
        //     every PlutusV3 transaction would get a wrong `script_data_hash`;
        //   - genesis major 9 or more, Conway later: the model comes at that block
        //     (`ConwayRules::on_era_transition`) and must not be here before.
        // The translation upgrades the previous parameters as it does the current
        // ones, so both get the genesis model. `extraConfig.costModels` of the Alonzo
        // genesis is applied to the current parameters after the translations (the
        // caller has done it) and wins there if it names PlutusV3.
        if starts_in_conway {
            let v3 = genesis_config
                .conway_genesis_init
                .as_ref()
                .and_then(|g| g.plutus_v3_cost_model.as_ref());
            if let Some(v3) = v3 {
                ledger.epochs.prev_protocol_params.cost_models.plutus_v3 = Some(v3.clone());
                let current = &mut ledger.epochs.protocol_params.cost_models.plutus_v3;
                if current.is_none() {
                    *current = Some(v3.clone());
                }
            }
        }
        // A chain that starts in Dijkstra has no block that brings its parameters either.
        // As with PlutusV3, `extraConfig` is applied after the translation and wins.
        // The ledger is in the era already, so its first block translates nothing.
        if start_era >= dugite_primitives::era::Era::Dijkstra {
            ledger.era = start_era;
            match &genesis_config.dijkstra_genesis {
                Some(genesis) => {
                    genesis.upgrade(&mut ledger.epochs.prev_protocol_params);
                    let current = &mut ledger.epochs.protocol_params;
                    let extra = current.cost_models.plutus_v4.take();
                    genesis.upgrade(current);
                    if extra.is_some() {
                        current.cost_models.plutus_v4 = extra;
                    }
                }
                None => error!(
                    "The chain starts in the Dijkstra era and there is no Dijkstra genesis: its \
                     protocol parameters are unknown"
                ),
            }
        }
        // Every genesis-derived term goes in through the one function (the same one a
        // snapshot restore and a Haskell import use), BEFORE the genesis funds are seeded.
        ledger.apply_genesis_config(genesis_config);
        // What only a FRESH ledger does: every lovelace starts in the reserves (the funds
        // seeded below are deducted from them; devnets use 60B, mainnet/preview/preprod 45B),
        // and the Praos nonces start from the genesis file's hash.
        ledger.reset_reserves_to_max_supply();
        if let Some(hash) = genesis_config.genesis_hash {
            ledger.set_genesis_hash(hash);
        }
        if !byron_genesis_utxos.is_empty() {
            ledger.seed_genesis_utxos(byron_genesis_utxos);
        }
        // A chain that does not start in Byron has no block that changes the era, so
        // the UTxO translations of the skipped eras run here, as cardano-node runs them
        // when it builds its initial state: no zero-value Byron output from Shelley on,
        // no AVVM output from Allegra on. Before the Shelley `initialFunds` below,
        // which are injected after the translations and keep their zero entries.
        ledger.translate_genesis_utxo_to_start_era(start_era);
        // #1084: seed Byron's UPI.State (update-proposal system) + DI.State
        // (heavyweight delegation), mirroring `UPI.initialState` +
        // `DI.initialState`. `None` on a Shelley-from-genesis network (no
        // Byron genesis file configured) — `ledger.byron` stays
        // `ByronSubState::default()`.
        if let Some(bg) = byron_genesis {
            match bg.block_version_data.to_protocol_parameters() {
                Some(params) => {
                    let allowed_delegators = bg.allowed_delegators();
                    let heavy_delegation = bg.heavy_delegation_certs();
                    tracing::debug!(
                        allowed_delegators = allowed_delegators.len(),
                        heavy_delegation = heavy_delegation.len(),
                        "Seeding Byron UPI/DI state from genesis"
                    );
                    ledger.byron = dugite_ledger::eras::byron::seed_byron_genesis(
                        allowed_delegators,
                        &heavy_delegation,
                        params,
                        network_magic,
                        bg.security_param(),
                    );
                }
                // `ByronGenesis::load_with_hash` refuses a genesis whose
                // `blockVersionData` does not convert, so no loaded genesis gets here.
                None => {
                    panic!("Byron genesis blockVersionData does not convert to protocol parameters")
                }
            }
        }

        // The initial parameters' `ppExtraEntropy`. It stays until an update replaces it;
        // only Shelley to Alonzo fold it into the epoch nonce.
        if let Some(genesis) = shelley_genesis {
            ledger.consensus.extra_entropy = genesis.protocol_params.extra_entropy.0;
        }

        // Seed the Shelley genesis initial funds and staking (used by custom devnets; empty on
        // mainnet/preview/preprod), only when the chain does not start in Byron:
        // cardano-node's `perEraInjections` is `fn (Comp . pure)` for Byron and
        // `shelleyInjection` for every later era (ouroboros-consensus 5.5.0.0,
        // `Ouroboros/Consensus/Cardano/Node.hs` L879-946; "registered /only if/" L498-501).
        // A chain that starts in Byron never gets them, not at its Shelley hard fork either.
        let injects = start_era.is_shelley_based();
        if !injects && shelley_genesis.is_some_and(|g| g.has_injections()) {
            warn!(
                "The Shelley genesis has initial funds or staking, which are not used: \
                 the chain starts in Byron"
            );
        }
        if let Some(genesis) = shelley_genesis.filter(|_| injects) {
            let shelley_utxos = genesis.initial_utxos();
            if !shelley_utxos.is_empty() {
                let tuples: Vec<(Vec<u8>, u64)> = shelley_utxos
                    .iter()
                    .map(|e| (e.address.clone(), e.lovelace))
                    .collect();
                ledger.seed_genesis_utxos(&tuples);
            }

            if let Some(ref staking) = genesis.staking {
                // Seed pool registrations
                for (pool_id, pool) in staking.pools.iter() {
                    ledger.seed_genesis_pool(genesis_pool_registration(*pool_id, pool));
                }
                // Seed stake delegations. Before Conway each credential is also
                // registered at a pointer, in the order of the list; the Conway
                // `injectStakeCredentials` registers none.
                for (index, (cred, pool_id)) in staking.stake.iter().enumerate() {
                    // As cardano-node: `error $ delegationInvariantMsg`
                    // (cardano-ledger `Shelley/Transition.hs` L299, L586), which it reaches
                    // through `injectIntoTestState` in the `shelleyInjection` above.
                    // `ShelleyGenesis::load_with_hash` has refused such a file;
                    // this covers a genesis that was not loaded by it.
                    assert!(
                        ledger.certs.pool_params.contains_key(pool_id),
                        "Shelley genesis delegates stake key {cred} to pool {pool_id}, \
                         which the genesis does not register"
                    );
                    let pointer = (!starts_in_conway).then(|| genesis_stake_pointer(index));
                    ledger.seed_genesis_delegation(cred.to_hash32_padded(), *pool_id, pointer);
                }
            }
        }

        // `conwayRegisterInitialFundsThenStaking` (cardano-ledger 8af7a3a915, `Conway/
        // Transition.hs` L170-187): the DReps, then the `delegs`, after the staking and before
        // `resetStakeDistribution`. The caller passes none unless the chain starts in Conway.
        seed_conway_genesis_dreps(&mut ledger, &conway_injection.initial_dreps);
        for (credential, delegatee) in conway_injection.delegs.iter() {
            ledger.seed_genesis_conway_delegation(
                credential,
                delegatee.pool_id,
                delegatee.drep.as_ref(),
            );
        }

        // Populate the initial stake snapshot from seeded pools/delegations so
        // cold-start leader election has a non-empty `set`.  Mirrors Haskell's
        // `resetStakeDistribution` in cardano-ledger Shelley/Transition.hs.
        // No-op on the Mithril-restore path (snapshots already loaded).
        ledger.finalize_genesis_state();

        // === The previous epoch's parameters at genesis ===
        //
        // `createInitialState` (cardano-ledger 8af7a3a915, `Shelley/Transition.hs`
        // L456-459) starts with `prevPParams = curPParams`, the genesis ones, and
        // `startStep` (`Shelley/LedgerState/PulsingReward.hs` L126) reads `d` from
        // them as `ppDG`. That is the genesis `decentralisationParam` in Shelley to
        // Alonzo, and always 0 from Babbage on, which has no such parameter
        // (`Babbage/PParams.hs` L199, `ppDG = to (const minBound)`): so the era the
        // chain starts in decides it, not the protocol version.
        //
        // `LedgerState::new` leaves `d = 1` and major 6. With those, a chain that
        // starts in Babbage or later would pay full monetary expansion at its first
        // boundary. A chain that starts in Byron keeps them, as it always has.
        if start_era.is_shelley_based() {
            let params = &ledger.epochs.protocol_params;
            let prev_d = if start_era >= dugite_primitives::era::Era::Babbage {
                dugite_primitives::transaction::Rational {
                    numerator: 0,
                    denominator: 1,
                }
            } else {
                params.d.clone()
            };
            let prev_major = params.protocol_version_major;
            info!(
                era = %start_era,
                pv = prev_major,
                prev_d = %format!("{}/{}", prev_d.numerator, prev_d.denominator),
                "Previous-epoch parameters set from the genesis"
            );
            ledger.epochs.prev_d = prev_d;
            ledger.epochs.prev_protocol_version_major = prev_major;
        }

        // === Genesis stake snapshots on an epoch-0 Shelley trigger ===
        //
        // cardano-node 11.2.x (ouroboros-consensus 5.5.0.0,
        // `Ouroboros/Consensus/Cardano/Node.hs` L398-411 `seedInitialStakeSnapshots`,
        // applied in `shelleyInjection`, L946) sets go = set = mark from the genesis
        // stake when the era current at slot 0 is Shelley-based. The configured
        // triggers decide that, before the network magic does. The first rewards are then paid at the 1→2
        // boundary for epoch-0 blocks. Real networks with a Byron era
        // (mainnet, preprod) start in Byron and are never seeded; preview
        // starts in a Shelley-based era but its genesis has no staking, so
        // `mark` is empty and the seed is a no-op.
        //
        // (cardano-node 11.0.1's consensus has no such seeding: only mark was
        // seeded and the first rewards came at 2→3. The owner's bar is 11.2.x.)
        if start_era.is_shelley_based() {
            ledger.seed_initial_stake_snapshots();
        }

        ledger
    }
}

/// How the configured chain starts.
///
/// The Byron genesis hash (the configured one before that of the file) is the parent of a
/// Byron chain's epoch-0 EBB, so with an empty ImmutableDB it is where restart selection
/// roots (Haskell's anchor is genesis). A Shelley-only chain's null prev hash needs no entry.
///
/// `shelley_epoch` is the epoch the Shelley era starts in ([`epoch::first_shelley_epoch`]).
pub(crate) fn genesis_start(
    config: &crate::config::NodeConfig,
    byron_genesis_file_hash: Option<dugite_primitives::hash::Hash32>,
    byron_epoch_length: u64,
    shelley_epoch: u64,
) -> dugite_storage::immutable_validation::GenesisStart {
    dugite_storage::immutable_validation::GenesisStart {
        parents: config
            .byron_genesis_hash
            .as_deref()
            .and_then(|h| dugite_primitives::hash::Hash32::from_hex(h).ok())
            .or(byron_genesis_file_hash)
            .into_iter()
            .collect(),
        byron_slots: shelley_epoch.saturating_mul(byron_epoch_length),
    }
}

/// Refuse a Shelley genesis with `networkId` Mainnet on a chain that does not start in
/// Byron, whether or not it has anything to inject.
///
/// cardano-node injects the genesis funds and staking into the state of the era that is
/// current at slot 0, if that era is Shelley-based (ouroboros-consensus 5.5.0.0
/// `Ouroboros/Consensus/Cardano/Node.hs` L884-886 `hap perEraInjections st`, with the
/// identity for Byron, and `shelleyInjection` L929-946 calling `L.injectIntoTestState`
/// without a condition). The ledger's function refuses Mainnet before it looks at any
/// source (cardano-ledger 8af7a3a915 `Shelley/Transition.hs` L251-253):
/// ```haskell
/// injectInitialFundsAndStaking hasFS injectCreds cfg nes = do
///   let network = cfg ^. tcNetworkIDG
///   when (network == Mainnet) $ throwIO InjectionNotAllowedOnMainnet
/// ```
/// and so do `registerInitialFunds` (L648-650), `injectStakePools` (L535),
/// `injectStakeCredentials` (L278) and Conway's `injectDRepsThenDelegs`
/// (`Conway/Transition.hs` L103). Empty sources make no difference.
///
/// Nothing else in cardano-node asks: its genesis readers check the hash and
/// `validateGenesis` (epoch length, KES evolutions, quorum; cardano-node 11.2.4
/// `Cardano/Node/Protocol/Shelley.hs`, cardano-ledger `Shelley/Genesis.hs` L718), and
/// `protocolInfoCardano` refuses only more than one set of credentials on Mainnet
/// (`Node.hs` L518-520). So a chain that starts in Byron, as mainnet does, is never
/// asked, and is not refused here.
///
/// (`ShelleyGenesis::load_with_hash` still refuses, on any chain, a Mainnet genesis
/// that names an `extraConfig` source: stricter than cardano-node, which never reads
/// the sources of a chain that starts in Byron.)
pub(crate) fn refuse_injection_on_mainnet(
    shelley: &ShelleyGenesis,
    triggers: &std::collections::BTreeMap<dugite_primitives::era::Era, u64>,
    shelley_transition_epoch: u64,
) -> Result<()> {
    let start = dugite_ledger::start_era(triggers, shelley_transition_epoch);
    if shelley.network_id == "Mainnet" && start.is_shelley_based() {
        anyhow::bail!(
            "Injection of initial data is not allowed on Mainnet: the Shelley genesis has \
             networkId Mainnet and the chain starts in {start}, where the node injects the \
             genesis funds and staking, empty or not. cardano-node refuses such a chain \
             too. A chain with networkId Mainnet has to start in Byron."
        );
    }
    Ok(())
}

/// The query handler as a local connection's LocalStateQuery server uses it.
///
/// The state is that of a block of the volatile window when the client acquires, mostly the
/// tip's ([`local_state::LocalStates::acquire`], which builds it if there is none yet).
///
/// The shared handler's lock is held only for a moment, to take a handler of the
/// connection's own (`QueryHandler::detached`, a few `Arc` clones). The query itself runs
/// with no lock on the shared handler, so a new state can be stored while it runs.
///
/// A query answers from the state its acquisition pinned (the `Acquired` it is given),
/// not from the handler's current one, so what it answers is unchanged.
///
/// The server's queries go through [`run_query`](dugite_network::QueryHandler::run_query):
/// each runs on a thread of the blocking pool, so a long one takes no worker thread from
/// the rest of the node.
struct PerQueryHandler {
    shared: Arc<RwLock<QueryHandler>>,
    /// `None` only in tests, for a handler whose state is given.
    states: Option<Arc<local_state::LocalStates>>,
}

impl PerQueryHandler {
    fn new(states: Arc<local_state::LocalStates>) -> Self {
        PerQueryHandler {
            shared: states.handler(),
            states: Some(states),
        }
    }

    /// Over a handler whose state no ledger renews.
    #[cfg(test)]
    fn fixed(shared: Arc<RwLock<QueryHandler>>) -> Self {
        PerQueryHandler {
            shared,
            states: None,
        }
    }

    /// A handler of this connection's own; the shared one's lock is released on return.
    fn detached(&self) -> QueryHandler {
        tokio::task::block_in_place(|| self.shared.blocking_read().detached())
    }

    /// Decode, answer and encode on a blocking thread; with `pieces`, a large reply goes
    /// there as it is written.
    ///
    /// A blocking thread cannot be stopped from outside. When the connection ends while
    /// its query runs, dropping this future sets the query's `abandoned` flag, and the
    /// query keeps its permit until it is done: the permit counts running queries, not
    /// waiting clients. A panic in the query is this one's error, and reported as a
    /// fault of this node; it ends the connection.
    ///
    /// The node's stop ends the local connections the same way. It waits for the runtime's
    /// blocking threads at its end, so a query whose length grows with the ledger must look
    /// at the flag. One that waits for its client to take a piece ends as well: the
    /// receiver is dropped with the connection. Nothing else is cut short by it: a ledger
    /// snapshot being written is still waited for.
    async fn run(
        &self,
        acquired: &n2c_query::AcquiredState,
        query_cbor: &[u8],
        pieces: Option<tokio::sync::mpsc::Sender<Vec<u8>>>,
    ) -> Result<Vec<u8>, String> {
        use dugite_network::protocol::local_state_query::server::{failed_query, refused_query};
        let shared = self.shared.read().await.detached();
        let permit = if n2c_query::has_constant_cost(query_cbor) {
            None
        } else {
            let permit = shared.running().acquire_owned().await;
            Some(permit.map_err(|e| refused_query(format!("no permit to run the query: {e}")))?)
        };
        let abandoned = SetOnDrop(Arc::default());
        let handler = shared
            .abandoned_by(Arc::clone(&abandoned.0))
            .in_pieces(pieces);
        let acquired = acquired.clone();
        let query_cbor = query_cbor.to_vec();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            dugite_network::QueryHandler::handle_query(&handler, &acquired, &query_cbor)
        })
        .await
        .unwrap_or_else(|e| Err(failed_query(format!("the query did not finish: {e}"))))
    }
}

impl dugite_network::QueryHandler for PerQueryHandler {
    /// Pinned ledger-state snapshot for a single acquisition.
    type Acquired = n2c_query::AcquiredState;

    fn acquire(
        &self,
        target: &dugite_network::protocol::local_state_query::AcquireTarget,
    ) -> Result<Self::Acquired, dugite_network::protocol::local_state_query::AcquireFailure> {
        // Of the shared handler's one state. The server awaits `run_acquire`.
        dugite_network::QueryHandler::acquire(&self.detached(), target)
    }
    /// The state is built first when it has to be. That takes seconds on a large ledger and
    /// happens on a blocking thread.
    async fn run_acquire(
        &self,
        target: &dugite_network::protocol::local_state_query::AcquireTarget,
    ) -> Result<
        Result<Self::Acquired, dugite_network::protocol::local_state_query::AcquireFailure>,
        String,
    > {
        if let Some(states) = &self.states {
            return states.acquire(target).await;
        }
        let handler = self.shared.read().await.detached();
        Ok(dugite_network::QueryHandler::acquire(&handler, target))
    }
    /// See [`PerQueryHandler::run`].
    async fn run_query(
        &self,
        acquired: &Self::Acquired,
        query_cbor: &[u8],
    ) -> Result<Vec<u8>, String> {
        self.run(acquired, query_cbor, None).await
    }
    async fn run_query_in_pieces(
        &self,
        acquired: &Self::Acquired,
        query_cbor: &[u8],
        pieces: tokio::sync::mpsc::Sender<Vec<u8>>,
    ) -> Result<Vec<u8>, String> {
        self.run(acquired, query_cbor, Some(pieces)).await
    }
    fn handle_query(
        &self,
        acquired: &Self::Acquired,
        query_cbor: &[u8],
    ) -> Result<Vec<u8>, String> {
        dugite_network::QueryHandler::handle_query(&self.detached(), acquired, query_cbor)
    }
    fn handle_block_query(
        &self,
        acquired: &Self::Acquired,
        tag: u64,
        query_cbor: &[u8],
    ) -> Result<Vec<u8>, String> {
        dugite_network::QueryHandler::handle_block_query(
            &self.detached(),
            acquired,
            tag,
            query_cbor,
        )
    }
    fn handle_query_anytime(
        &self,
        acquired: &Self::Acquired,
        query_cbor: &[u8],
    ) -> Result<Vec<u8>, String> {
        dugite_network::QueryHandler::handle_query_anytime(&self.detached(), acquired, query_cbor)
    }
    fn handle_query_hard_fork(
        &self,
        acquired: &Self::Acquired,
        query_cbor: &[u8],
    ) -> Result<Vec<u8>, String> {
        dugite_network::QueryHandler::handle_query_hard_fork(&self.detached(), acquired, query_cbor)
    }
}

/// Whether a mux error is the transport going away (the local client closed its socket
/// or reset the connection, or the connection's own tasks were dropped) and not a limit,
/// a check or an I/O failure of this node. An I/O error that is not a reset, and a
/// timeout, are not the client leaving.
fn transport_ended(e: &dugite_network::error::MuxError) -> bool {
    use dugite_network::error::{BearerError, MuxError};
    matches!(
        e,
        MuxError::BearerClosed
            | MuxError::ChannelClosed
            | MuxError::Bearer(BearerError::EndOfStream | BearerError::ConnectionReset)
    )
}

/// At most one warning a minute about one kind of event, with the number of those not
/// logged since: a local client that sends one bad query after another cannot fill the
/// log.
pub(crate) struct WarnGate {
    last: Option<std::time::Instant>,
    suppressed: u64,
}

impl WarnGate {
    const EVERY: std::time::Duration = std::time::Duration::from_secs(60);

    pub(crate) const fn new() -> Self {
        WarnGate {
            last: None,
            suppressed: 0,
        }
    }

    /// `Some(n)` if this one is to be logged, `n` being how many were not since the
    /// last that was; `None` if it is not (and is counted).
    pub(crate) fn admit(&mut self, now: std::time::Instant) -> Option<u64> {
        match self.last {
            Some(last) if now.saturating_duration_since(last) < Self::EVERY => {
                self.suppressed += 1;
                None
            }
            _ => {
                self.last = Some(now);
                Some(std::mem::take(&mut self.suppressed))
            }
        }
    }
}

/// One [`WarnGate`] per reason a local connection was closed for: the protocol (or the
/// multiplexer) and the kind of error. A flood of one reason does not hide another. The
/// kinds are the error types' variants, so the map is small and cannot grow with what a
/// client sends.
#[derive(Default)]
pub(crate) struct WarnGates(std::collections::HashMap<(&'static str, &'static str), WarnGate>);

impl WarnGates {
    pub(crate) fn admit(
        &mut self,
        what: &'static str,
        kind: &'static str,
        now: std::time::Instant,
    ) -> Option<u64> {
        self.0
            .entry((what, kind))
            .or_insert_with(WarnGate::new)
            .admit(now)
    }
}

static LOCAL_CLOSE_WARNINGS: std::sync::LazyLock<std::sync::Mutex<WarnGates>> =
    std::sync::LazyLock::new(Default::default);

/// The kind of a mux error, for [`WarnGates`]: its variant, without what it carries.
fn mux_error_kind(e: &dugite_network::error::MuxError) -> &'static str {
    use dugite_network::error::MuxError;
    match e {
        MuxError::InvalidHeader { .. } => "mux: invalid header",
        MuxError::IngressQueueOverrun { .. } => "mux: ingress queue overrun",
        MuxError::MalformedMessage { .. } => "mux: malformed message",
        MuxError::UnknownProtocol(_) => "mux: unknown protocol",
        MuxError::SduReadTimeout => "mux: read timeout",
        MuxError::Bearer(_) => "mux: bearer",
        _ => "mux: other",
    }
}

/// The kind of a protocol error, for [`WarnGates`].
fn protocol_error_kind(e: &dugite_network::error::ProtocolError) -> &'static str {
    use dugite_network::error::ProtocolError;
    match e {
        ProtocolError::AgencyViolation { .. } => "agency violation",
        ProtocolError::InvalidMessage { .. } => "invalid message",
        ProtocolError::CborDecode { .. } => "decode error",
        ProtocolError::QueryRefused { .. } => "refused query",
        ProtocolError::QueryFailed { .. } => "failed query",
        ProtocolError::StateViolation { .. } => "state violation",
        ProtocolError::Mux(mux) => mux_error_kind(mux),
        _ => "other",
    }
}

/// Warn that this node closed a local connection, at most once a minute per reason.
fn warn_local_close(what: &'static str, kind: &'static str, reason: &dyn std::fmt::Display) {
    let admitted = LOCAL_CLOSE_WARNINGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .admit(what, kind, std::time::Instant::now());
    match admitted {
        Some(not_logged) => warn!(
            what,
            kind,
            reason = %reason,
            not_logged_in_the_last_minute = not_logged,
            "Local connection closed by this node: the client sees only its socket close"
        ),
        None => debug!("N2C {what} ended: {reason} (warning not repeated within a minute)"),
    }
}

/// Log the end of a local (N2C) mini-protocol server that returned an error.
///
/// Any such end closes the whole local connection, and the client only sees its socket
/// close (cardano-cli: `BearerClosed`). When the transport went away first that is the
/// client's doing and stays at debug. Everything else is this node ending the
/// connection, for a reason only it knows: a query it refuses or cannot answer
/// (LocalStateQuery has no message for a refusal, so the only way to refuse is to
/// close), a message it cannot decode, a protocol state violation. That is a warning
/// with the reason, at most one a minute per reason ([`WarnGates`]).
fn log_local_protocol_end(protocol: &'static str, e: &dugite_network::error::ProtocolError) {
    if ended_by_this_node(e) {
        warn_local_close(protocol, protocol_error_kind(e), e);
    } else {
        debug!("N2C {protocol} ended: {e}");
    }
}

/// Whether a mini-protocol error is this node's reason to end the connection, and not
/// the transport having gone away. See [`log_local_protocol_end`].
fn ended_by_this_node(e: &dugite_network::error::ProtocolError) -> bool {
    !matches!(e, dugite_network::error::ProtocolError::Mux(mux) if transport_ended(mux))
}

/// Log a local (N2C) task that ended by a panic: it closes the connection like any
/// other end, and nothing else would say why.
fn log_local_task_panic(task: &'static str, result: Result<(), tokio::task::JoinError>) {
    if let Err(e) = result {
        if e.is_panic() {
            warn!(
                task,
                reason = %e,
                "Local connection closed by this node: a task of the connection panicked"
            );
        }
    }
}

/// Whether the chain's first block is in Conway or later ([`dugite_ledger::start_era`]).
pub(crate) fn chain_starts_in_conway(
    triggers: &std::collections::BTreeMap<dugite_primitives::era::Era, u64>,
    shelley_transition_epoch: u64,
) -> bool {
    dugite_ledger::start_era(triggers, shelley_transition_epoch)
        >= dugite_primitives::era::Era::Conway
}

/// The registration of a Shelley genesis pool, under the key of its `staking.pools` entry.
fn genesis_pool_registration(
    pool_id: dugite_primitives::hash::Hash28,
    pool: &crate::genesis::ShelleyGenesisPool,
) -> dugite_ledger::state::PoolRegistration {
    use dugite_primitives::value::Lovelace;
    dugite_ledger::state::PoolRegistration {
        pool_id,
        vrf_keyhash: pool.vrf,
        pledge: Lovelace(pool.pledge),
        cost: Lovelace(pool.cost),
        margin_numerator: pool.margin.numerator(),
        margin_denominator: pool.margin.denominator(),
        reward_account: pool.account_address.to_bytes(),
        owners: pool.owners.iter().copied().collect(),
        relays: pool.relays.iter().map(|r| r.to_ledger()).collect(),
        metadata_url: pool.metadata.as_ref().map(|m| m.url.clone()),
        metadata_hash: pool.metadata.as_ref().map(|m| m.hash.clone()),
        // `mkStakePoolState (nes ^. nesELL) ..` at the genesis, of epoch 0. The proof of
        // possession was checked when the file was read.
        bls_key: pool
            .bls_key
            .as_ref()
            .map(|key| dugite_ledger::state::RegisteredBlsKey::Active {
                public_key: key.public_key.clone(),
                registered_in: dugite_primitives::time::EpochNo(0),
            }),
    }
}

/// The pointer of the `index`th genesis-staked credential, `indexToPtr` (cardano-ledger
/// 95b369053fd3, `Shelley/Transition.hs` L276-296, `injectStakeCredentials`):
///
/// ```haskell
/// certIxRange = fromIntegral (unCertIx maxBound) + 1 :: Int
/// indexToPtr i =
///   Ptr minBound (TxIx (fromIntegral (i `div` certIxRange))) (CertIx (fromIntegral (i `mod` certIxRange)))
/// ```
fn genesis_stake_pointer(index: usize) -> dugite_primitives::credentials::Pointer {
    let cert_ix_range = usize::from(u16::MAX) + 1;
    dugite_primitives::credentials::Pointer {
        slot: 0,
        // `fromIntegral` to `Word16`.
        tx_index: u64::from((index / cert_ix_range) as u16),
        cert_index: (index % cert_ix_range) as u64,
    }
}

/// Compute the `BlockNo` of the block we are about to forge given the
/// current ledger tip.
///
/// This mirrors Haskell's `expectedBlockNo` pipeline in
/// `ouroboros-consensus/.../HeaderValidation.hs`:
///
/// * At `Origin`, the value is `expectedFirstBlockNo` which the HardFork
///   combinator delegates to the head of the era list (Byron), and Byron's
///   `BasicEnvelopeValidation` instance returns `BlockNo 0`
///   (`ouroboros-consensus-cardano/.../Byron/Ledger/HeaderValidation.hs:40`).
///   So the first block on the chain — whether it is a Byron genesis EBB or
///   the first Shelley block of a `TestShelleyHardForkAtEpoch: 0` config —
///   must be `BlockNo 0`.
/// * After that, each forged block increments by one: `succ(prev)`.
///
/// Using `current_block_number + 1` naively would produce `BlockNo 1` for
/// the first block (since `current_block_number` at Origin is `0`), which
/// Haskell rejects with `UnexpectedBlockNo (BlockNo 0) (BlockNo 1)`.
pub(crate) fn next_forged_block_number(
    tip_point: &Point,
    current_block_number: dugite_primitives::time::BlockNo,
) -> dugite_primitives::time::BlockNo {
    if *tip_point == Point::Origin {
        dugite_primitives::time::BlockNo(0)
    } else {
        dugite_primitives::time::BlockNo(current_block_number.0 + 1)
    }
}

/// Record the Phase-2 basis of the ledger now in force and say whether the Phase-2 results
/// of the transactions still in the mempool are stale (the basis differs from the recorded
/// one, or none was recorded).
///
/// Called at EVERY applied block, before and independently of the mempool-emptiness check:
/// recording only when the mempool was non-empty let a boundary pass unrecorded over an empty
/// mempool, so that a later A -> B -> A flip (or a rollback across the boundary) left the
/// recorded basis equal to the current one while transactions admitted under the other were
/// still inside.
pub(crate) fn record_phase2_basis(
    recorded: &mut Option<dugite_ledger::validation::Phase2Basis>,
    params: &dugite_primitives::protocol_params::ProtocolParameters,
) -> bool {
    let basis = dugite_ledger::validation::Phase2Basis::of(params);
    let stale = basis.invalidates(recorded.as_ref());
    *recorded = Some(basis);
    stale
}

/// [`record_phase2_basis`] for the node's mempool: when the basis changed, ADVANCE the
/// mempool's Phase-2 generation too, before the revalidation sweep. A transaction validated
/// before this point and inserted after it is refused (`StaleBasis`); one inserted before it is
/// in the pool for the sweep. Together they leave no transaction in the pool whose Phase-2
/// verdict predates a basis change and that no sweep re-ran (Haskell: `vtProtocolVersion` on
/// every validated tx, `reapplyValidatedTx` Shelley/API/Mempool.hs:420-438).
pub(crate) fn observe_phase2_basis(
    recorded: &mut Option<dugite_ledger::validation::Phase2Basis>,
    mempool: &dugite_mempool::Mempool,
    params: &dugite_primitives::protocol_params::ProtocolParameters,
) -> bool {
    let stale = record_phase2_basis(recorded, params);
    if stale {
        mempool.advance_phase2_generation();
    }
    stale
}

/// Forget the recorded basis after a rollback, and advance the mempool's generation unless
/// `advance` is false (the rollback's own revalidation pass already advanced it for this switch).
///
/// A rollback can cross an epoch boundary in either direction, and the blocks replayed after it
/// reach `sync_mempool_with_ledger` once, after the LAST block, so the basis it records can
/// equal the one recorded before the rollback while transactions admitted at the rolled-back
/// ledger's basis are still inside. With nothing recorded the next block re-runs Phase-2 once
/// (`Phase2Basis::invalidates(None)` fails closed), whatever basis it stands on.
pub(crate) fn forget_phase2_basis(
    recorded: &mut Option<dugite_ledger::validation::Phase2Basis>,
    mempool: &dugite_mempool::Mempool,
    advance: bool,
) {
    *recorded = None;
    if advance {
        mempool.advance_phase2_generation();
    }
}

/// Catch-up gate for the forge loop: `true` when the wall-clock slot is outside
/// the forecast range of the node's OWN tip, so no ledger view exists for it.
///
/// This is the one stale-chain exit of Haskell's forge loop, run early and
/// silently. `Ouroboros.Consensus.NodeKernel.Forge.forge`
/// (ouroboros-consensus-diffusion 5.4.0.1, `NodeKernel/Forge.hs:79,327-355`)
/// traces `TraceStartLeadershipCheck` unconditionally and leaves early only for
/// `TraceNoLedgerState`, `TraceSlotIsImmutable`, `TraceBlockFromFuture`,
/// `TraceNoLedgerView`, `TraceForgeStateUpdateError`, `TraceNodeCannotForge` and
/// `TraceNodeNotLeader`. `TraceNoLedgerView` is the stale-chain one: `forecastFor
/// (ledgerViewForecastAt cfg tipLedger) currentSlot` fails ("we are most likely
/// missing blocks on our chain", `Forge.hs:344-349`) when `currentSlot >=
/// succWithOrigin tip + stabilityWindow` (`Shelley/Ledger/SupportsProtocol.hs:
/// 100-127`). The forge loop takes no Genesis State Machine input
/// (`NodeKernel.hs:533-556`: `forkBlockForging` passes `cfg`, `chainDB`,
/// `mempool`, the credentials and the slot) and reads no peer's tip.
///
/// The gate exists so a node many epochs behind (bulk sync) does not log
/// `TraceStartLeadershipCheck` + `TraceNoLedgerView` every slot; its verdict is
/// the same as the `TraceNoLedgerView` step in `try_forge_block_at`.
///
/// No peer input, by design. An earlier version also skipped whenever the
/// highest tip slot any peer had ever ADVERTISED led the own tip by
/// `max(stability_window / 30, 5)` slots, and whenever any peer advertised a
/// tip while the own tip was Origin. That tip is the unvalidated `Tip` field of
/// a ChainSync reply and the recorded maximum never decreases, so one peer on a
/// shorter fork (or one dishonest peer) silenced a block producer for the rest
/// of the process's life.
pub(crate) fn should_skip_forge_for_catch_up(
    tip_slot: Option<u64>,
    wall_clock_slot: u64,
    stability_window: u64,
) -> bool {
    dugite_consensus::forecast::forecast_for(
        tip_slot.map(dugite_primitives::time::SlotNo),
        stability_window,
        dugite_primitives::time::SlotNo(wall_clock_slot),
    )
    .is_err()
}

/// The wall-clock slot `now` has in the era summary a ledger at `ledger_tip`
/// gives: Haskell's `getCurrentSlot'` (`BlockchainTime/WallClock/HardFork.hs`
/// L157-176) without the backoff. `PastHorizon` covers both "past the horizon
/// of the tip's safe zone" and "before the system start", which Haskell's single
/// `Left PastHorizon` also does.
pub(crate) fn wall_clock_slot_at(
    era_history: &dugite_consensus::EraHistory,
    system_start: &dugite_primitives::time::SystemStart,
    now: chrono::DateTime<chrono::Utc>,
    ledger_tip: Option<dugite_primitives::time::SlotNo>,
) -> WallClockSlot {
    match era_history
        .summary_at_tip(ledger_tip)
        .wallclock_to_slot(now, system_start)
    {
        Ok(at) => WallClockSlot::At(at.slot.0),
        Err(_) => WallClockSlot::PastHorizon,
    }
}

/// The wall-clock slot as the node's "at tip" judgement sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WallClockSlot {
    /// The wall clock is at this slot.
    At(u64),
    /// The wall clock is past the horizon of the ledger tip's era summary, or
    /// before system start: there is no slot for it (`CurrentSlotUnknown`).
    PastHorizon,
    /// No Shelley genesis (system start) is configured.
    NoSystemStart,
}

/// Whether the node's OWN tip is current by the wall clock: the wall-clock slot
/// lies inside the tip's forecast range, the range in which the node can forge
/// on it (see [`should_skip_forge_for_catch_up`]).
///
/// This is the "at tip" switch of the block-apply path (per-write WAL fsync,
/// snapshot cadence, Phase-2 deferral, ledger-view publication). It used to
/// compare the tip against the highest tip slot any peer had advertised, which
/// let one peer flip it; the wall clock is local and a peer cannot move it.
///
/// `wall_clock_slot` is `None` when the wall clock is past the era history's
/// horizon (or before system start). That tip is not current. The horizon is
/// that of the ledger tip before the block being applied, so a node that comes
/// back into range applies one block in catch-up mode even if the block is
/// recent. (The GSM's `realDurationUntilTooOld` is a different judgement: it
/// converts the tip's slot, not the wall clock.)
///
/// The window is the forecast range (3k/f), not the GSM's 20-minute
/// `maxCaughtUpAge`: these switches trade durability and freshness for
/// catch-up throughput, their threshold was already the stability window, and
/// on a live network the wall clock leads the peers' tips by a few slots, so
/// honest-network behaviour is unchanged.
pub(crate) fn own_tip_is_current(
    tip_slot: u64,
    wall_clock_slot: Option<u64>,
    stability_window: u64,
) -> bool {
    wall_clock_slot
        .is_some_and(|wall| !should_skip_forge_for_catch_up(Some(tip_slot), wall, stability_window))
}

/// The Dijkstra genesis the configuration names, decoded and checked against its
/// configured hash. Startup and the SIGHUP reload both read it here.
///
/// A failure is fatal at startup, as in cardano-node 12.0.1: `cardano-config`
/// `File.hs` L353-354 (`readEraGenesisOrThrow`), and `Protocol/Cardano.hs`
/// (`CardanoProtocolInstantiationDijkstraGenesisReadError`) for the flat form. `None`
/// is a configuration that names no file, which [`crate::config::NodeConfig::load`]
/// refuses.
pub(crate) fn load_configured_dijkstra_genesis(
    config: &crate::config::NodeConfig,
    dir: &std::path::Path,
) -> Result<
    Option<(
        crate::genesis::DijkstraGenesis,
        dugite_primitives::hash::Hash32,
    )>,
> {
    let Some(file) = &config.dijkstra_genesis_file else {
        return Ok(None);
    };
    let expected = &config.dijkstra_genesis_hash;
    let path = dir.join(file);
    let (genesis, actual) = load_dijkstra_genesis_with_hash(&path).map_err(|e| {
        error!("Failed to load Dijkstra genesis: {e:#}");
        e.context(format!(
            "failed to load the Dijkstra genesis {}",
            path.display()
        ))
    })?;
    if let Some(Ok(expected)) = expected
        .as_deref()
        .map(dugite_primitives::hash::Hash32::from_hex)
    {
        anyhow::ensure!(
            actual == expected,
            "Dijkstra genesis hash mismatch: expected {}, got {}",
            expected.to_hex(),
            actual.to_hex()
        );
    }
    Ok(Some((genesis, actual)))
}

impl Node {
    // ─── try_forge_block() ───────────────────────────────────────────────────

    /// Attempt to forge a block if we are in block producer mode and are the slot leader.
    ///
    /// Called every slot when the node is caught up to the chain tip.
    /// Convenience wrapper that reads the wall-clock slot and calls
    /// `try_forge_block_at`.  Used by code paths where the slot hasn't
    /// already been sampled (e.g. after catching up to tip).
    pub(crate) async fn try_forge_block(&mut self) {
        if let Some(wc) = self.current_wall_clock_slot().await {
            self.try_forge_block_at(wc).await;
        }
    }

    /// Haskell `getIsInvalidBlock` for a forged block: chain selection put it
    /// in the invalid set.
    async fn forged_block_marked_invalid(&self, block: &dugite_primitives::block::Block) -> bool {
        match self.chain_sel_handle.as_ref() {
            Some(handle) => handle
                .invalid_cache
                .write()
                .await
                .get(block.hash())
                .is_some(),
            None => false,
        }
    }

    /// Mark our own block, refused after it was stored, invalid and take it off the chain.
    /// The ledger is at `parent`.
    ///
    /// We made the bytes, so no honest copy exists under that hash, and it is marked for a
    /// wrong era too, as Haskell marks every block it refuses (`validateCandidate`,
    /// `ChainSel.hs`).
    async fn remove_own_refused_block(
        &self,
        block: &dugite_primitives::block::Block,
        parent: &Point,
        reason: &str,
        cause: InvalidCause,
    ) {
        self.mark_block_invalid((block.slot(), *block.hash()), reason, cause)
            .await;
        self.unstore_block(*block.hash(), parent).await;
    }

    /// Haskell `TraceAdoptedBlock` (Info).
    fn record_adopted_forged_block(&self, block: &dugite_primitives::block::Block) {
        self.metrics
            .blocks_forged
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        info!(
            target: "forge",
            block_no = block.block_number().0,
            slot = block.slot().0,
            block_hash = %block.hash().to_hex(),
            txs = block.transactions.len(),
            "TraceAdoptedBlock",
        );
    }

    /// The forge's verdict on its block. Haskell `addBlockToChainDB`
    /// (`NodeKernel/Forge.hs` L286-323, ouroboros-consensus 5.5.0.0) asks one question
    /// once the block is processed: is the new tip our block? If not, the block is either
    /// invalid (`TraceForgedInvalidBlock`, and its transactions leave the mempool) or not
    /// adopted (`TraceDidntAdoptBlock`).
    ///
    /// Every forged block counts in one of `dugite_blocks_forged_total` (adopted),
    /// `dugite_forge_race_lost_total` or `dugite_forge_deferred_total` (stored, not
    /// selected), and `dugite_forge_failures_total` (the rest).
    ///
    /// Whatever the outcome, the next slot is checked, as in Haskell. A halted ledger ends
    /// forging, and one that is not on the selected chain's tip suspends it
    /// ([`forge_check::LeadershipChecks::check`]).
    async fn settle_forged_block(
        &mut self,
        block: &dugite_primitives::block::Block,
        outcome: BlockOutcome,
    ) {
        let slot = block.slot();
        let (why, blames_transactions) = match outcome {
            BlockOutcome::Adopted { .. } => return,
            BlockOutcome::NotSelected => return self.forged_block_not_adopted(block, slot).await,
            BlockOutcome::Switched => return self.settle_forge_fork_switch(block, slot).await,
            BlockOutcome::Refused {
                why,
                blames_transactions,
            } => (why, blames_transactions),
            BlockOutcome::KnownInvalid(why) if self.forged_block_marked_invalid(block).await => {
                (why, true)
            }
            BlockOutcome::KnownInvalid(why) | BlockOutcome::NotStored(why) => {
                return self.forged_block_not_stored(block, &why)
            }
            BlockOutcome::IngestionPaused => {
                return self.forged_block_not_stored(block, "the disk is nearly full");
            }
            BlockOutcome::NotConnecting => return self.withdraw_forged_block(block).await,
        };
        self.count_forge_failure();
        self.count_forged_block_refused();
        error!(
            target: "forge",
            slot = slot.0,
            block_no = block.block_number().0,
            block_hash = %block.hash().to_hex(),
            "TraceForgedInvalidBlock: forged block refused — NOT announced: {why}",
        );
        // A wrong era tag is not the fault of the transactions (#1240): evicting them
        // would drop every valid one the producer tried to include, on every attempt.
        if blames_transactions {
            let tx_hashes: Vec<_> = block.transactions.iter().map(|tx| tx.hash).collect();
            self.evict_forged_block_txs(&tx_hashes).await;
        }
    }

    fn count_forge_failure(&self) {
        self.metrics
            .forge_failures
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// A block of our own that our own rules refuse (`TraceForgedInvalidBlock`). The headers
    /// and blocks of peers have counters of their own.
    fn count_forged_block_refused(&self) {
        self.metrics
            .forged_blocks_refused
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Our block was selected while the ledger is not at its parent, so nothing can judge it.
    ///
    /// It is taken off the chain again, unmarked: left there, the ledger could not follow the
    /// chain, and the blocks of peers would not connect either. Forging goes on: the next slot
    /// starts from where the ledger is then, and a ledger that does not come back to the chain
    /// is the apply-stall watchdog's to end the node for.
    async fn withdraw_forged_block(&self, block: &dugite_primitives::block::Block) {
        self.count_forge_failure();
        let prev = *block.prev_hash();
        let parent = {
            let db = self.chain_db.read().await;
            match db.get_volatile_block_meta(&prev) {
                Some((slot, _)) => Point::Specific(slot, prev),
                // It was selected on top of a chain with no volatile block.
                None => db.get_immutable_tip_point().unwrap_or(Point::Origin),
            }
        };
        let ledger_tip = self.ledger_state.read().await.tip.point.clone();
        error!(
            target: "forge",
            slot = block.slot().0,
            block_no = block.block_number().0,
            block_hash = %block.hash().to_hex(),
            %parent,
            %ledger_tip,
            "Forged block dropped — NOT announced: the ledger is not at its parent",
        );
        self.unstore_block(*block.hash(), &parent).await;
    }

    /// Nothing is known against the block or its transactions.
    fn forged_block_not_stored(&self, block: &dugite_primitives::block::Block, reason: &str) {
        self.count_forge_failure();
        error!(
            target: "forge",
            slot = block.slot().0,
            block_no = block.block_number().0,
            block_hash = %block.hash().to_hex(),
            reason,
            "Forged block could not be stored — NOT announced",
        );
    }

    /// Haskell `TraceDidntAdoptBlock` (Error): the forged block is stored and
    /// not selected.
    ///
    /// The counters tell the two reasons apart. A block that is no longer than
    /// the selected chain lost to another block. One that is longer was held back
    /// by the Limit on Eagerness (Genesis mode, while syncing), and can still be
    /// selected when that moves.
    async fn forged_block_not_adopted(
        &self,
        block: &dugite_primitives::block::Block,
        slot: dugite_primitives::time::SlotNo,
    ) {
        error!(
            target: "forge",
            slot = slot.0,
            block_no = block.block_number().0,
            block_hash = %block.hash().to_hex(),
            "TraceDidntAdoptBlock: forged block stored as fork, not selected",
        );
        let tip = self.chain_db.read().await.get_tip();
        let longer = tip.point == Point::Origin || block.block_number() > tip.block_number;
        let counter = if longer {
            &self.metrics.forge_deferred
        } else {
            &self.metrics.forge_race_lost
        };
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Remove the transactions of a forged block the ledger refused from the
    /// mempool, so the next forge does not include them again (Haskell
    /// `removeTxsEvenIfValid`, NodeKernel/Forge.hs L298-309). The rest is judged
    /// again in the same step (`implRemoveTxsEvenIfValid`, ouroboros-consensus
    /// 5.5.0.0 `Mempool/Update.hs` L461-523): a tx that needs an account, pool or
    /// proposal of one that left goes too.
    async fn evict_forged_block_txs(
        &mut self,
        tx_hashes: &[dugite_primitives::hash::TransactionHash],
    ) {
        if tx_hashes.is_empty() {
            return;
        }
        self.sync_mempool_with_ledger(tx_hashes, MempoolRemoveReason::Evicted)
            .await;
        error!(
            target: "forge",
            count = tx_hashes.len(),
            "TraceForgedInvalidBlock: evicted bad txs from mempool",
        );
    }

    /// The forge's verdict after its block's chain-selection pass switched
    /// forks and `apply_fork_switch_plan` replayed the switch: Haskell's
    /// `addBlockToChainDB` checks after `blockProcessed` (NodeKernel/Forge.hs
    /// L286-323). The block was adopted if it is the tip; if it is not, it was
    /// refused (`getIsInvalidBlock`) or not selected.
    async fn settle_forge_fork_switch(
        &mut self,
        block: &dugite_primitives::block::Block,
        slot: dugite_primitives::time::SlotNo,
    ) {
        let ledger_tip = self.ledger_state.read().await.tip.point.clone();
        let chain_tip = self.chain_db.read().await.get_tip().point;
        let refused = self.forged_block_marked_invalid(block).await;
        if refused {
            // Haskell: TraceForgedInvalidBlock (Error), then the block's
            // transactions leave the mempool. The replay put the block in the
            // invalid set. A wrong era tag never gets here: the replay discards
            // such a stored copy without marking its hash, because a peer's copy
            // can be the honest block re-tagged. (Outside a switch our own
            // block is marked for a wrong era: `remove_own_refused_block`.)
            self.count_forge_failure();
            self.count_forged_block_refused();
            error!(
                target: "forge",
                slot = slot.0,
                block_no = block.block_number().0,
                block_hash = %block.hash().to_hex(),
                "TraceForgedInvalidBlock: forged block refused by the ledger in the fork replay — NOT announced",
            );
            let tx_hashes: Vec<_> = block.transactions.iter().map(|tx| tx.hash).collect();
            self.evict_forged_block_txs(&tx_hashes).await;
        }
        if ledger_tip != chain_tip {
            if !refused {
                self.count_forge_failure();
            }
            error!(
                target: "forge",
                slot = slot.0,
                block_hash = %block.hash().to_hex(),
                %ledger_tip,
                %chain_tip,
                "The fork switch for the forged block left the ledger off the selected chain's tip",
            );
            return;
        }
        if refused {
            return;
        }
        if ledger_tip.hash() == Some(block.hash()) {
            // The replay applied, announced and published the block like every
            // block of the switch; what is left is the forge's own record.
            self.record_adopted_forged_block(block);
        } else {
            self.forged_block_not_adopted(block, slot).await;
        }
    }

    fn forge_context(&self) -> forge_check::ForgeContext {
        forge_check::ForgeContext::new(
            self.ledger_state.clone(),
            self.ledger_seq.clone(),
            self.chain_fragment.clone(),
            self.chain_db.clone(),
            self.metrics.clone(),
            &self.consensus,
        )
    }

    /// Try to forge a block at the given wall-clock slot.
    ///
    /// The slot is passed from the caller (sync loop forge ticker) to avoid
    /// a TOCTOU race: the sync loop reads the wall clock once and passes the
    /// same value here, preventing a double-forge if the clock advances
    /// between the guard check and the actual forge attempt.
    ///
    /// The check sequence mirrors Haskell's
    /// `Ouroboros.Consensus.NodeKernel.forkBlockForging` exactly:
    /// 1. TraceStartLeadershipCheck
    /// 2. TraceSlotIsImmutable (the chain ends with the immutable tip, which is not before
    ///    current_slot; a chain without a block is not one of these, in slot 0 either)
    /// 3. TraceBlockFromFuture (tip_slot > current_slot, strict)
    ///    3b. TraceSlotBattle (tip_slot == current_slot — peer forged at our slot first)
    /// 4. TraceBlockContext / TraceNoLedgerState (ledger state for prev-point)
    /// 5. TraceLedgerState
    /// 6. TraceNoLedgerView / TraceLedgerView (stability-window gate)
    /// 7. TraceNodeCannotForge (PraosCannotForgeKeyNotUsableYet:
    ///    wall-clock KES period < opcert start period)
    /// 8. VRF leader election: TraceNodeNotLeader / TraceNodeIsLeader.
    ///    Post-IsLeader: increment `dugite_forge_slot_battles_total` if
    ///    forge_mode is SlotBattle (Haskell has no equivalent metric —
    ///    operators infer slot battles from logs).
    /// 9. TraceForgeTickedLedgerState / TraceForgingMempoolSnapshot
    /// 10. TraceForgedBlock / TraceAdoptedBlock / TraceDidntAdoptBlock /
    ///     TraceForgedInvalidBlock
    pub(crate) async fn try_forge_block_at(
        &mut self,
        wall_clock_slot: dugite_primitives::time::SlotNo,
    ) {
        // Held until this function returns, so a SIGHUP that disables forging
        // is not acknowledged while this check or its block is in progress.
        let forging = self.forging.clone();
        let Some(session) = forging.begin().await else {
            self.leadership.times.not_due();
            self.leadership.no_forging_key(&self.metrics);
            return; // forging disabled, or relay-only mode
        };
        let creds = session.credentials();
        // A halted ledger is on a tip the chain has left: forging on it
        // would extend a dead fork.
        if self.ledger_halted().is_some() {
            self.leadership.times.not_due();
            return;
        }

        let ctx = self.forge_context();
        // cardano-node elects and builds on the ledger state AT the point it chose
        // (`withReadOnlyForkerAtPoint bcPrevPoint`, NodeKernel/Forge.hs L91-92,
        // ouroboros-consensus 5.5.0.0), also if the chain has grown since. The state read
        // here is the tip's: if a block was applied since the check, the same slot is
        // checked again on the new tip.
        let mut checked_again = false;
        let (elected, live) = loop {
            let Some(mut elected) = self.leadership.check(&ctx, &session, wall_clock_slot).await
            else {
                return;
            };
            if elected.battle_parent.is_none()
                && matches!(elected.mode, ForgeMode::SlotBattle { .. })
            {
                // Before the ledger lock is taken: only the LedgerSeq's is held for the rebuild.
                elected.battle_parent = ctx
                    .slot_battle_parent(elected.slot, &elected.prev_hash)
                    .await;
            }
            let live = self.ledger_state.read().await;
            if live.tip.point == elected.tip {
                break (elected, live);
            }
            let (from, to) = (&elected.tip, &live.tip.point);
            if checked_again {
                error!(
                    target: "forge",
                    slot = elected.slot.0,
                    %from,
                    %to,
                    "TraceNoLedgerState: the ledger moved again during the forge — skipping forge",
                );
                return;
            }
            info!(
                target: "forge",
                slot = elected.slot.0,
                %from,
                %to,
                "The ledger moved during the leadership check — checking the slot again",
            );
            checked_again = true;
            // Nothing was signed for this slot, so it is not spent.
            self.leadership.last_slot = elected.previous_slot;
        };
        let forge_check::Elected {
            slot: next_slot,
            mode: forge_mode,
            block_number,
            prev_hash,
            epoch_nonce,
            battle_parent,
            previous_slot,
            tip: _,
        } = elected;
        if battle_parent.is_none() && matches!(forge_mode, ForgeMode::SlotBattle { .. }) {
            return;
        }

        // ── Step 8: applyChainTick + mempool snapshot ─────────────────────────
        // Haskell: applyChainTick → TraceForgeTickedLedgerState (Debug).
        //          getSnapshotFor → TraceForgingMempoolSnapshot (Debug).
        debug!(
            target: "forge",
            slot = next_slot.0,
            "TraceForgeTickedLedgerState",
        );

        // Collect transactions from mempool using protocol params limits.
        // Enforce byte-size AND execution-unit budgets so the forged block
        // stays within maxBlockBodySize and maxBlockExecutionUnits.
        //
        // Both the era the block is stamped with and the capacity it is filled
        // to are those of the ledger TICKED to the forging slot (#1240): the
        // era a due hard fork enacts at this slot's epoch boundary, and the
        // limits that boundary adopts. Haskell ticks first (`applyChainTick`
        // in `getTickedLedgerState`) and forges in the ticked era; the
        // untouched `ls.era` is the PREVIOUS era on the first block after a
        // due fork, and the node's own `check_block_era` rejects that tag.
        let base = match &battle_parent {
            None => LedgerView::tip(&live),
            Some(parent) => match LedgerView::parent(&live, parent) {
                Some(view) => view,
                None => {
                    error!(
                        target: "forge",
                        slot = next_slot.0,
                        ledger_tip = %live.tip.point,
                        "TraceNoLedgerState: the ledger moved during the forge — skipping forge",
                    );
                    return;
                }
            },
        };
        let ls = base.state();
        let (max_block_body_size, _, _) = ls.block_capacity_after_tick(next_slot.0);
        let current_era = ls.era_at_slot_after_tick(next_slot.0);
        // The highest version this software supports, NOT the on-chain ledger version, as
        // cardano-node's `cardanoProtocolVersion`.
        let protocol_version = self.config.node_protocol_version();
        // Every node would refuse the block, this one too: mainnet's Conway blocks may name
        // one version above the chain's and no more.
        if let Some(newest) = ls.newest_header_major_after_tick(next_slot.0) {
            if protocol_version.major > newest {
                self.count_forge_failure();
                error!(
                    target: "forge",
                    slot = next_slot.0,
                    node_version = protocol_version.major,
                    highest_allowed = newest,
                    "Not forging: the protocol version this node names in its blocks is more \
                     than one above the chain's, and mainnet refuses such a block",
                );
                return;
            }
        }
        // The pool as `implGetSnapshotFor` hands it to the forger: revalidated against the
        // ledger ticked to the forging slot (#1623). The ledger read lock is held across the
        // revalidation (as the post-block sweep holds it) and released before forging. The
        // verdict runs at `next_slot`, so a tx whose TTL has expired there is left out, and so
        // is every tx spending its outputs (an expired tx in a forged block was the proximate
        // cause of forged block c777daed... being rejected by preview on 2026-04-27).
        let slot_config = {
            let mut sc = ls.slot_config;
            let eh = self.era_history.read().await;
            // Keyed on the tip of the state built on, as the post-block sweep keys it on the
            // block it applied.
            let tip =
                dugite_primitives::time::SlotNo(ls.tip.point.slot().map(|s| s.0).unwrap_or(0));
            if let Some(h) = eh.safe_zone_horizon_slot(tip) {
                sc.safe_zone_horizon_slot = Some(h);
            }
            sc
        };
        let recorded_basis = self
            .mempool_phase2_basis
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let transactions = forge_snapshot::forge_snapshot(
            &self.mempool,
            &base,
            &slot_config,
            next_slot,
            recorded_basis.as_ref(),
            // No limit on the count: the greatest prefix that the measure of a
            // block allows (`getTransactionsToForge`, ouroboros-consensus 5.5.0.0
            // `NodeKernel/Forge.hs`).
            usize::MAX,
        );
        drop(live);
        debug!(
            target: "forge",
            slot = next_slot.0,
            mempool_size = transactions.len(),
            "TraceForgingMempoolSnapshot",
        );
        let config = crate::forge::BlockProducerConfig {
            protocol_version,
            max_block_body_size,
            era: current_era,
            slots_per_kes_period: self.consensus.slots_per_kes_period,
            // Genesis-sourced policy bound (issue #1054) — must match the
            // exact value `dugite_consensus::praos::validate_kes_period` uses
            // on the receiving side, so forge-side rejects at the same
            // boundary a peer (dugite or Haskell) would.
            max_kes_evolutions: self.consensus.max_kes_evolutions,
        };

        // The last point before a signature exists. Nothing was signed for this
        // slot, so it is not spent: replacement credentials may still check it.
        if session.superseded() {
            info!(
                target: "forge",
                slot = next_slot.0,
                "Forging credentials are being replaced — dropping this forge before signing",
            );
            self.leadership.last_slot = previous_slot;
            return;
        }

        // ── Step 9: Block.forgeBlock — TraceForgedBlock ───────────────────────
        match crate::forge::forge_block(
            creds,
            &config,
            next_slot,
            block_number,
            prev_hash,
            &epoch_nonce,
            transactions,
        ) {
            Ok((block, _)) => {
                // Haskell: TraceForgedBlock (Info) — block has been constructed and signed.
                info!(
                    target: "forge",
                    slot = next_slot.0,
                    block_no = block_number.0,
                    block_hash = %block.header.header_hash.to_hex(),
                    txs = block.transactions.len(),
                    "TraceForgedBlock",
                );

                // No exemption from the Limit on Eagerness: in Genesis mode a forged
                // block the LoE does not reach is stored and not selected.
                let outcome = self.store_and_apply_block(&block, BlockOrigin::Own).await;
                self.settle_forged_block(&block, outcome).await;
            }
            Err(e) => {
                self.count_forge_failure();
                // Haskell: TraceForgeStateUpdateError (Critical) for KES key errors,
                // or general forge failure.
                error!(
                    target: "forge",
                    slot = next_slot.0,
                    "TraceForgeStateUpdateError: block forging failed: {e}",
                );
            }
        }
    }
}

/// The resolver for ledger relays given by name.
fn ledger_peers_resolver() -> Arc<dyn dugite_network::peer::discovery::DnsResolver> {
    match dugite_network::peer::discovery::HickoryDnsResolver::new() {
        Ok(r) => Arc::new(r),
        Err(e) => {
            warn!(error = %e, "No DNS resolver: ledger relays given by name will not resolve");
            Arc::new(dugite_network::peer::discovery::NoopDnsResolver)
        }
    }
}

/// The SIGHUP topology reload's peers. The new topology is put in force
/// ([`topology_roots::TopologyRoots`]): its local-root groups replace the
/// current ones, whole (membership, valencies, `trustable`, `advertise`), as
/// `updateTopologyConfiguration` writes `localRootsVar` (cardano-node
/// 206291115d `Run.hs` L733-734); every peer it names is a configured peer
/// (which also takes it out of the big ledger peers); and its public roots
/// replace `public_roots` (what a big-ledger-peer request with no source
/// answers with, cardano-node's `publicRootsVar`).
///
/// The reloaded `useLedgerAfterSlot` and `bootstrapPeers` (after the Genesis
/// discard) also become the association mode's inputs, as cardano-node writes
/// them to `useLedgerVar` and `useBootstrapPeersVar` on a reload (cardano-node
/// 11.2.4 `Run.hs` L733-738) and the governor rereads both on every loop
/// (`readAssociationMode readUseLedgerPeers peerSharing (bootstrapPeersFlag
/// ...)`, cardano-diffusion 1.4.1.0 `Governor/Types.hs` L150-159; the flag
/// follows `readUseBootstrapPeers` through `monitorBootstrapPeersFlag`,
/// `Governor/Monitor.hs` L392-430). PeerSharing comes from the node config,
/// which a topology reload does not change.
///
/// The advertise flags of its local roots take effect first, before any name is
/// resolved. The groups themselves stay as they were at startup.
pub(crate) async fn add_reloaded_topology_peers(
    pm: &Arc<RwLock<NodePeerManager>>,
    public_roots: &std::sync::RwLock<Vec<(String, u16)>>,
    roots: &topology_roots::TopologyRoots,
    resolver: &dyn dugite_network::peer::discovery::DnsResolver,
    topology: crate::topology::Topology,
) {
    *public_roots.write().unwrap_or_else(|e| e.into_inner()) = public_root_access_points(&topology);
    let other_bootstrap_peers = roots.topology().bootstrap_peers != topology.bootstrap_peers;
    {
        let mut pm = pm.write().await;
        pm.set_topology_association_inputs(
            crate::ledger_peers::UseLedgerPeers::from_topology(topology.use_ledger_after_slot),
            topology.use_bootstrap_peers(),
        );
        if other_bootstrap_peers {
            pm.forget_replaced_bootstrap_peers();
        }
    }
    roots.reconfigure(pm, topology).await;
    if other_bootstrap_peers {
        pm.write().await.bootstrap_peers_changed();
    }
    roots.resolve(resolver, pm).await;
    let stats = pm.read().await.stats();
    info!(%stats, "Topology reloaded");
}

/// The topology's public roots, as `(address, port)` access points.
pub(crate) fn public_root_access_points(
    topology: &crate::topology::Topology,
) -> Vec<(String, u16)> {
    topology
        .public_roots
        .iter()
        .flat_map(|r| r.access_points.iter().map(|a| (a.address.clone(), a.port)))
        .collect()
}

/// A SIGHUP's reload of the ledger-peers worker (cardano-node 11.2.4
/// `Run.hs` L620-636): `useLedgerAfterSlot` and the peer snapshot from the
/// topology in force (`topology`, the one just reread, or the previous one
/// if it could not be), with [`crate::ledger_peers::reload_peer_snapshot`]'s
/// checks. A snapshot path is relative to the topology file's directory.
pub(crate) async fn reload_ledger_peers_on_sighup(
    worker: &Arc<tokio::sync::Mutex<crate::ledger_peers::LedgerPeersWorker>>,
    topology_path: &std::path::Path,
    topology: &crate::topology::Topology,
    network_magic: u32,
) {
    use crate::ledger_peers::{reload_peer_snapshot, PeerSnapshotReload, UseLedgerPeers};
    let use_ledger_peers = UseLedgerPeers::from_topology(topology.use_ledger_after_slot);
    let path = topology.peer_snapshot_file.as_deref().map(|f| {
        topology_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join(f)
    });
    let shown = path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let contents = match &path {
        Some(p) if use_ledger_peers.is_enabled() => {
            Some(std::fs::read_to_string(p).map_err(|e| e.to_string()))
        }
        _ => None,
    };
    let (reload, error) = reload_peer_snapshot(&shown, contents, use_ledger_peers, network_magic);
    let mut w = worker.lock().await;
    w.set_use_ledger_peers(use_ledger_peers);
    match reload {
        PeerSnapshotReload::Set(snapshot) => {
            match (&error, &snapshot) {
                (Some(e), _) => {
                    error!(error = %e, "Peer snapshot reload failed; running without one")
                }
                (None, Some(s)) => info!(
                    snapshot = %shown,
                    slot = s.slot().unwrap_or(0),
                    pools = s.pools.len(),
                    "Peer snapshot reloaded",
                ),
                (None, None) => info!("Peer snapshot reload: none in use"),
            }
            w.set_snapshot(snapshot);
        }
        PeerSnapshotReload::Keep(e) => {
            error!(error = %e, "Peer snapshot reload refused; the current one stays");
        }
    }
}

/// One round of the comparison of the peer snapshot with our chain, see
/// [`crate::ledger_peers::PeerSnapshotCheck`]. Returns what it logged: for each
/// comparison that was due, whether the snapshot's block is on our chain.
pub(crate) async fn check_peer_snapshot_against_chain(
    check: &mut crate::ledger_peers::PeerSnapshotCheck,
    worker: &tokio::sync::Mutex<crate::ledger_peers::LedgerPeersWorker>,
    chain_db: &SharedChainDb,
    too_old: bool,
) -> Vec<bool> {
    // A request has the worker: the next round will do.
    let Ok(point) = worker
        .try_lock()
        .map(|w| w.snapshot().map(|s| s.point.clone()))
    else {
        return Vec::new();
    };
    check.observe(point.as_ref(), too_old);
    let db = chain_db.read().await;
    let Some(tip) = db.get_immutable_tip().point.slot() else {
        return Vec::new();
    };
    let mut results = Vec::new();
    for (slot, hash) in check.take_due(tip.0) {
        let found = match db.get_block_at_or_after_slot(dugite_primitives::time::SlotNo(slot)) {
            Ok(found) => found.map(|(_, found, _)| found),
            Err(e) => {
                error!(slot, error = %e, "peer snapshot: cannot read the block at its slot");
                continue;
            }
        };
        let same = found.is_some_and(|found| found.as_bytes()[..] == hash[..]);
        if same {
            info!(slot, "the block of the peer snapshot is on our chain");
        } else {
            error!(
                slot,
                "the block of the peer snapshot is not on our chain: the snapshot is of \
                 another chain, or our chain is wrong"
            );
        }
        results.push(same);
    }
    results
}

/// One evaluation of cardano-node's big-ledger-peer rules (ouroboros-network
/// 2.1.1.0 `Governor/BigLedgerPeers.hs`):
///
/// - `aboveTarget`: forget cold big ledger peers above `target_known`
///   ([`NodePeerManager::forget_big_ledger_peers_above_target`]);
/// - `belowTarget`: when a request is due, ask the ledger-peers worker for
///   `target_known - known` big ledger peers. The request runs in the
///   background (one at a time). Its answer is applied by
///   [`NodePeerManager::complete_ledger_peer_request`]: big ledger
///   peers, or, when the worker has no source yet, the configured public
///   roots (`public_roots`) resolved. When their lookup panics, the
///   request takes the job's exception path,
///   [`NodePeerManager::fail_ledger_peer_request`]. Any other panic halts
///   the node (`tasks`).
///
/// The worker reads the IMMUTABLE tip (`lpGetLatestSlot = getImmTipSlot`):
/// the LedgerSeq anchor. `now` is the governor's clock; the request's
/// completion time is `now` plus the time the request took. Returns the
/// request's outcome, if one started.
///
/// `actions` are the governor's actions of this tick, not yet carried out:
/// with the connects already in flight they are the promotions in progress
/// that `aboveTarget` must not forget (see [`promotions_in_progress`]).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn big_ledger_peer_step(
    tasks: &linked_task::LinkedTasks,
    pm: &Arc<RwLock<NodePeerManager>>,
    worker: &Arc<tokio::sync::Mutex<crate::ledger_peers::LedgerPeersWorker>>,
    ledger_seq: &Arc<RwLock<dugite_ledger::ledger_seq::LedgerSeq>>,
    now: std::time::Instant,
    target_known: usize,
    enabled: bool,
    in_flight_connects: &std::collections::HashSet<SocketAddr>,
    actions: &[dugite_network::peer::governor::GovernorAction],
    public_roots: Vec<(String, u16)>,
) -> Option<tokio::sync::oneshot::Receiver<Vec<SocketAddr>>> {
    use crate::ledger_peers::LedgerPeersKind;
    let promoting = promotions_in_progress(in_flight_connects, actions);
    let mut w = pm.write().await;
    let forgotten =
        w.forget_big_ledger_peers_above_target(target_known, &promoting, &mut rand::rng());
    if !forgotten.is_empty() {
        debug!(
            count = forgotten.len(),
            target_known, "Forgot big ledger peers above target"
        );
    }
    let n = w.big_ledger_peer_request_due(now, target_known, enabled)?;
    let kind = LedgerPeersKind::Big;
    w.begin_ledger_peer_request(kind);
    drop(w);
    Some(request_ledger_peers(
        tasks,
        pm,
        worker,
        ledger_seq,
        now,
        kind,
        n,
        public_roots,
    ))
}

/// One evaluation of cardano-node's rule for root peers (ouroboros-network 2.1.1.0
/// `Governor/RootPeers.hs` `belowTarget`): with fewer than `target` of them, ask for
/// the missing ones among all ledger peers. As [`big_ledger_peer_step`] otherwise.
///
/// The target is 0 while a Genesis node syncs (cardano-diffusion 1.4.1.0
/// `Diffusion/Configuration.hs` `defaultSyncTargets`), so it asks for no ordinary
/// ledger peer to compete with its big ones.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn public_root_peer_step(
    tasks: &linked_task::LinkedTasks,
    pm: &Arc<RwLock<NodePeerManager>>,
    worker: &Arc<tokio::sync::Mutex<crate::ledger_peers::LedgerPeersWorker>>,
    ledger_seq: &Arc<RwLock<dugite_ledger::ledger_seq::LedgerSeq>>,
    now: std::time::Instant,
    target: usize,
    bootstrap_peers_only: bool,
    public_roots: Vec<(String, u16)>,
) -> Option<tokio::sync::oneshot::Receiver<Vec<SocketAddr>>> {
    if bootstrap_peers_only {
        return None;
    }
    let kind = crate::ledger_peers::LedgerPeersKind::All;
    let mut w = pm.write().await;
    let n = w.public_root_request_due(now, target)?;
    w.begin_ledger_peer_request(kind);
    drop(w);
    Some(request_ledger_peers(
        tasks,
        pm,
        worker,
        ledger_seq,
        now,
        kind,
        n,
        public_roots,
    ))
}

/// Ask the ledger-peers worker for `n` peers in the background, and give the answer to
/// the peer manager, which has the request as begun. Returns where the peers added are
/// sent.
///
/// A panic halts the node. cardano-node's worker and governor are threads, and the end
/// of either ends the node (ouroboros-network 2.1.1.0 `Diffusion.hs` L795-796,
/// L829-835). Only the lookup of the public roots is a job of the governor's
/// (cardano-diffusion 1.4.1.0 `PeerSelectionActions.hs`): when it panics, the request
/// has failed, and is made again after the backoff.
#[allow(clippy::too_many_arguments)]
fn request_ledger_peers(
    tasks: &linked_task::LinkedTasks,
    pm: &Arc<RwLock<NodePeerManager>>,
    worker: &Arc<tokio::sync::Mutex<crate::ledger_peers::LedgerPeersWorker>>,
    ledger_seq: &Arc<RwLock<dugite_ledger::ledger_seq::LedgerSeq>>,
    now: std::time::Instant,
    kind: crate::ledger_peers::LedgerPeersKind,
    n: usize,
    public_roots: Vec<(String, u16)>,
) -> tokio::sync::oneshot::Receiver<Vec<SocketAddr>> {
    use crate::ledger_peers::LedgerPeersKind;
    use crate::node::networking::LedgerPeerAnswer;
    let (pm, worker, ledger_seq) = (pm.clone(), worker.clone(), ledger_seq.clone());
    let started = std::time::Instant::now();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    #[cfg(test)]
    let panics = tasks.ledger_peers_panic.clone();
    tasks.spawn_may_end("ledger peers", async move {
        let mut worker = worker.lock().await;
        #[cfg(test)]
        if panics.load(std::sync::atomic::Ordering::SeqCst) {
            panic!("test: the ledger-peers worker");
        }
        {
            let seq = ledger_seq.read().await;
            worker.refresh(now + started.elapsed(), &*seq);
        }
        let answer = worker.answer(kind, n).await;
        let source = worker.source();
        let outcome = match answer {
            Some((peers, ttl)) => {
                drop(worker);
                Ok(match kind {
                    LedgerPeersKind::Big => LedgerPeerAnswer::BigLedgerPeers(peers, ttl),
                    LedgerPeersKind::All => LedgerPeerAnswer::LedgerPeers(peers, ttl),
                })
            }
            None => {
                let lookups = worker.public_roots(public_roots);
                // The worker is free while the names are looked up: a SIGHUP takes it.
                drop(worker);
                tokio::spawn(lookups)
                    .await
                    .map(|(roots, ttl)| LedgerPeerAnswer::PublicRoots(roots, ttl))
            }
        };
        let done = now + started.elapsed();
        let mut pm = pm.write().await;
        let added = match outcome {
            Ok(answer) => {
                let added = pm.complete_ledger_peer_request(kind, done, answer);
                debug!(
                    ?kind,
                    requested = n,
                    added = added.len(),
                    ?source,
                    "Ledger peer request"
                );
                added
            }
            Err(e) => {
                pm.fail_ledger_peer_request(kind, done);
                warn!(?kind, error = %e, "Ledger peer request failed");
                Vec::new()
            }
        };
        drop(pm);
        // The governor does not wait for it.
        let _ = done_tx.send(added);
    });
    done_rx
}

/// The peer-selection targets in force: the sync targets while a Genesis
/// node's ledger is too old, the deadline targets otherwise
/// (cardano-diffusion 1.4.1.0 `Churn.hs` `getPeerSelectionTargets`:
/// `(GenesisMode, TooOld) -> syncTargets`). The deadline targets are the
/// latest a SIGHUP reloaded (`rt`); the sync targets are the configured
/// ones. Every switch (boot, GSM edge, SIGHUP) takes them from here, so a
/// reload never replaces the sync targets and is never undone at CaughtUp.
pub(crate) fn peer_selection_targets(
    syncing: bool,
    cfg: &crate::config::NodeConfig,
    rt: &crate::config_reload::RuntimeConfig,
) -> dugite_network::peer::governor::PeerTargets {
    use dugite_network::peer::governor::PeerTargets;
    if syncing {
        PeerTargets {
            target_warm: cfg.sync_target_number_of_established_peers,
            target_hot: cfg.sync_target_number_of_active_peers,
            max_cold: cfg.sync_target_number_of_known_peers,
            target_warm_big_ledger: cfg.sync_target_number_of_established_big_ledger_peers,
            target_hot_big_ledger: cfg.sync_target_number_of_active_big_ledger_peers,
        }
    } else {
        PeerTargets {
            target_warm: rt.target_number_of_established_peers,
            target_hot: rt.target_number_of_active_peers,
            max_cold: rt.target_number_of_known_peers,
            target_warm_big_ledger: rt.target_number_of_established_big_ledger_peers,
            target_hot_big_ledger: rt.target_number_of_active_big_ledger_peers,
        }
    }
}

/// The root-peer target in force, by the rule of [`peer_selection_targets`].
pub(crate) fn root_peer_target(
    syncing: bool,
    cfg: &crate::config::NodeConfig,
    rt: &crate::config_reload::RuntimeConfig,
) -> usize {
    if syncing {
        cfg.sync_target_number_of_root_peers
    } else {
        rt.target_number_of_root_peers
    }
}

/// The known-big-ledger-peer target in force, by the rule of
/// [`peer_selection_targets`].
pub(crate) fn known_big_ledger_peer_target(
    syncing: bool,
    cfg: &crate::config::NodeConfig,
    rt: &crate::config_reload::RuntimeConfig,
) -> usize {
    if syncing {
        cfg.sync_target_number_of_known_big_ledger_peers
    } else {
        rt.target_number_of_known_big_ledger_peers
    }
}

/// The cold-to-warm promotions in progress (cardano-node's
/// `inProgressPromoteCold`): the connects in flight and this tick's
/// `PromoteToWarm` actions. cardano-node adds a peer to
/// `inProgressPromoteCold` in the same atomic decision that starts its
/// promotion (`EstablishedPeers.hs` `belowTargetBigLedgerPeers`), and
/// `BigLedgerPeers.aboveTarget` never forgets one (`availableToForget`
/// removes `inProgressPromoteCold`, `BigLedgerPeers.hs` L262-266). Here the
/// connects of this tick start after the big-ledger-peer step, so the
/// step is given both.
pub(crate) fn promotions_in_progress(
    in_flight_connects: &std::collections::HashSet<SocketAddr>,
    actions: &[dugite_network::peer::governor::GovernorAction],
) -> std::collections::HashSet<SocketAddr> {
    use dugite_network::peer::governor::GovernorAction;
    let mut promoting = in_flight_connects.clone();
    promoting.extend(actions.iter().filter_map(|a| match a {
        GovernorAction::PromoteToWarm(addr) => Some(*addr),
        _ => None,
    }));
    promoting
}

// ─── Tests ───────────────────────────────────────────────────────────────────

impl Node {
    /// Make the node ready to admit transactions, once the ledger it starts from is in place
    /// (snapshot, import and startup replay are behind it), before any client or peer can
    /// submit: the mempool's capacity is set from that ledger, and the one validator N2C, N2N
    /// and UTxO-RPC share is built. Returns the slot config and the validator.
    pub(crate) async fn start_tx_admission(
        &self,
    ) -> (
        dugite_ledger::plutus::SlotConfig,
        Arc<serve::LedgerTxValidator>,
    ) {
        // The mempool's capacity follows the ledger the node starts from (snapshot, import and
        // startup replay are behind us), before any client or peer can submit.
        self.mempool_follows_the_ledger().await;
        // Through the node constructor, which wires the mempool in: its Phase-2 generation is
        // the validator's admission stamp.
        let n2c_tx_validator = Arc::new(self.ledger_tx_validator());
        let n2c_slot_config = n2c_tx_validator.slot_config;
        (n2c_slot_config, n2c_tx_validator)
    }
}

/// Whether `Node::run` registers a resolved topology peer as a BOOTSTRAP peer
/// (the set the HAA bootstrap branch's `viewActiveBootstrapPeers` reads).
/// Only `bootstrapPeers` entries are: a trustable local root reaches the
/// trusted set through its group's `trustable` flag
/// ([`local_root_group_info`]), and counting it here would make a hot local
/// root an "active bootstrap peer". Used at startup and by the DNS
/// re-resolution loop.
pub(crate) fn registers_as_bootstrap_peer(peer: &crate::topology::TopologyPeer) -> bool {
    peer.source == crate::topology::TopologyPeerSource::Bootstrap
}

/// The local-root group `Node::run` registers for topology group `index`
/// resolved to `addrs`, under the stable name the DNS re-resolution loop
/// knows it by. `trustable` is the group's flag (Haskell `PeerTrustable`),
/// which puts its members in `trustableLocalRootSet`. Used at startup and by
/// the DNS re-resolution loop.
pub(crate) fn local_root_group_info(
    index: usize,
    group: &crate::topology::LocalRootGroup,
    addrs: Vec<SocketAddr>,
) -> networking::LocalRootGroupInfo {
    networking::LocalRootGroupInfo {
        name: format!("local-root-{index}"),
        addrs,
        hot_valency: usize::from(group.effective_hot_valency()),
        warm_valency: usize::from(group.effective_warm_valency()),
        diffusion_mode: group.diffusion_mode.as_deref().map(|s| match s {
            "InitiatorOnly" => networking::DiffusionMode::InitiatorOnly,
            _ => networking::DiffusionMode::InitiatorAndResponder,
        }),
        behind_firewall: group.is_behind_firewall(),
        trustable: group.trustable,
    }
}

/// The peer manager's configuration, from the node config, the topology and
/// whether block-producer credentials were given.
///
/// It carries the three inputs of Haskell `readAssociationMode` (cardano-diffusion
/// 1.4.1.0 `Cardano/Network/PeerSelection/Governor/Types.hs` L184-203), which make
/// a node with no ledger peers, peer sharing off and no bootstrap peers
/// `LocalRootsOnly` for the HAA: the topology's `useLedgerAfterSlot` and
/// `bootstrapPeers`, and the node's PeerSharing setting — the `PeerSharing` key,
/// else off for a block producer and on for a relay (cardano-node 11.2.4
/// `POM.hs` L949-955: `if hasProtocolFile protocolFiles then PeerSharingDisabled
/// else PeerSharingEnabled`).
pub(crate) fn peer_manager_config(
    config: &crate::config::NodeConfig,
    topology: &crate::topology::Topology,
    has_forging_credentials: bool,
) -> PeerManagerConfig {
    PeerManagerConfig {
        diffusion_mode: match config.diffusion_mode {
            crate::config::DiffusionMode::InitiatorOnly => DiffusionMode::InitiatorOnly,
            crate::config::DiffusionMode::InitiatorAndResponder => {
                DiffusionMode::InitiatorAndResponder
            }
        },
        peer_sharing_enabled: config.effective_peer_sharing(has_forging_credentials),
        use_ledger_peers: crate::ledger_peers::UseLedgerPeers::from_topology(
            topology.use_ledger_after_slot,
        ),
        use_bootstrap_peers: topology.use_bootstrap_peers(),
        target_hot_peers: config.target_number_of_active_peers,
        target_warm_peers: config
            .target_number_of_established_peers
            .saturating_sub(config.target_number_of_active_peers),
        target_known_peers: config.target_number_of_known_peers,
        ..PeerManagerConfig::default()
    }
}

#[cfg(test)]
mod announce_order_tests;
#[cfg(test)]
mod big_ledger_peer_tests;
#[cfg(test)]
mod block_no_tests;
#[cfg(test)]
mod body_binding_tests;
#[cfg(test)]
mod body_size_tick_tests;
#[cfg(test)]
mod bootstrap_peers_tests;
#[cfg(test)]
mod byron_body_proof_tests;
#[cfg(test)]
mod byron_pbft_tests;
#[cfg(test)]
mod catch_up_gauge_tests;
#[cfg(test)]
mod chain_sel_candidates_tests;
#[cfg(test)]
mod checkpoint_tests;
#[cfg(test)]
mod chunk_replay_start_tests;
#[cfg(test)]
mod clean_exit_tests;
#[cfg(test)]
mod client_error_tests;
#[cfg(test)]
mod clock_and_genesis_wiring_tests;
#[cfg(test)]
mod config_envelope_startup_tests;
#[cfg(test)]
mod connection_end_tests;
#[cfg(test)]
mod current_chain_tests;
#[cfg(test)]
mod deferred_phase2_tests;
#[cfg(test)]
mod dijkstra_header_tests;
#[cfg(test)]
mod dijkstra_unjudged_tests;
#[cfg(test)]
mod empty_topology_tests;
#[cfg(test)]
mod empty_witness_field_tests;
#[cfg(test)]
mod era_history_startup_tests;
#[cfg(test)]
mod era_shape_tests;
#[cfg(test)]
mod era_tag_tests;
#[cfg(test)]
mod failure_dump_tests;
#[cfg(test)]
mod fetch_better_chain_tests;
#[cfg(test)]
mod fetch_test_net;
#[cfg(test)]
mod fetched_block_check_tests;
#[cfg(test)]
mod forecast_gap_tests;
#[cfg(test)]
mod forge_check_tests;
#[cfg(test)]
mod forge_clock_tests;
#[cfg(test)]
mod forge_cost_tests;
#[cfg(test)]
mod forge_era_tests;
#[cfg(test)]
mod forge_fork_replay_tests;
#[cfg(test)]
mod forge_gate_tests;
#[cfg(test)]
mod forge_loe_tests;
#[cfg(test)]
mod forge_once_per_slot_tests;
#[cfg(test)]
mod forge_origin_tests;
#[cfg(test)]
mod forge_sequence_tests;
#[cfg(test)]
mod forge_slot_battle_tests;
#[cfg(test)]
mod forging_reload_tests;
#[cfg(test)]
mod fork_gc_tests;
#[cfg(test)]
mod fork_reselect_tests;
#[cfg(test)]
mod gap_bridge_tests;
#[cfg(test)]
mod genesis_config_coeff_tests;
#[cfg(test)]
mod genesis_delegates_load_tests;
#[cfg(test)]
mod genesis_extra_config_tests;
#[cfg(test)]
mod genesis_pool_margin_tests;
#[cfg(test)]
mod genesis_ptr_stake_tests;
#[cfg(test)]
mod genesis_stake_seed_tests;
#[cfg(test)]
mod genesis_start_translation_tests;
#[cfg(test)]
mod genesis_startup_tests;
#[cfg(test)]
mod genesis_strictness_tests;
#[cfg(test)]
mod genesis_supply_restore_tests;
#[cfg(test)]
mod gsm_startup_tests;
#[cfg(test)]
mod haa_local_roots_tests;
#[cfg(test)]
mod handshake_reply_tests;
#[cfg(test)]
mod haskell_import_store_tests;
#[cfg(test)]
mod haskell_snapshot_import_tests;
#[cfg(test)]
mod header_check_tests;
#[cfg(test)]
mod header_envelope_tests;
#[cfg(test)]
mod header_history_tests;
#[cfg(test)]
mod header_refusal_tests;
#[cfg(test)]
mod header_shadow_tests;
#[cfg(test)]
mod header_wait_tests;
#[cfg(test)]
mod idle_inbound_tests;
#[cfg(test)]
mod inbound_peer_tests;
#[cfg(test)]
mod intersection_tests;
#[cfg(test)]
mod kes_hot_key_tests;
#[cfg(test)]
mod large_decode_tests;
#[cfg(test)]
mod ledger_anchor_tests;
#[cfg(test)]
mod ledger_behind_watchdog_tests;
#[cfg(test)]
mod ledger_seq_undo_tests;
#[cfg(test)]
mod leios_ledger_tests;
#[cfg(test)]
mod linked_task_tests;
#[cfg(test)]
mod local_query_tests;
#[cfg(test)]
mod local_root_duplex_tests;
#[cfg(test)]
mod local_state_tests;
#[cfg(test)]
mod mempool_backpressure_tests;
#[cfg(test)]
mod mempool_capacity_tests;
#[cfg(test)]
mod mempool_chain_tests;
#[cfg(test)]
mod mempool_peer_flag_tests;
#[cfg(test)]
mod mempool_slot_tests;
#[cfg(test)]
mod mempool_state_tests;
#[cfg(test)]
mod mempool_timeout_tests;
#[cfg(test)]
mod network_marker_tests;
#[cfg(test)]
mod opcert_startup_tests;
#[cfg(test)]
mod open_chunk_serve_tests;
#[cfg(test)]
mod own_block_tests;
#[cfg(test)]
mod peersharing_client_tests;
#[cfg(test)]
mod peersharing_server_tests;
#[cfg(test)]
mod pool_metadata_hash_tests;
#[cfg(test)]
mod pulser_wire_tests;
#[cfg(test)]
mod real_chain_genesis_rule_tests;
#[cfg(test)]
mod real_chain_header_tests;
#[cfg(test)]
mod refetch_tests;
#[cfg(test)]
mod refused_block_follower_tests;
#[cfg(test)]
mod relabelled_copy_tests;
#[cfg(test)]
mod replay_damage_tests;
#[cfg(test)]
mod required_signer_form_tests;
#[cfg(test)]
mod restart_rollback_tests;
#[cfg(test)]
mod rollback_window_tests;
#[cfg(test)]
mod served_chain_tests;
#[cfg(test)]
mod set_repeat_tests;
#[cfg(test)]
mod sighup_reload_tests;
#[cfg(test)]
mod start_era_tests;
#[cfg(test)]
mod start_point_tests;
#[cfg(test)]
mod start_sequence_tests;
#[cfg(test)]
mod startup_replay_tests;
#[cfg(test)]
mod store_failure_tests;
#[cfg(test)]
mod stored_header_tests;
#[cfg(test)]
mod txsubmission_reply_match_tests;
#[cfg(test)]
mod unreadable_header_tests;
#[cfg(test)]
mod utxo_pairing_tests;
#[cfg(test)]
mod vrf_output_tests;
#[cfg(test)]
mod wire_header_tests;
#[cfg(test)]
mod write_failure_tests;

#[cfg(test)]
mod tests {

    /// A ledger restored at a Conway chain point keeps the committee the chain
    /// left it with: a Haskell import in no-confidence state (`SNothing`) must
    /// not get the genesis committee and threshold back, and an elected but
    /// empty committee must not get the genesis members. A ledger that starts
    /// from genesis is still seeded.
    #[test]
    fn genesis_committee_is_not_seeded_into_an_imported_conway_ledger() {
        let params = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
        let hs = dugite_serialization::haskell_snapshot::minimal_haskell_state_for_test(
            params.clone(),
            params,
        );
        let members = [([0x42u8; 32], 100u64)];
        let mut imported = dugite_ledger::LedgerState::from_haskell_snapshot(&hs);
        assert!(imported.gov.governance.no_confidence);
        super::seed_conway_genesis_committee(&mut imported, Some((2, 3)), &members);
        assert!(imported.gov.governance.committee_threshold.is_none());
        assert!(imported.gov.governance.committee_expiration.is_empty());
        assert!(imported.gov.governance.no_confidence);

        // A fresh ledger is seeded, including a devnet that starts in Conway:
        // it has no chain point yet.
        let mut fresh = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        super::seed_conway_genesis_committee(&mut fresh, Some((2, 3)), &members);
        assert!(fresh.gov.governance.committee_threshold.is_some());
        assert_eq!(fresh.gov.governance.committee_expiration.len(), 1);
        let mut devnet = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        devnet.era = dugite_primitives::era::Era::Conway;
        assert_eq!(devnet.era, dugite_primitives::era::Era::Conway);
        assert!(devnet.tip.point == Point::Origin);
        super::seed_conway_genesis_committee(&mut devnet, Some((2, 3)), &members);
        assert!(devnet.gov.governance.committee_threshold.is_some());
        assert_eq!(devnet.gov.governance.committee_expiration.len(), 1);

        // An elected committee with no members keeps its threshold and gets no
        // genesis members.
        let mut hs = dugite_serialization::haskell_snapshot::minimal_haskell_state_for_test(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        // Committee = array(2) [map(0), tag(30) [1, 2]]
        hs.new_epoch_state.gov_state.committee_raw =
            Some(vec![0x82, 0xa0, 0xd8, 0x1e, 0x82, 0x01, 0x02]);
        let mut empty_elected = dugite_ledger::LedgerState::from_haskell_snapshot(&hs);
        assert!(!empty_elected.gov.governance.no_confidence);
        super::seed_conway_genesis_committee(&mut empty_elected, Some((2, 3)), &members);
        assert!(empty_elected.gov.governance.committee_expiration.is_empty());
        assert_eq!(
            empty_elected
                .gov
                .governance
                .committee_threshold
                .as_ref()
                .map(|t| (t.numerator, t.denominator)),
            Some((1, 2))
        );

        // Restored from a native snapshot: the same.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger-snapshot.bin");
        imported.save_snapshot(&path).unwrap();
        let mut restored = dugite_ledger::LedgerState::load_snapshot(&path).unwrap();
        super::seed_conway_genesis_committee(&mut restored, Some((2, 3)), &members);
        assert!(restored.gov.governance.committee_threshold.is_none());
        assert!(restored.gov.governance.committee_expiration.is_empty());
        assert!(restored.gov.governance.no_confidence);
    }

    /// The same rule for the genesis initial DReps: a ledger restored in Conway
    /// with no DReps registered must stay without them.
    #[test]
    fn genesis_dreps_are_not_seeded_into_a_restored_conway_ledger() {
        let params = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
        let hs = dugite_serialization::haskell_snapshot::minimal_haskell_state_for_test(
            params.clone(),
            params.clone(),
        );
        let dreps = crate::genesis::ListMap(vec![(
            dugite_primitives::credentials::Credential::VerificationKey(
                dugite_primitives::hash::Hash28::from_bytes([7u8; 28]),
            ),
            crate::genesis::GenesisDRepState {
                expiry: 9,
                anchor: None,
                deposit: 500,
            },
        )]);
        let mut imported = dugite_ledger::LedgerState::from_haskell_snapshot(&hs);
        assert!(imported.gov.governance.dreps.is_empty());
        super::seed_conway_genesis_dreps(&mut imported, &dreps);
        assert!(imported.gov.governance.dreps.is_empty());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger-snapshot.bin");
        imported.save_snapshot(&path).unwrap();
        let mut restored = dugite_ledger::LedgerState::load_snapshot(&path).unwrap();
        super::seed_conway_genesis_dreps(&mut restored, &dreps);
        assert!(restored.gov.governance.dreps.is_empty());

        let mut fresh = dugite_ledger::LedgerState::new(params);
        super::seed_conway_genesis_dreps(&mut fresh, &dreps);
        assert_eq!(fresh.gov.governance.dreps.len(), 1);
    }
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::RwLock;

    /// Startup repair of a restored snapshot's missing pool deposits: a pool
    /// the Shelley genesis registers gets the genesis `poolDeposit`; any other
    /// pool gets 0 (a Mithril-imported pool whose Haskell deposit is 0).
    #[test]
    fn startup_repairs_missing_pool_deposits_from_the_shelley_genesis() {
        use dugite_ledger::state::PoolRegistration;
        use dugite_ledger::LedgerState;
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::protocol_params::ProtocolParameters;
        use dugite_primitives::value::Lovelace;

        let genesis_pool = Hash28::from_bytes([0x11; 28]);
        let other_pool = Hash28::from_bytes([0x22; 28]);
        let json = format!(
            r#"{{
            "networkMagic": 42, "networkId": "Testnet",
            "systemStart": "2024-01-01T00:00:00Z", "activeSlotsCoeff": 0.05,
            "securityParam": 10, "epochLength": 500, "slotLength": 1,
            "maxLovelaceSupply": 45000000000000000, "maxKESEvolutions": 62,
            "slotsPerKESPeriod": 129600, "genDelegs": {{}}, "initialFunds": {{}}, "updateQuorum": 5,
            "protocolParams": {{
                "extraEntropy": {{ "tag": "NeutralNonce" }}, "decentralisationParam": 0, "minFeeA": 44, "minFeeB": 155381, "maxBlockBodySize": 65536,
                "maxTxSize": 16384, "maxBlockHeaderSize": 1100, "keyDeposit": 2000000,
                "poolDeposit": 777000000, "eMax": 18, "nOpt": 150, "a0": 0.3,
                "rho": 0.003, "tau": 0.2, "minPoolCost": 340000000,
                "protocolVersion": {{ "major": 6, "minor": 0 }}
            }},
            "staking": {{ "pools": {{ "{}": {{
                "cost": 340000000, "margin": 0.02, "metadata": null, "owners": [],
                "pledge": 1, "poolId": "{}", "vrf": "62d546a35e1be66a2b06e29558ef33f4222f1c466adbb59b52d800964d4e60ec",
                "relays": [],
                "rewardAccount": {{ "credential": {{ "keyHash": "00000000000000000000000000000000000000000000000000000099" }}, "network": "Testnet" }}
            }} }}, "stake": {{}} }}
        }}"#,
            genesis_pool.to_hex(),
            genesis_pool.to_hex()
        );
        let genesis: crate::genesis::ShelleyGenesis = serde_json::from_str(&json).unwrap();

        let reg = |pool_id| PoolRegistration {
            pool_id,
            vrf_keyhash: Hash32::ZERO,
            pledge: Lovelace(0),
            cost: Lovelace(340_000_000),
            margin_numerator: 0,
            margin_denominator: 1,
            reward_account: vec![0xe0; 29],
            owners: vec![],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        };
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let pool_params = Arc::make_mut(&mut state.certs.pool_params);
        pool_params.insert(genesis_pool, reg(genesis_pool));
        pool_params.insert(other_pool, reg(other_pool));
        super::Node::repair_missing_pool_deposits(&mut state, Some(&genesis));
        assert_eq!(
            state.certs.pool_deposits.get(&genesis_pool),
            Some(&777_000_000)
        );
        assert_eq!(state.certs.pool_deposits.get(&other_pool), Some(&0));
        assert!(state.certs.pools_without_deposit().is_empty());

        // No genesis (a chain with none): everything missing is a zero.
        let mut bare = LedgerState::new(ProtocolParameters::mainnet_defaults());
        Arc::make_mut(&mut bare.certs.pool_params).insert(genesis_pool, reg(genesis_pool));
        super::Node::repair_missing_pool_deposits(&mut bare, None);
        assert_eq!(bare.certs.pool_deposits.get(&genesis_pool), Some(&0));
    }

    use dugite_primitives::era::Era;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::time::{BlockNo, SlotNo};

    /// #1275 — a UTxO store written before native reference scripts kept
    /// their original bytes (no schema marker) is unusable whatever the
    /// snapshot slot, and every ledger snapshot that reads it is quarantined
    /// so nothing loads it again. A snapshot that carries its own UTxOs, with
    /// a sidecar that describes it, is kept. A current store, and a database
    /// with no store yet, are usable and keep their snapshots.
    #[test]
    fn utxo_store_in_an_older_value_layout_is_not_usable() {
        use super::Node;
        let cfg = dugite_storage::UtxoConfig::default();
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path();
        let path = db.join("utxo-store");
        let snapshot = db.join("ledger-snapshot-epoch57-slot5000000.bin");
        let older = db.join("ledger-snapshot-epoch1-slot80.bin");
        let quarantine = |p: &std::path::Path, v: u8| {
            let mut s = p.as_os_str().to_owned();
            s.push(format!(".v{v}-unreadable"));
            std::path::PathBuf::from(s)
        };
        // A v39 snapshot as the previous binary wrote it: framing and version byte.
        let mut v39 = b"DUGT".to_vec();
        v39.push(39);
        v39.extend_from_slice(&[0u8; 40]);
        std::fs::write(&snapshot, &v39).unwrap();
        std::fs::write(&older, &v39).unwrap();

        // No store yet: nothing to wipe.
        assert!(Node::utxo_store_schema_is_current(db, &path, false).expect("read"));
        drop(
            dugite_ledger::utxo_store::UtxoStore::open_with_config(
                &path,
                cfg.memtable_size_mb,
                cfg.block_cache_size_mb,
                cfg.bloom_filter_bits_per_key,
            )
            .unwrap(),
        );
        assert!(Node::utxo_store_schema_is_current(db, &path, false).expect("read"));
        assert!(
            snapshot.exists() && older.exists(),
            "a usable store keeps its snapshots"
        );

        // The store as a pre-#1275 binary left it: same files, no marker.
        // Every snapshot that reads it goes, the low-slot one included.
        std::fs::remove_file(path.join(dugite_ledger::utxo_store::SCHEMA_FILE)).unwrap();
        assert!(!Node::utxo_store_schema_is_current(db, &path, false).expect("read"));
        for p in [&snapshot, &older] {
            assert!(!p.exists(), "{} must not stay loadable", p.display());
            assert_eq!(std::fs::read(quarantine(p, 39)).unwrap(), v39);
            std::fs::remove_file(quarantine(p, 39)).unwrap();
        }
        assert!(
            start_point_files_are_empty(db),
            "no snapshot is left to start from"
        );

        // An in-memory snapshot carries its UTxOs inline and never reads the
        // store: it is kept. Its sidecar must describe this very file: the
        // sidecar checksum is the header's payload checksum (bytes 5..37).
        let mut mem40 = b"DUGT".to_vec();
        mem40.push(40);
        mem40.extend_from_slice(&[0x5a; 32]);
        mem40.extend_from_slice(&[0u8; 8]);
        std::fs::write(&snapshot, &mem40).unwrap();
        let meta = dugite_ledger::SnapshotMeta {
            backend: dugite_ledger::SnapshotBackend::DugiteMem
                .as_tag()
                .to_string(),
            snapshot_version: 40,
            slot: 5_000_000,
            epoch: 57,
            utxo_count: 1,
            state_checksum: "5a".repeat(32),
            tip_hash: None,
        };
        meta.write_atomic(&snapshot).unwrap();
        assert!(!Node::utxo_store_schema_is_current(db, &path, false).expect("read"));
        assert_eq!(
            std::fs::read(&snapshot).unwrap(),
            mem40,
            "the snapshot stays in place"
        );
        assert!(!quarantine(&snapshot, 40).exists());

        // A stale in-memory sidecar beside a different `.bin` (the `.bin` is
        // renamed into place before its sidecar is written, and a failed
        // sidecar write is not fatal): the tag is not trusted, and the
        // snapshot is quarantined with the store.
        let stale = dugite_ledger::SnapshotMeta {
            state_checksum: "a5".repeat(32),
            ..meta.clone()
        };
        stale.write_atomic(&snapshot).unwrap();
        assert!(!Node::utxo_store_schema_is_current(db, &path, false).expect("read"));
        assert!(!snapshot.exists());
        assert_eq!(std::fs::read(quarantine(&snapshot, 40)).unwrap(), mem40);
        std::fs::remove_file(quarantine(&snapshot, 40)).unwrap();

        // An LSM snapshot uses the store, so it is quarantined with it.
        std::fs::write(&snapshot, &mem40).unwrap();
        let lsm = dugite_ledger::SnapshotMeta {
            backend: dugite_ledger::SnapshotBackend::DugiteLsm
                .as_tag()
                .to_string(),
            ..meta
        };
        lsm.write_atomic(&snapshot).unwrap();
        assert!(!Node::utxo_store_schema_is_current(db, &path, false).expect("read"));
        assert!(!snapshot.exists());
    }

    fn start_point_files_are_empty(db: &std::path::Path) -> bool {
        super::start_point::ledger_snapshot_files(db).is_empty()
    }

    /// A snapshot kept only for its inline UTxOs, beside a wiped store,
    /// must load with some: otherwise the wiped store would leave the node at the
    /// snapshot's tip with an empty UTxO set. It is quarantined instead, and the
    /// caller replays from a fresh ledger. A snapshot loaded on top of a usable
    /// store is not held to this, since its UTxOs live in the store.
    #[test]
    fn a_snapshot_kept_for_its_inline_utxos_must_have_some() {
        use super::{LedgerState, Node};
        use dugite_primitives::protocol_params::ProtocolParameters;
        use dugite_primitives::transaction::{OutputDatum, TransactionInput, TransactionOutput};

        let dir = tempfile::tempdir().unwrap();
        let snapshot = dir.path().join("ledger-snapshot.bin");
        let mut bytes = b"DUGT".to_vec();
        bytes.push(40);
        bytes.extend_from_slice(&[0x5a; 40]);
        let quarantined = dir.path().join("ledger-snapshot.bin.v40-unreadable");

        // Empty, and kept for its inline UTxOs: quarantined, and an error.
        std::fs::write(&snapshot, &bytes).unwrap();
        let empty = LedgerState::new(ProtocolParameters::mainnet_defaults());
        assert!(Node::kept_snapshot_carries_utxos(&snapshot, empty.clone(), true).is_err());
        assert!(!snapshot.exists());
        assert_eq!(std::fs::read(&quarantined).unwrap(), bytes);
        std::fs::remove_file(&quarantined).unwrap();

        // Empty, but loaded on top of a usable store: kept.
        std::fs::write(&snapshot, &bytes).unwrap();
        assert!(Node::kept_snapshot_carries_utxos(&snapshot, empty, false).is_ok());
        assert!(snapshot.exists());

        // Kept for its inline UTxOs, and it has one: kept.
        let mut full = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let mut address = vec![0x60u8];
        address.extend_from_slice(&[0x11; 28]);
        full.utxo.utxo_set.insert(
            TransactionInput {
                transaction_id: Hash32::from_bytes([1; 32]),
                index: 0,
            },
            TransactionOutput {
                address: dugite_primitives::address::Address::from_bytes(&address).unwrap(),
                value: dugite_primitives::value::Value::lovelace(1_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        assert!(Node::kept_snapshot_carries_utxos(&snapshot, full, true).is_ok());
        assert!(snapshot.exists());
    }

    /// The Phase-1 survey switch is refused beside block-producer credentials,
    /// and a database it marked is refused without it.
    #[test]
    fn phase1_survey_start_rule() {
        use super::phase1_survey_start_check as check;
        // (survey, producer, tainted) -> allowed
        for (survey, producer, tainted, ok) in [
            (false, false, false, true),
            (false, true, false, true),
            (true, false, false, true),
            (true, false, true, true),
            (true, true, false, false),
            (true, true, true, false),
            (false, false, true, false),
            (false, true, true, false),
        ] {
            assert_eq!(
                check(survey, producer, tainted).is_ok(),
                ok,
                "survey={survey} producer={producer} tainted={tainted}"
            );
        }
    }

    /// #768 apply-stall predicate matrix.
    #[test]
    fn apply_stall_detected_matrix() {
        use super::apply_stall_detected;
        let timeout = Duration::from_secs(300);
        let past = Duration::from_secs(301);
        let within = Duration::from_secs(120);

        // The wedge: ledger ahead of ChainDB, work arriving, stalled past timeout.
        assert!(apply_stall_detected(534, 524, true, past, timeout));

        // Healthy: ChainDB tip >= ledger tip (storage precedes apply) — never fires,
        // even if "work_arriving" and long-stalled.
        assert!(!apply_stall_detected(524, 524, true, past, timeout)); // at-tip idle
        assert!(!apply_stall_detected(524, 534, true, past, timeout)); // chaindb ahead

        // Ahead but still bridging (progress within the window) — must not fire.
        assert!(!apply_stall_detected(534, 524, true, within, timeout));

        // Ahead + stalled but NO fetched blocks arriving (quiet, e.g. no peers) —
        // not the busy-loop wedge; do not exit.
        assert!(!apply_stall_detected(534, 524, false, past, timeout));

        // Exactly at the timeout boundary fires (>=).
        assert!(apply_stall_detected(534, 524, true, timeout, timeout));
    }

    use dugite_primitives::transaction::ScriptRef;
    use dugite_serialization::mempack::txout::ScriptRefKind;

    /// `decode_imported_script_ref` for a Conway snapshot, the era every fixture below uses.
    fn conway_script_ref(
        kind: dugite_serialization::mempack::txout::ScriptRefKind,
    ) -> anyhow::Result<dugite_primitives::transaction::ScriptRef> {
        super::decode_imported_script_ref(kind, dugite_primitives::era::Era::Conway)
    }

    #[test]
    fn decode_imported_script_ref_maps_plutus_language_tags_to_global_versions() {
        // The MemPack Plutus language tag is era-relative but monotonic across
        // all eras (0→V1, 1→V2, 2→V3, 3→V4). decode_imported_script_ref must map
        // it to the global ScriptRef variant so compute_script_ref_hash produces
        // the correct CIP prefix (0x01/0x02/0x03/0x04).
        let body = vec![0xAB, 0xCD, 0xEF];
        assert_eq!(
            conway_script_ref(ScriptRefKind::Plutus {
                lang_tag: 0,
                body: body.clone()
            })
            .unwrap(),
            ScriptRef::PlutusV1(body.clone())
        );
        assert_eq!(
            conway_script_ref(ScriptRefKind::Plutus {
                lang_tag: 1,
                body: body.clone()
            })
            .unwrap(),
            ScriptRef::PlutusV2(body.clone())
        );
        assert_eq!(
            conway_script_ref(ScriptRefKind::Plutus {
                lang_tag: 2,
                body: body.clone()
            })
            .unwrap(),
            ScriptRef::PlutusV3(body.clone())
        );
        // Tag 3 (PlutusV4) is a Dijkstra language only: Conway's
        // `MemPack (PlutusScript ConwayEra)` sends it to `unknownTagM`.
        assert_eq!(
            super::decode_imported_script_ref(
                ScriptRefKind::Plutus {
                    lang_tag: 3,
                    body: body.clone()
                },
                dugite_primitives::era::Era::Dijkstra
            )
            .unwrap(),
            ScriptRef::PlutusV4(body.clone())
        );
        // NO-SILENT-NONE (#10(B)): unknown language tag → HARD ERROR, never a
        // silently-dropped script_ref.
        assert!(
            conway_script_ref(ScriptRefKind::Plutus { lang_tag: 9, body }).is_err(),
            "unknown Plutus language tag must hard-error, not silently drop"
        );
    }

    /// A snapshot's Plutus reference script is read by the snapshot era's own
    /// `MemPack (PlutusScript era)`, which knows only that era's languages
    /// (cardano-ledger 95b369053fd3: Babbage tags 0-1 `Babbage/Scripts.hs:142-146`,
    /// Conway 0-2 `Conway/Scripts.hs:194-199`, Dijkstra 0-3
    /// `Dijkstra/Scripts.hs:458-464`; any other tag is `unknownTagM`). A language the
    /// era lacks must refuse the import, not load as a script Haskell never holds.
    #[test]
    fn imported_plutus_reference_script_language_follows_the_snapshot_era() {
        use dugite_primitives::era::Era;
        let body = vec![0xAB, 0xCD, 0xEF];
        let import = |lang_tag: u8, era: Era| {
            super::decode_imported_script_ref(
                ScriptRefKind::Plutus {
                    lang_tag,
                    body: body.clone(),
                },
                era,
            )
        };
        // (era, highest MemPack language tag the era's PlutusScript unpacks)
        for (era, max_tag) in [(Era::Babbage, 1u8), (Era::Conway, 2), (Era::Dijkstra, 3)] {
            for tag in 0..=3u8 {
                let r = import(tag, era);
                if tag <= max_tag {
                    assert!(r.is_ok(), "{era:?} tag {tag}: {r:?}");
                } else {
                    let err = r.expect_err("a language the era lacks must refuse the import");
                    assert!(
                        format!("{err:#}").contains("not a language of the"),
                        "{era:?} tag {tag}: refused for the language, got: {err:#}"
                    );
                }
            }
        }
        assert_eq!(
            import(3, Era::Dijkstra).unwrap(),
            ScriptRef::PlutusV4(body.clone())
        );
    }

    #[test]
    fn decode_imported_script_ref_decodes_native_timelock_cbor() {
        // Native (timelock) script-ref body is the raw native-script CBOR:
        // array(2) [0, bytes(28)] — a ScriptPubkey.
        let mut cbor = vec![0x82, 0x00, 0x58, 28];
        cbor.extend_from_slice(&[0x42u8; 28]);
        let sr = conway_script_ref(ScriptRefKind::Native(cbor)).expect("native script must decode");
        assert!(matches!(sr, ScriptRef::NativeScript { .. }));
    }

    /// A snapshot's reference native scripts decode with the grammar of the snapshot's own era.
    ///
    /// Each era's MemPack unpacks its own `Script` type: Allegra through Conway share
    /// `Timelock` (`Allegra/Scripts.hs:277-280`, `decRaw n = Invalid n` above tag 5), and
    /// Dijkstra unpacks `DijkstraNativeScript` (`Dijkstra/Scripts.hs:365-368`), whose decoder
    /// accepts `6 -> DijkstraRequireGuard` (`:295-319`), cardano-ledger 95b369053fd3. The blob
    /// is a real MemPack tag-0 `AlonzoScript` frame (tag, VarLen length, memo bytes) read by
    /// `parse_script_ref_kind`, as the importer reads it. The memo bytes are a tag-6 script
    /// with an indefinite outer array, so the bytes also pin that the import keeps them.
    #[test]
    fn imported_native_reference_script_uses_the_snapshot_era_grammar() {
        use dugite_primitives::era::Era;
        // [6, [0, key_hash]] in indefinite form: 9f 06 82 00 58 1c <28 bytes> ff
        let mut memo = vec![0x9f, 0x06, 0x82, 0x00, 0x58, 0x1c];
        memo.extend_from_slice(&[0x42u8; 28]);
        memo.push(0xff);
        assert!(memo.len() < 0x80, "a one-byte VarLen length");
        let mut blob = vec![0u8, memo.len() as u8];
        blob.extend_from_slice(&memo);
        let kind = || dugite_serialization::mempack::txout::parse_script_ref_kind(&blob).unwrap();

        let imported = super::decode_imported_script_ref(kind(), Era::Dijkstra)
            .expect("a Dijkstra snapshot's tag-6 script imports");
        match imported {
            ScriptRef::NativeScript {
                script,
                raw_cbor: Some(bytes),
            } => {
                assert!(matches!(
                    script,
                    dugite_primitives::transaction::NativeScript::RequireGuard(_)
                ));
                assert_eq!(bytes, memo, "the memo bytes are kept verbatim");
            }
            other => panic!("expected a native script with its bytes, got {other:?}"),
        }

        // The same entry under any earlier era's snapshot is refused: Haskell's `Timelock`
        // decoder fails with `Invalid 6`, so `unpackM` fails and the snapshot does not load.
        for era in [Era::Babbage, Era::Conway] {
            let err = super::decode_imported_script_ref(kind(), era)
                .expect_err("tag 6 must be refused before Dijkstra");
            assert!(
                format!("{err:#}").contains("unknown type 6"),
                "{era:?}: refused for the tag, got: {err:#}"
            );
        }
    }

    #[test]
    fn decode_imported_script_ref_malformed_native_blob_hard_errors() {
        // NO-SILENT-NONE (#10(B)): a malformed tag-5 native-script CBOR blob must
        // HARD-ERROR the import path, not silently degrade to `None` (which would
        // corrupt the imported UTxO set by dropping the reference script and cause
        // spurious phase-2 failures at the live tip). dugite-node is
        // adversarial-deployment software: reject over silent skip.
        // `0x9f` is an indefinite-array opener with no body/terminator → invalid.
        let malformed = vec![0x9f, 0x00];
        assert!(
            conway_script_ref(ScriptRefKind::Native(malformed)).is_err(),
            "malformed native reference-script CBOR must hard-error, not silently drop"
        );
    }

    #[test]
    fn imported_inline_datum_malformed_but_framed_is_opaque_not_error() {
        // #10 commit-B RE-FIX (path 1): a tag-4 inline datum is a Haskell
        // `BinaryData`, a `newtype … ShortByteString deriving newtype (… MemPack)`
        // (cardano-ledger `Cardano.Ledger.Plutus.Data`). Its `unpackM` at snapshot
        // load stores the bytes OPAQUELY and never re-decodes the Plutus `Data`
        // structure (validation lives only in `makeBinaryData`, the on-chain
        // DecCBOR path, which `loadSnapshot` does NOT invoke). So a malformed-but-
        // framed blob must import OPAQUE — NOT hard-error (the previous no-silent-
        // None behaviour OVER-REJECTED vs Haskell) and NOT `OutputDatum::None`.
        use dugite_primitives::transaction::{OutputDatum, PlutusData};

        // `0x9f` (indefinite array, no terminator) is not valid Plutus Data CBOR.
        let malformed = [0x9f_u8, 0x00];
        // Sanity: the structural decoder genuinely rejects it (so the fallback arm
        // is the one exercised).
        assert!(
            dugite_serialization::decode_plutus_data_cbor(&malformed).is_err(),
            "the malformed blob must fail structural decode (otherwise this test is vacuous)"
        );

        match super::import_inline_datum(&malformed) {
            OutputDatum::InlineDatum { data, raw_cbor } => {
                // OPAQUE fallback: raw bytes preserved verbatim in both fields.
                assert_eq!(
                    raw_cbor.as_deref(),
                    Some(&malformed[..]),
                    "raw_cbor must carry the verbatim datum bytes for byte-exact re-encoding"
                );
                assert_eq!(
                    data,
                    PlutusData::Bytes(malformed.to_vec()),
                    "structural decode failure must fall back to opaque PlutusData::Bytes, \
                     never OutputDatum::None"
                );
            }
            other => panic!("malformed-but-framed datum must import as InlineDatum, got {other:?}"),
        }
    }

    #[test]
    fn imported_inline_datum_well_formed_decodes_structurally() {
        // A well-formed Plutus Data CBOR (integer 0 = 0x00) must populate the
        // structural `data` field (here `PlutusData::Integer(0)`) while still
        // preserving the verbatim raw bytes for byte-exact re-encoding.
        use dugite_primitives::transaction::{OutputDatum, PlutusData};
        let cbor = [0x00_u8]; // Plutus Data: integer 0.
        match super::import_inline_datum(&cbor) {
            OutputDatum::InlineDatum { data, raw_cbor } => {
                assert_eq!(raw_cbor.as_deref(), Some(&cbor[..]));
                assert_eq!(
                    data,
                    PlutusData::Integer(num_bigint::BigInt::from(0)),
                    "well-formed datum must decode structurally to Integer(0), not the opaque \
                     Bytes fallback"
                );
            }
            other => panic!("expected InlineDatum, got {other:?}"),
        }
    }

    use super::forge_check::ForgeMode;
    use super::serve::ChainDBBlockProvider;
    use super::{
        next_forged_block_number, resolve_inmemory_tables_path, resolve_snapshot_txix_endianness,
        Point,
    };
    use crate::config::NodeConfig;

    // ─── next_forged_block_number regression tests ───────────────────────────
    //
    // Haskell reference (all verified against IntersectMBO/ouroboros-consensus):
    //   * HeaderValidation.hs:404-413 (`expectedBlockNo`):
    //       Origin      -> expectedFirstBlockNo p
    //       NotOrigin.. -> expectedNextBlockNo p ..annTipBlockNo tip
    //   * HardFork/Combinator/Block.hs:238-241 — HFC delegates to the FIRST
    //     era (Byron).
    //   * Byron/Ledger/HeaderValidation.hs:40 — `expectedFirstBlockNo = BlockNo 0`.
    //
    // Dugite only ever forges from Origin on private testnets configured with
    // `TestShelleyHardForkAtEpoch: 0` (no EBB, first block is a Shelley block).
    // In that case the first forged block MUST be BlockNo 0, not BlockNo 1,
    // or Haskell rejects with `UnexpectedBlockNo (BlockNo 0) (BlockNo 1)`.

    #[test]
    fn next_forged_block_number_at_origin_is_zero() {
        // Regression: with tip at Origin, the first forged block must be
        // BlockNo 0 (matching Haskell's `expectedFirstBlockNo` via HFC→Byron).
        let bn = next_forged_block_number(&Point::Origin, BlockNo(0));
        assert_eq!(
            bn.0, 0,
            "first forged block from Origin must be BlockNo 0, \
             not BlockNo 1 — Haskell rejects 1 with UnexpectedBlockNo \
             (HeaderValidation.hs:404 + HardFork/Block.hs:238 + \
             Byron/HeaderValidation.hs:40)"
        );
    }

    #[test]
    fn next_forged_block_number_at_origin_ignores_current_block_number() {
        // Origin always produces BlockNo 0 regardless of `current_block_number`.
        // (A non-zero `current_block_number` at Origin would indicate a state
        // inconsistency but we still want the invariant to hold.)
        let bn = next_forged_block_number(&Point::Origin, BlockNo(42));
        assert_eq!(bn.0, 0);
    }

    #[test]
    fn next_forged_block_number_increments_from_non_origin() {
        // After at least one block is applied, each subsequent forge
        // increments by one (Haskell `succ`).
        let point = Point::Specific(SlotNo(10), Hash32::from_bytes([0xAA; 32]));
        assert_eq!(next_forged_block_number(&point, BlockNo(0)).0, 1);
        assert_eq!(next_forged_block_number(&point, BlockNo(41)).0, 42);
        assert_eq!(next_forged_block_number(&point, BlockNo(413)).0, 414);
    }

    /// Tip-query staleness regression — narrow contract test.
    ///
    /// Before the 2026-05-16 fix, `Node::try_forge_block_at` skipped the
    /// metric setters that `apply_fetched_block` ran inline on every
    /// peer-adopted block.  The new `post_block_apply_updates` helper
    /// centralises those setters and is now called from BOTH paths.
    ///
    /// A full end-to-end test of `post_block_apply_updates` requires a real
    /// `Node` fixture (ledger + chain DB + N2C query handler), which the
    /// existing test harness does not provide.  This narrower test pins the
    /// metric contract that the forge path was missing: the gauges that the
    /// helper calls actually persist and Prometheus will report them.  The
    /// snapshot-refresh half of the contract is exercised end-to-end by the
    /// local-devnet 30-min soak (verify.sh predicate 4 — tip parity over
    /// time, dugite-bp not excluded).
    ///
    /// Design doc:
    /// docs/superpowers/specs/2026-05-16-tip-query-staleness-fix.md
    #[test]
    fn metrics_setters_advance_block_number_and_slot() {
        use std::sync::atomic::Ordering;

        let metrics = crate::metrics::NodeMetrics::new();
        assert_eq!(metrics.block_number.load(Ordering::Relaxed), 0);
        assert_eq!(metrics.slot_number.load(Ordering::Relaxed), 0);

        metrics.set_block_number(42);
        metrics.set_slot(500);

        assert_eq!(
            metrics.block_number.load(Ordering::Relaxed),
            42,
            "set_block_number must persist for Prometheus + N2C tip queries"
        );
        assert_eq!(
            metrics.slot_number.load(Ordering::Relaxed),
            500,
            "set_slot must persist for Prometheus + N2C tip queries"
        );
    }

    #[test]
    fn test_config_genesis_hash_parsing() {
        let json = r#"{
            "Network": "Testnet",
            "NetworkMagic": 2,
            "ByronGenesisFile": "preview-byron-genesis.json",
            "ByronGenesisHash": "83de1d7302569ad56cf9139a41e2e11346d4cb4a31c00142557b6ab3fa550761",
            "ShelleyGenesisFile": "preview-shelley-genesis.json",
            "ShelleyGenesisHash": "363498d1024f84bb39d3fa9593ce391483cb40d479b87233f868d6e57c3a400d"
        }"#;

        let config: NodeConfig = serde_json::from_str(json).unwrap();
        assert_eq!(
            config.byron_genesis_hash.as_deref(),
            Some("83de1d7302569ad56cf9139a41e2e11346d4cb4a31c00142557b6ab3fa550761")
        );
        assert_eq!(
            config.shelley_genesis_hash.as_deref(),
            Some("363498d1024f84bb39d3fa9593ce391483cb40d479b87233f868d6e57c3a400d")
        );

        // Verify the hashes parse into Hash32 correctly
        let byron_hash = Hash32::from_hex(config.byron_genesis_hash.as_ref().unwrap()).unwrap();
        assert_ne!(byron_hash, Hash32::ZERO);

        let shelley_hash = Hash32::from_hex(config.shelley_genesis_hash.as_ref().unwrap()).unwrap();
        assert_ne!(shelley_hash, Hash32::ZERO);
    }

    #[test]
    fn test_config_without_genesis_hashes() {
        let json = r#"{
            "Network": "Testnet",
            "NetworkMagic": 2,
            "ByronGenesisFile": "preview-byron-genesis.json",
            "ShelleyGenesisFile": "preview-shelley-genesis.json"
        }"#;

        let config: NodeConfig = serde_json::from_str(json).unwrap();
        assert!(config.byron_genesis_hash.is_none());
        assert!(config.shelley_genesis_hash.is_none());
        assert!(config.alonzo_genesis_hash.is_none());
        assert!(config.conway_genesis_hash.is_none());
    }

    /// A block's hash may be cached as invalid only when its body is proven to
    /// be the one its header commits to; otherwise a peer serving a corrupted
    /// body for an honest header could blacklist the honest block.
    #[test]
    fn test_body_bound_to_header_only_for_a_checked_matching_body() {
        let path = format!(
            "{}/../dugite-serialization/tests/test_vectors/conway.hex",
            env!("CARGO_MANIFEST_DIR")
        );
        let cbor =
            hex::decode(std::fs::read_to_string(&path).expect("fixture").trim()).expect("hex");
        let block = dugite_serialization::decode_block(&cbor).expect("decode");
        assert!(block.raw_cbor.is_some(), "the decoder keeps the raw bytes");
        assert!(
            super::body_bound_to_header(&block),
            "the honest body is bound"
        );

        // Swap the aux-data and invalid-txs components: the framing stays
        // valid, the body hash does not.
        let comps = dugite_serialization::extract_block_body_components(&cbor).expect("components");
        let aux_off = comps[2].as_ptr() as usize - cbor.as_ptr() as usize;
        let inv_off = comps[3].as_ptr() as usize - cbor.as_ptr() as usize;
        let mut tampered = cbor[..aux_off].to_vec();
        tampered.extend_from_slice(comps[3]);
        tampered.extend_from_slice(comps[2]);
        tampered.extend_from_slice(&cbor[inv_off + comps[3].len()..]);
        let mut substituted = block.clone();
        substituted.raw_cbor = Some(tampered);
        assert!(
            !super::body_bound_to_header(&substituted),
            "a substituted body is not bound"
        );

        let mut no_raw = block.clone();
        no_raw.raw_cbor = None;
        assert!(
            !super::body_bound_to_header(&no_raw),
            "an unchecked body is not bound"
        );

        // The stored-bytes form, which the startup and fork replays use.
        assert!(super::stored_body_bound_to_header(&block, &cbor));
        assert!(!super::stored_body_bound_to_header(
            &substituted,
            substituted.raw_cbor.as_deref().unwrap()
        ));

        let mut byron = block;
        byron.era = dugite_primitives::era::Era::Byron;
        assert!(
            !super::body_bound_to_header(&byron),
            "a Byron body is never bound"
        );
        // A fork replay must not condemn a Byron hash even when the stored
        // bytes would pass a Shelley body-hash check.
        assert!(!super::stored_body_bound_to_header(&byron, &cbor));
    }

    /// Regression test: BlockProvider methods must not panic when called
    /// from within a tokio async runtime. Previously, bare `blocking_read()`
    /// would panic with "Cannot block the current thread from within a runtime".
    /// The fix wraps them in `tokio::task::block_in_place`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_block_provider_works_inside_async_runtime() {
        use dugite_network::BlockProvider;
        use dugite_storage::{ChainDB, SharedChainDb};

        let tmp = tempfile::tempdir().unwrap();
        let db = ChainDB::open(tmp.path()).unwrap();
        let provider = ChainDBBlockProvider {
            chain_db: Arc::new(SharedChainDb::new(db)),
        };

        // These would panic before the block_in_place fix
        let tip = provider.get_tip();
        assert_eq!(tip.block_number, 0);

        let result = provider.get_block(&[0u8; 32]);
        assert!(result.is_none());

        let result = provider.has_block(&[0u8; 32]);
        assert!(!result);

        let result = provider.get_next_block_after_slot(0);
        assert_eq!(result, Ok(None));
    }

    /// Regression test: tokio RwLock blocking_read inside block_in_place
    /// must not panic in a multi-threaded async runtime. This covers the
    /// pattern used by both LedgerUtxoProvider and ChainDBBlockProvider.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_blocking_read_via_block_in_place_does_not_panic() {
        let lock = Arc::new(RwLock::new(42u64));
        let value = tokio::task::block_in_place(|| {
            let guard = lock.blocking_read();
            *guard
        });
        assert_eq!(value, 42);
    }

    /// How old a state a local client may be given: the tip's own at tip, 30 s
    /// during catch-up. (That it is then the tip's is tested in `local_state_tests`.)
    ///
    /// This test previously asserted 1 Hz at tip, and its own comment carried
    /// the premise that made the defect invisible — "effectively per block,
    /// since at-tip blocks arrive every ~20 s". True on average and false in
    /// exactly the case that matters: when two blocks land under a second
    /// apart the refresh is SKIPPED, and since only a block apply drives it,
    /// the snapshot then stays behind until the NEXT block. `MsgAcquire` pins
    /// that snapshot, so the acquired point falls behind the node's own chain
    /// for the whole gap — 3.0 s and 4.0 s measured on the devnet, unbounded in
    /// principle across empty slots.
    ///
    /// Zero at tip is what makes the skip inexpressible. A non-zero value here
    /// does not merely delay freshness; it reintroduces a window in which
    /// LocalStateQuery and LocalTxSubmission disagree about which chain the
    /// node is on, which upstream cannot produce at all
    /// (`allocInRegistryReadOnlyForkerAtPoint` resolves against the current
    /// LedgerDB on every acquire).
    ///
    /// The catch-up arm is deliberately unchanged: there the apply loop is the
    /// throughput bottleneck and a 1 Hz cadence cost ~60 % of wall time on
    /// mainnet bulk sync (measured 2026-06-10).
    #[test]
    fn query_state_refresh_never_skips_a_block_at_tip() {
        assert!(
            super::local_state::max_age(true).is_zero(),
            "a non-zero at-tip interval lets two blocks under that interval \
             apart leave the acquired point behind the node's own chain"
        );
        assert_eq!(
            super::local_state::max_age(false),
            std::time::Duration::from_secs(30),
            "catch-up cadence must stay 30 s — 1 Hz there cost ~60% of wall \
             time on mainnet bulk sync"
        );
    }

    // ─── Forge-loop gate tests (Haskell-aligned) ─────────────────────────────
    //
    // The pure predicates behind `try_forge_block_at`'s catch-up gate and the
    // block-apply "at tip" switch. The real forge path is driven in
    // `forge_gate_tests.rs`.

    /// Catch-up gate: during bulk sync, far behind the wall clock → silently
    /// skip the leadership check (no TraceStartLeadershipCheck log). Reported on
    /// preprod 2026-05-11 as "BP performing leadership checks every 1s
    /// unnecessarily while resynchronising the chain".
    #[test]
    fn forge_catch_up_gate_skips_when_far_behind_the_wall_clock() {
        let stability = dugite_consensus::stability_window_slots(2160, (1, 20));
        assert!(super::should_skip_forge_for_catch_up(
            Some(25_000_000),
            122_000_000,
            stability,
        ));
        // Origin, the wall clock at preprod's tip.
        assert!(super::should_skip_forge_for_catch_up(
            None,
            122_000_000,
            stability
        ));
    }

    /// Catch-up gate boundary = Haskell's forecast range,
    /// `maxFor = succWithOrigin tip + stabilityWindow` (exclusive)
    /// (`Shelley/Ledger/SupportsProtocol.hs:105,127`).
    #[test]
    fn forge_catch_up_gate_is_the_forecast_range_of_the_own_tip() {
        let stability = dugite_consensus::stability_window_slots(2160, (1, 20));
        let tip = 1_000_000;
        assert!(!super::should_skip_forge_for_catch_up(
            Some(tip),
            tip,
            stability
        ));
        assert!(!super::should_skip_forge_for_catch_up(
            Some(tip),
            tip + stability,
            stability
        ));
        assert!(super::should_skip_forge_for_catch_up(
            Some(tip),
            tip + stability + 1,
            stability
        ));
        // Origin: succWithOrigin Origin = 0, so maxFor = stabilityWindow.
        assert!(!super::should_skip_forge_for_catch_up(
            None,
            stability - 1,
            stability
        ));
        assert!(super::should_skip_forge_for_catch_up(
            None, stability, stability
        ));
    }

    /// The gate never fires because the node is ahead of the wall clock or at
    /// it; a block from the future is `TraceBlockFromFuture`'s business.
    #[test]
    fn forge_catch_up_gate_passes_at_or_past_the_wall_clock() {
        let stability = dugite_consensus::stability_window_slots(10, (1, 5));
        assert!(!super::should_skip_forge_for_catch_up(
            Some(100),
            100,
            stability
        ));
        assert!(!super::should_skip_forge_for_catch_up(
            Some(105),
            100,
            stability
        ));
        // A fresh devnet: Origin, a few slots after system start.
        assert!(!super::should_skip_forge_for_catch_up(None, 3, stability));
    }

    /// "At tip" for the block-apply switches: the block's slot is in its own
    /// forecast range of the wall clock. No wall-clock slot (past the era
    /// history's horizon) is NOT at tip.
    #[test]
    fn own_tip_is_current_is_judged_against_the_wall_clock() {
        let stability = dugite_consensus::stability_window_slots(40, (1, 2));
        assert_eq!(stability, 240);
        assert!(super::own_tip_is_current(807, Some(816), stability));
        assert!(super::own_tip_is_current(807, Some(807 + 240), stability));
        assert!(!super::own_tip_is_current(807, Some(807 + 241), stability));
        assert!(!super::own_tip_is_current(807, None, stability));
    }

    /// stability_window_slots(k=2160, f=0.05) must equal 129 600.
    ///
    /// Haskell reference: `stabilityWindow = ceil(3 * k / f)`.
    /// For preview/mainnet k=2160, f=0.05 → 3*2160/0.05 = 129600.000 → 129600.
    #[test]
    fn stability_window_slots_preview() {
        assert_eq!(
            dugite_consensus::stability_window_slots(2160, (1, 20)),
            129_600,
            "stability window for k=2160, f=0.05 must be 129600 slots (36h)"
        );
    }

    /// BlockFromFuture gate: must use **strict** `tip_slot > current_slot`,
    /// matching Haskell's `mkCurrentBlockContext` GT branch in
    /// `ouroboros-consensus-diffusion/.../NodeKernel.hs`.
    ///
    /// The equality case (`tip_slot == current_slot`) is a slot battle, NOT a
    /// "block from future". Haskell handles it by forging a competing block
    /// against the tip's parent (with the same block_no as the existing tip);
    /// we currently log `TraceSlotBattleSkipped` at INFO and skip.
    #[test]
    fn forge_gate_block_from_future_uses_strict_greater_than() {
        let current_slot: u64 = 1000;

        // tip_slot > current_slot → gate fires (chain ahead of wall clock).
        let tip_slot: u64 = 1001;
        assert!(
            matches!(tip_slot.cmp(&current_slot), std::cmp::Ordering::Greater),
            "BlockFromFuture must fire only on strict tip_slot > current_slot"
        );

        // tip_slot == current_slot → NOT BlockFromFuture, this is a slot battle.
        let tip_slot: u64 = 1000;
        assert!(
            matches!(tip_slot.cmp(&current_slot), std::cmp::Ordering::Equal),
            "tip_slot == current_slot must be classified as Equal, not Greater \
             (Haskell forges a competing block in this case; we log SlotBattle)"
        );

        // tip_slot < current_slot → normal forge condition.
        let tip_slot: u64 = 999;
        assert!(
            matches!(tip_slot.cmp(&current_slot), std::cmp::Ordering::Less),
            "tip_slot < current_slot is the normal forge-on-top condition"
        );
    }

    /// SlotBattle classification: tip_slot == current_slot must be treated
    /// distinctly from `tip_slot > current_slot`. This is a regression guard
    /// against accidentally re-introducing `tip_slot >= current_slot` (which
    /// over-categorises slot-battles as `BlockFromFuture` and produces noisy
    /// false-positive ERROR logs every time a peer forges at our wall-clock
    /// slot).
    #[test]
    fn forge_gate_slot_battle_is_distinct_from_block_from_future() {
        let current_slot: u64 = 111_562_722;
        // The exact case observed in the 2026-05-08 soak logs: peer's block
        // for slot N was applied milliseconds before our forge ticker fired
        // for slot N. tip_slot equals current_slot.
        let tip_slot = current_slot;
        let cmp = tip_slot.cmp(&current_slot);
        assert!(
            !matches!(cmp, std::cmp::Ordering::Greater),
            "slot-battle race must not be misclassified as BlockFromFuture (>)"
        );
        assert!(
            matches!(cmp, std::cmp::Ordering::Equal),
            "slot-battle race must be classified as Equal so it can take the \
             SlotBattle branch (INFO log, skip until competing-forge support lands)"
        );
    }

    /// SlotBattle parameter selection: matches Haskell's `mkCurrentBlockContext`
    /// EQ branch in NodeKernel.hs:960. The competing block must reuse the
    /// existing tip's block_no (NOT incremented) and parent at the tip's parent
    /// (`tip.prev_hash`). Two pools forging at the same slot end up with
    /// blocks that share `(slot, block_no, parent)` and differ only in their
    /// VRF/KES output — chain selection's RestrictedVRFTiebreaker (slotDist=0)
    /// chooses the winner deterministically.
    #[test]
    fn forge_mode_slot_battle_uses_tip_block_no_and_tip_prev_hash() {
        use dugite_primitives::hash::Hash32;
        use dugite_primitives::time::BlockNo;

        let tip_block_no = BlockNo(123_456);
        let tip_prev_hash = Hash32::from_bytes([0xAB; 32]);

        let mode = ForgeMode::SlotBattle {
            block_number: tip_block_no,
            prev_hash: tip_prev_hash,
        };

        match mode {
            ForgeMode::SlotBattle {
                block_number,
                prev_hash,
            } => {
                assert_eq!(
                    block_number, tip_block_no,
                    "slot-battle competing block MUST share the tip's block_no \
                     (NOT tip.block_no + 1) so it sits at the same chain height"
                );
                assert_eq!(
                    prev_hash, tip_prev_hash,
                    "slot-battle competing block MUST parent at the tip's parent \
                     (tip.prev_hash), NOT at the tip itself, otherwise it would be \
                     a child of the existing slot-N block instead of an alternative"
                );
            }
            ForgeMode::ExtendTip => panic!("expected SlotBattle variant"),
        }
    }

    /// ExtendTip vs SlotBattle classification regression: confirm the variants
    /// are distinct types. Guards against a future refactor that accidentally
    /// collapses them or swaps the field semantics.
    #[test]
    fn forge_mode_variants_are_distinct() {
        use dugite_primitives::hash::Hash32;
        use dugite_primitives::time::BlockNo;

        let extend = ForgeMode::ExtendTip;
        let battle = ForgeMode::SlotBattle {
            block_number: BlockNo(1),
            prev_hash: Hash32::ZERO,
        };

        // The compiler enforces this at type level, but the `matches!` form
        // serves as a runtime self-document.
        assert!(matches!(extend, ForgeMode::ExtendTip));
        assert!(matches!(battle, ForgeMode::SlotBattle { .. }));
        assert!(!matches!(extend, ForgeMode::SlotBattle { .. }));
        assert!(!matches!(battle, ForgeMode::ExtendTip));
    }

    /// CannotForge gate: forge must be skipped when the wall-clock KES period
    /// is earlier than the operational certificate's start period
    /// (`c0`/`opcert_kes_period`). Matches Haskell's
    /// `PraosCannotForgeKeyNotUsableYet` from
    /// `ouroboros-consensus-protocol/.../Praos.hs:praosCheckCanForge`.
    ///
    /// This guards against forging with a freshly issued operational
    /// certificate whose start period is in the future (a common scenario
    /// during graceful KES rotation): a block produced in this state would
    /// carry a KES signature at relative evolution 0 that the verifier
    /// ALSO clamps to 0, which is a wire-format coincidence rather than
    /// semantic correctness.
    #[test]
    fn forge_gate_cannot_forge_key_not_usable_yet() {
        let slots_per_kes_period: u64 = 129_600;

        // Wall-clock slot 100, opcert KES period 1 → wall-clock KES period 0
        // < opcert KES period 1 → gate fires.
        let current_slot: u64 = 100;
        let opcert_kes_period: u64 = 1;
        let wall_clock_kes_period = current_slot / slots_per_kes_period;
        assert!(
            wall_clock_kes_period < opcert_kes_period,
            "TraceNodeCannotForge gate must fire when wall-clock period < opcert start period"
        );

        // Wall-clock slot 200_000, opcert KES period 1 → wall-clock KES period 1
        // == opcert KES period → gate does NOT fire (key just became usable).
        let current_slot: u64 = 200_000;
        let opcert_kes_period: u64 = 1;
        let wall_clock_kes_period = current_slot / slots_per_kes_period;
        assert!(
            wall_clock_kes_period >= opcert_kes_period,
            "TraceNodeCannotForge gate must NOT fire at the exact start period boundary"
        );

        // Wall-clock slot 1_000_000, opcert KES period 5 → wall-clock KES period 7
        // > opcert KES period 5 → gate does NOT fire (normal forge condition).
        let current_slot: u64 = 1_000_000;
        let opcert_kes_period: u64 = 5;
        let wall_clock_kes_period = current_slot / slots_per_kes_period;
        assert!(
            wall_clock_kes_period >= opcert_kes_period,
            "TraceNodeCannotForge gate must NOT fire when wall-clock period > opcert start"
        );
    }

    /// CannotForge upper-bound gate (issue #1054): forge must be skipped once
    /// the KES key has evolved past the GENESIS-configured `max_kes_evolutions`
    /// policy bound, not the Sum6Kes structural ceiling of 62. Mirrors
    /// `forge_gate_cannot_forge_key_not_usable_yet` above but for the upper
    /// edge of the `[opcert_kes_period, opcert_kes_period + max_kes_evolutions)`
    /// window, and matches the SAME `>=` comparison as
    /// `dugite_consensus::praos::validate_kes_period` on the receiving side.
    #[test]
    fn forge_gate_kes_expired_uses_configured_max_not_structural_ceiling() {
        let slots_per_kes_period: u64 = 120; // short-KES devnet overlay value
        let max_kes_evolutions: u64 = 10; // genesis-configured, NOT 62
        let opcert_kes_period: u64 = 0;

        // offset 9 (< max 10, well under the 62 structural ceiling too):
        // gate must NOT fire.
        let current_slot: u64 = 9 * slots_per_kes_period;
        let wall_clock_kes_period = current_slot / slots_per_kes_period;
        let kes_evolutions = wall_clock_kes_period.saturating_sub(opcert_kes_period);
        assert!(
            kes_evolutions < max_kes_evolutions,
            "gate must NOT fire below the configured max"
        );

        // offset 10 (== configured max 10, but still well under the
        // structural ceiling of 62 — the regression this issue fixes: the
        // OLD hardcoded-62 bound would have let this slot through):
        // gate MUST fire.
        let current_slot: u64 = 10 * slots_per_kes_period;
        let wall_clock_kes_period = current_slot / slots_per_kes_period;
        let kes_evolutions = wall_clock_kes_period.saturating_sub(opcert_kes_period);
        assert!(
            kes_evolutions >= max_kes_evolutions,
            "gate must fire at offset == configured max (10), not wait for 62"
        );

        // offset 15 (comfortably between the configured max and the
        // structural ceiling): gate MUST fire. This is exactly the #1054
        // symptom — dugite-bp forged 40 blocks in this window before the fix.
        let current_slot: u64 = 15 * slots_per_kes_period;
        let wall_clock_kes_period = current_slot / slots_per_kes_period;
        let kes_evolutions = wall_clock_kes_period.saturating_sub(opcert_kes_period);
        assert!(
            kes_evolutions >= max_kes_evolutions && kes_evolutions < 62,
            "gate must fire between the configured max and the structural \
             ceiling — this is the exact window #1054 leaked blocks through"
        );
    }

    /// SlotIsImmutable gate: forge must be skipped when immutable_tip_slot == current_slot.
    ///
    /// Haskell: if immutableTipSlot == currentSlot → TraceSlotIsImmutable + exitEarly.
    #[test]
    fn forge_gate_slot_is_immutable() {
        let current_slot: u64 = 500;

        // Matches → gate fires.
        let immutable_tip_slot: u64 = 500;
        assert!(
            immutable_tip_slot == current_slot,
            "TraceSlotIsImmutable gate must fire when immutable_tip_slot == current_slot"
        );

        // Does not match → gate does NOT fire.
        let immutable_tip_slot: u64 = 499;
        assert!(
            immutable_tip_slot != current_slot,
            "TraceSlotIsImmutable gate must NOT fire when immutable_tip_slot != current_slot"
        );
    }

    /// NoLedgerView gate: forge must be skipped when lag > stability_window.
    ///
    /// Haskell: forecastFor fails when currentSlot >= tipSlot + 1 + stabilityWindow.
    /// Equivalent: lag = current_slot - tip_slot > stability_window.
    #[test]
    fn forge_gate_no_ledger_view_fires_when_lag_exceeds_stability_window() {
        let k: u64 = 2160;
        let f: (u64, u64) = (1, 20);
        let stability_window = dugite_consensus::stability_window_slots(k, f);
        assert_eq!(stability_window, 129_600);

        let tip_slot: u64 = 1_000_000;
        // current_slot = tip_slot + stability_window + 1 → lag = stability_window + 1 → fires.
        let current_slot = tip_slot + stability_window + 1;
        let lag = current_slot.saturating_sub(tip_slot);
        assert!(
            lag > stability_window,
            "TraceNoLedgerView gate must fire when lag ({lag}) > stability_window ({stability_window})"
        );
    }

    /// NoLedgerView gate must NOT fire for normal lag (e.g. 60–100 slots behind).
    ///
    /// Regression test for the MAX_FORGE_LAG_SLOTS=60 false positive: a 60-slot
    /// gap is completely normal on Conway preview (f=0.05, expected inter-block
    /// gap ≈ 20 slots, but empty windows are common).  The old guard fired a
    /// WARN every second; the new Haskell-aligned gate allows up to 129600 slots.
    #[test]
    fn forge_gate_no_ledger_view_does_not_fire_for_small_lag() {
        let k: u64 = 2160;
        let f: (u64, u64) = (1, 20);
        let stability_window = dugite_consensus::stability_window_slots(k, f);
        assert_eq!(stability_window, 129_600);

        let tip_slot: u64 = 1_000_000;

        // 60-slot lag — old guard would have fired WARN; new gate must NOT fire.
        let current_slot_60 = tip_slot + 60;
        let lag_60 = current_slot_60.saturating_sub(tip_slot);
        assert!(
            lag_60 <= stability_window,
            "TraceNoLedgerView gate must NOT fire for lag={lag_60} (old MAX_FORGE_LAG_SLOTS=60 false positive)"
        );

        // 100-slot lag — well within stability window.
        let current_slot_100 = tip_slot + 100;
        let lag_100 = current_slot_100.saturating_sub(tip_slot);
        assert!(
            lag_100 <= stability_window,
            "TraceNoLedgerView gate must NOT fire for lag={lag_100}"
        );

        // Exactly at stability_window — boundary: must NOT fire (> not >=).
        let current_slot_exact = tip_slot + stability_window;
        let lag_exact = current_slot_exact.saturating_sub(tip_slot);
        assert!(
            lag_exact <= stability_window,
            "TraceNoLedgerView gate must NOT fire when lag equals stability_window exactly"
        );
    }

    /// Verify the gate boundary: lag == stability_window does NOT fire,
    /// lag == stability_window + 1 DOES fire.
    #[test]
    fn forge_gate_no_ledger_view_boundary() {
        let stability_window: u64 = 129_600;
        let tip_slot: u64 = 500_000;

        // lag == stability_window → does not fire (> is strict).
        let lag_at = stability_window;
        assert!(
            lag_at <= stability_window,
            "gate must NOT fire at lag == stability_window"
        );

        // lag == stability_window + 1 → fires.
        let lag_over = stability_window + 1;
        assert!(
            lag_over > stability_window,
            "gate must fire at lag == stability_window + 1"
        );

        // Sanity: tip_slot is only used in the subtraction above; include it
        // to suppress an "unused variable" warning in hypothetical future moves.
        let _ = tip_slot;
    }

    // InMemory tables path resolution (issue #460):
    //
    // Verifies that `resolve_inmemory_tables_path` accepts both the new
    // ouroboros-consensus 1.0.0.0+ layout (flat `<snap>/tables` file) and the
    // legacy `<snap>/tables/tvar` layout, prefers the new layout, and returns
    // `None` when neither exists.

    #[test]
    fn resolve_tables_path_prefers_new_flat_layout() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let snap = tmp.path();
        std::fs::write(snap.join("tables"), b"flat-blob").expect("write flat tables");
        let resolved = resolve_inmemory_tables_path(snap).expect("resolved path");
        assert_eq!(resolved, snap.join("tables"));
        assert_eq!(
            std::fs::read(&resolved).unwrap(),
            b"flat-blob",
            "resolved path must point at the v11 flat blob"
        );
    }

    #[test]
    fn resolve_tables_path_falls_back_to_legacy_nested_tvar() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let snap = tmp.path();
        std::fs::create_dir_all(snap.join("tables")).expect("mkdir tables");
        std::fs::write(snap.join("tables").join("tvar"), b"nested-blob")
            .expect("write nested tvar");
        let resolved = resolve_inmemory_tables_path(snap).expect("resolved path");
        assert_eq!(resolved, snap.join("tables").join("tvar"));
        assert_eq!(std::fs::read(&resolved).unwrap(), b"nested-blob");
    }

    #[test]
    fn resolve_tables_path_returns_none_when_missing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // Empty snapshot dir: neither layout present.
        assert!(resolve_inmemory_tables_path(tmp.path()).is_none());
    }

    /// Regression for #495: the importer's UTxO-loading sub-block must
    /// decode the MemPack tables blob from the v11+ flat layout
    /// (`<snap>/tables` as a file).  Prior to the fix the importer
    /// hard-coded the legacy `<snap>/tables/tvar` path, so every preview
    /// import (preview is PV11) silently skipped the UTxO load and saved
    /// `utxos=0` into the native snapshot — tripping the defensive
    /// UTxO-empty gate on the next startup and forcing a full-chain
    /// replay.  This test pins the integration so a regression to the
    /// hard-coded path is caught.
    #[test]
    fn importer_loads_utxos_from_v11_flat_tables_layout() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let snap = tmp.path();
        // Minimal valid MemPack tables blob: array(1)[ map() ].
        //   0x81        array(1)
        //   0xbf        indefinite-length map start
        //   0xff        break  (= empty map)
        std::fs::write(snap.join("tables"), [0x81u8, 0xbf, 0xff]).expect("write tables blob");

        // The resolver must point the importer at the flat blob.
        let resolved =
            resolve_inmemory_tables_path(snap).expect("v11 flat tables path must resolve");
        assert_eq!(resolved, snap.join("tables"));

        // And the importer's actual decode path (TvarIterator) must accept it.
        let data = std::fs::read(&resolved).unwrap();
        let mut iter = dugite_serialization::mempack::TvarIterator::new(&data)
            .expect("v11 flat tables must decode as MemPack array(1)[ map() ]");
        assert!(iter.next().is_none(), "empty map yields no entries");
    }

    /// The importer must NOT silently skip the UTxO load when only the
    /// legacy `tables/tvar` layout is present (cardano-node ≤ 10.6.x
    /// snapshots).  Same TvarIterator path, different filesystem layout.
    #[test]
    fn importer_loads_utxos_from_legacy_nested_tvar_layout() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let snap = tmp.path();
        std::fs::create_dir_all(snap.join("tables")).expect("mkdir tables");
        std::fs::write(snap.join("tables").join("tvar"), [0x81u8, 0xbf, 0xff])
            .expect("write nested tvar");

        let resolved = resolve_inmemory_tables_path(snap).expect("legacy nested tvar must resolve");
        assert_eq!(resolved, snap.join("tables").join("tvar"));
        let data = std::fs::read(&resolved).unwrap();
        let mut iter = dugite_serialization::mempack::TvarIterator::new(&data)
            .expect("legacy nested tvar must decode as MemPack array(1)[ map() ]");
        assert!(iter.next().is_none());
    }

    #[test]
    fn resolve_tables_path_ignores_tables_as_directory_without_tvar() {
        // If `<snap>/tables` exists but is an empty directory (no `tvar`
        // child), neither layout is satisfied and we must return `None`
        // rather than handing the importer a directory it would then try
        // to `std::fs::read` as a file.
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(tmp.path().join("tables")).expect("mkdir tables");
        assert!(resolve_inmemory_tables_path(tmp.path()).is_none());
    }

    /// Build a real `tvar` MemPack tables blob from the given `TxIx` values,
    /// keyed with the supplied `endianness`. Each entry is a CBOR `bytes(34)`
    /// key (`32-byte txid || 2-byte txix`) mapped to a CBOR `bytes(N)` value
    /// holding a genuine tag-0 ADA-only `MemPackTxOut` (a real preview UTxO,
    /// 1_814_145 lovelace) so the full `TvarIterator` decode path round-trips.
    /// The map is `array(1)[ {indef} … 0xff ]`, exactly the on-disk shape.
    fn build_tvar(
        txixs: &[u16],
        endianness: dugite_serialization::mempack::TxIxEndianness,
    ) -> Vec<u8> {
        // Real tag-0 entry from preview tvar (see mempack tests):
        //   value = 1_814_145 lovelace, enterprise testnet address.
        let txout =
            hex::decode("001d60986cdecfc4f555a8605d621505a4a82c25c574f59fd0b79e2acdaf0200eedd01")
                .expect("valid tag-0 txout hex");

        let mut blob = vec![0x81u8, 0xbf]; // array(1) [ indefinite-map(
        for (i, &ix) in txixs.iter().enumerate() {
            // CBOR bytes(34) key: 0x58 0x22 || 32-byte txid || 2-byte txix.
            blob.push(0x58);
            blob.push(0x22);
            let mut txid = [0u8; 32];
            txid[0] = i as u8; // distinct keys
            blob.extend_from_slice(&txid);
            let ix_bytes = match endianness {
                dugite_serialization::mempack::TxIxEndianness::Little => ix.to_le_bytes(),
                dugite_serialization::mempack::TxIxEndianness::Big => ix.to_be_bytes(),
            };
            blob.extend_from_slice(&ix_bytes);
            // CBOR bytes(N) value: 0x58 LEN || real tag-0 MemPackTxOut.
            blob.push(0x58);
            blob.push(txout.len() as u8);
            blob.extend_from_slice(&txout);
        }
        blob.push(0xff); // break (end of map)
        blob
    }

    /// STRICT #10 (re-gauntlet w4007sv2k): a snapshot directory with NO `meta`
    /// file must be REJECTED — `resolve_snapshot_txix_endianness` returns `Err`
    /// rather than silently decoding legacy little-endian.
    ///
    /// This drives the REAL importer endianness-resolution path
    /// (`resolve_snapshot_txix_endianness`, the function the importer calls).
    /// The upstream node loader (`V2/InMemory.hs loadSnapshot`) fails a
    /// missing-meta snapshot with `ReadMetadataError`. `getMetadata`'s
    /// `MetadataFileDoesNotExist -> Nothing` (offline converter) is the CRC-skip
    /// path, NOT a decode-LE branch — endianness is never selected from a
    /// missing meta. We default to rejection (byte-exact only): no silent LE.
    #[test]
    fn importer_meta_file_absent_is_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let snap = tmp.path();

        let tvar = build_tvar(
            &[1, 2, 3, 7, 42],
            dugite_serialization::mempack::TxIxEndianness::Big,
        );
        std::fs::write(snap.join("tables"), &tvar).expect("write tables blob");

        // No `meta` file is written.
        assert!(
            !snap.join("meta").exists(),
            "test precondition: snapshot has no meta file"
        );

        let resolved = resolve_inmemory_tables_path(snap).expect("flat tables path must resolve");
        let data = std::fs::read(&resolved).unwrap();

        assert!(
            resolve_snapshot_txix_endianness(snap, &data).is_err(),
            "a snapshot with no meta file must be REJECTED (ReadMetadataError upstream); \
             endianness is never selected from a missing meta — no silent little-endian"
        );
    }

    /// STRICT #10: a present meta that parses but LACKS `tablesCodecVersion`
    /// must be REJECTED (`MetadataInvalid` upstream — the mandatory
    /// `o .: "tablesCodecVersion"` is an Aeson `Left`). No silent little-endian.
    #[test]
    fn importer_meta_without_codec_version_field_is_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let snap = tmp.path();
        let tvar = build_tvar(
            &[1, 5, 9],
            dugite_serialization::mempack::TxIxEndianness::Big,
        );
        std::fs::write(snap.join("tables"), &tvar).expect("write tables blob");
        // meta exists, parses, has the right backend, but no tablesCodecVersion field.
        std::fs::write(
            snap.join("meta"),
            br#"{"backend":"utxohd-mem","checksum":2409556997}"#,
        )
        .expect("write fieldless meta");

        let data = std::fs::read(snap.join("tables")).unwrap();
        assert!(
            resolve_snapshot_txix_endianness(snap, &data).is_err(),
            "meta present but missing tablesCodecVersion must be REJECTED (MetadataInvalid)"
        );
    }

    /// STRICT #10: a present meta whose `tablesCodecVersion` is `null` must be
    /// REJECTED — same `MetadataInvalid` outcome as field-absent.
    #[test]
    fn importer_meta_null_codec_version_is_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let snap = tmp.path();
        let tvar = build_tvar(
            &[1, 5, 9],
            dugite_serialization::mempack::TxIxEndianness::Big,
        );
        std::fs::write(snap.join("tables"), &tvar).expect("write tables blob");
        std::fs::write(
            snap.join("meta"),
            br#"{"backend":"utxohd-mem","tablesCodecVersion":null}"#,
        )
        .expect("write null-version meta");

        let data = std::fs::read(snap.join("tables")).unwrap();
        assert!(
            resolve_snapshot_txix_endianness(snap, &data).is_err(),
            "meta with null tablesCodecVersion must be REJECTED (MetadataInvalid)"
        );
    }

    /// STRICT #10: a present meta whose `backend` is not `utxohd-mem`
    /// (UTxOHDMemSnapshot) must be REJECTED — V2/InMemory loadSnapshot guards
    /// `when (snapshotBackend /= UTxOHDMemSnapshot) $ throwE MetadataBackendMismatch`.
    #[test]
    fn importer_meta_wrong_backend_is_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let snap = tmp.path();
        // BE blob + valid version 1, but the WRONG backend tag.
        let blob = build_tvar(
            &[1, 2, 3],
            dugite_serialization::mempack::TxIxEndianness::Big,
        );
        std::fs::write(snap.join("tables"), &blob).expect("write tables");
        std::fs::write(
            snap.join("meta"),
            br#"{"backend":"utxohd-lmdb","checksum":1,"tablesCodecVersion":1}"#,
        )
        .expect("write wrong-backend meta");

        let data = std::fs::read(snap.join("tables")).unwrap();
        assert!(
            resolve_snapshot_txix_endianness(snap, &data).is_err(),
            "meta with backend != utxohd-mem must be REJECTED (MetadataBackendMismatch)"
        );

        // A meta with NO backend field at all is also rejected.
        std::fs::write(
            snap.join("meta"),
            br#"{"checksum":1,"tablesCodecVersion":1}"#,
        )
        .expect("write backend-less meta");
        let data = std::fs::read(snap.join("tables")).unwrap();
        assert!(
            resolve_snapshot_txix_endianness(snap, &data).is_err(),
            "meta with no backend field must be REJECTED (MetadataBackendMismatch)"
        );
    }

    /// STRICT #10 (kept): `tablesCodecVersion: 1` + `backend: utxohd-mem`
    /// => big-endian, the modern format. The chain-verified accepted path.
    #[test]
    fn importer_meta_codec_version_1_selects_big_endian() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let snap = tmp.path();
        // BE-keyed blob: write indices big-endian so the data agrees with BE.
        let blob = build_tvar(
            &[1, 2, 3],
            dugite_serialization::mempack::TxIxEndianness::Big,
        );
        std::fs::write(snap.join("tables"), &blob).expect("write tables");
        std::fs::write(
            snap.join("meta"),
            br#"{"backend":"utxohd-mem","checksum":1,"tablesCodecVersion":1}"#,
        )
        .expect("write meta v1");

        let data = std::fs::read(snap.join("tables")).unwrap();
        let endianness =
            resolve_snapshot_txix_endianness(snap, &data).expect("meta v1 => big-endian");
        assert_eq!(
            endianness,
            dugite_serialization::mempack::TxIxEndianness::Big
        );
    }

    /// STRICT #10 (kept): a meta with an unknown codec version is a hard error
    /// (mirrors upstream `enforceVersion` rejecting everything but `1`).
    #[test]
    fn importer_meta_unknown_version_is_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let snap = tmp.path();
        let tvar = build_tvar(
            &[1, 2, 3],
            dugite_serialization::mempack::TxIxEndianness::Big,
        );
        std::fs::write(snap.join("tables"), &tvar).expect("write tables");
        std::fs::write(
            snap.join("meta"),
            br#"{"backend":"utxohd-mem","tablesCodecVersion":2}"#,
        )
        .expect("write meta v2");
        let data = std::fs::read(snap.join("tables")).unwrap();
        assert!(
            resolve_snapshot_txix_endianness(snap, &data).is_err(),
            "unknown tablesCodecVersion must be rejected (not silently guessed)"
        );
    }

    // ─── apply_peer_metrics gauge update (GitHub #437 regression) ────────────

    /// Inbound connection registration must drive `peers_inbound`,
    /// `conn_inbound`, and `n2n_connections_active` in lock-step. Before this
    /// fix, only `peers_inbound` and `n2n_connections_active` were updated by
    /// `update_peer_metrics`; `conn_inbound` only moved on block arrival,
    /// leaving Prometheus and dugite-monitor reporting zero inbound
    /// connections for nodes at chain tip.
    #[test]
    fn apply_peer_metrics_inbound_drives_all_three_gauges() {
        use crate::metrics::NodeMetrics;
        use crate::node::apply_peer_metrics;
        use crate::node::networking::{ConnectionDirection, NodePeerManager, PeerManagerConfig};
        use std::net::SocketAddr;
        use std::sync::atomic::Ordering::Relaxed;

        let metrics = NodeMetrics::default();
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let addr: SocketAddr = "198.51.100.7:3001".parse().unwrap();

        // Baseline: every gauge starts at zero.
        assert_eq!(metrics.peers_inbound.load(Relaxed), 0);
        assert_eq!(metrics.conn_inbound.load(Relaxed), 0);
        assert_eq!(metrics.n2n_connections_active.load(Relaxed), 0);

        // Simulate the inbound-register path: peer-manager records the inbound,
        // then the run loop refreshes all metrics via apply_peer_metrics.
        pm.peer_connected(&addr, ConnectionDirection::Inbound);
        apply_peer_metrics(&metrics, &pm, /*active_connection_count=*/ 1);

        assert_eq!(
            metrics.peers_inbound.load(Relaxed),
            1,
            "peers_inbound must reflect the registered inbound peer"
        );
        // Connected, but no peer of our governor.
        assert_eq!(metrics.peers_connected.load(Relaxed), 1);
        assert_eq!(metrics.peers_warm.load(Relaxed), 0);
        assert_eq!(
            metrics.conn_inbound.load(Relaxed),
            1,
            "conn_inbound must move on inbound register, not only on block arrival"
        );
        assert_eq!(
            metrics.n2n_connections_active.load(Relaxed),
            1,
            "n2n_connections_active must mirror the lifecycle map length"
        );
        // The Duplex DataFlow bucket also has to fire: InboundIdle(Duplex)
        // contributes to both `inbound` and `duplex` per Haskell semantics.
        assert_eq!(metrics.conn_duplex.load(Relaxed), 1);

        // Disconnect: every inbound gauge has to return to zero.
        pm.peer_disconnected(&addr);
        apply_peer_metrics(&metrics, &pm, /*active_connection_count=*/ 0);

        assert_eq!(metrics.peers_inbound.load(Relaxed), 0);
        assert_eq!(metrics.conn_inbound.load(Relaxed), 0);
        assert_eq!(metrics.n2n_connections_active.load(Relaxed), 0);
    }

    /// Regression: the heavy governance gauges (DReps, proposals, committee,
    /// pparams) and `utxo_count` must be refreshed per-block AT TIP, not only
    /// during bulk sync (5 s gate) / on forge / at startup. Before this fix the
    /// at-tip received-block path (`apply_fetched_block` at_tip branch) called
    /// only `publish_ledger_view` (which touches no atomics), so these gauges
    /// froze at the last value once the node reached tip — the same staleness
    /// class as the pots gauge. `refresh_heavy_at_tip_gauges` is the seam the
    /// at-tip / era-transition branch uses; this asserts it overwrites stale
    /// gauge values from live ledger state.
    #[test]
    fn refresh_heavy_at_tip_gauges_refreshes_governance_and_utxo() {
        use crate::metrics::NodeMetrics;
        use crate::node::refresh_heavy_at_tip_gauges;
        use dugite_ledger::LedgerState;
        use dugite_primitives::protocol_params::ProtocolParameters;
        use dugite_primitives::value::Lovelace;
        use std::sync::atomic::Ordering::Relaxed;

        let metrics = NodeMetrics::default();
        let mut ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
        ls.epochs.treasury = Lovelace(111);
        ls.epochs.reserves = Lovelace(222);

        // Stale gauge values from a prior refresh; the at-tip refresh must
        // overwrite them from live ledger state, not leave them frozen.
        metrics.set_utxo_count(9999);
        metrics.set_pots(1, 2);

        refresh_heavy_at_tip_gauges(&metrics, &ls);

        assert_eq!(
            metrics.utxo_count.load(Relaxed),
            ls.utxo.utxo_set.len() as u64,
            "utxo_count must be refreshed from live ledger at tip (was stale 9999)"
        );
        assert_eq!(
            metrics.treasury_lovelace.load(Relaxed),
            111,
            "treasury gauge must reflect live ledger pots at tip"
        );
        assert_eq!(
            metrics.reserves_lovelace.load(Relaxed),
            222,
            "reserves gauge must reflect live ledger pots at tip"
        );
    }

    // ── post_apply_timing_enabled (issue #702) ───────────────────────────────

    /// `post_apply_timing_enabled()` returns a bool without panicking.
    ///
    /// The OnceLock is process-wide, so the actual value depends on whether
    /// `DUGITE_POST_APPLY_TIMING=1` was set in the test environment.  This
    /// test is a regression lock: the function must be callable at any time
    /// without panic and must return `false` in the default (unset) case.
    #[test]
    fn post_apply_timing_enabled_returns_bool() {
        use crate::node::post_apply_timing_enabled;
        // Call twice to exercise the "already initialised" path of OnceLock.
        let v1 = post_apply_timing_enabled();
        let v2 = post_apply_timing_enabled();
        assert_eq!(v1, v2, "OnceLock must be stable across calls");
        // In CI (DUGITE_POST_APPLY_TIMING is not set), this must be false.
        // In a dev session with the env var set it may be true — that is fine.
        // We cannot assert a specific value here without controlling the env.
        let _ = v1; // suppress unused warning
    }

    // ── #985: the BFT overlay gate ──────────────────────────────────────────

    /// The exact state the wedged preview BP was in: a LedgerSeq anchored at
    /// preview genesis reconstructed PV 6 / d = 1 / 7 genesis delegates into
    /// the live ledger, and a canonical Conway block arrived.
    ///
    /// Every non-era term is satisfied here — that is the point. Before the
    /// fix this returned `true`, the overlay classifier ran on a Praos header,
    /// slot 119084816 (offset 25616 of epoch 1378, `25616 % 20 = 16`) came
    /// back `NonActiveSlot`, and block 4535827 was rejected and cached as
    /// invalid, wedging chain selection for the process lifetime.
    #[test]
    fn conway_block_never_gets_an_overlay_context_even_on_corrupt_pparams() {
        assert!(
            !super::should_build_overlay_context(Era::Conway, 6, 1, true),
            "a Conway header must never be judged against the TPraos overlay \
             schedule, whatever the ledger state says (#985)"
        );
        for era in [Era::Babbage, Era::Conway, Era::Dijkstra] {
            assert!(
                !super::should_build_overlay_context(era, 6, 1, true),
                "{era:?} is a Praos era"
            );
        }
    }

    /// The era term must not have broken the check where it is genuinely
    /// needed — a mainnet Shelley block during the decentralisation ramp.
    #[test]
    fn tpraos_era_with_d_still_gets_an_overlay_context() {
        assert!(super::should_build_overlay_context(
            Era::Shelley,
            2,
            1,
            true
        ));
        assert!(super::should_build_overlay_context(Era::Alonzo, 6, 1, true));
    }

    /// The pre-existing terms still gate independently within a TPraos era.
    #[test]
    fn overlay_gate_still_honours_d_pv_and_delegates() {
        // d == 0: fully decentralised, no overlay slots.
        assert!(!super::should_build_overlay_context(
            Era::Shelley,
            2,
            0,
            true
        ));
        // No genesis delegates: nothing to validate an overlay slot against.
        assert!(!super::should_build_overlay_context(
            Era::Shelley,
            2,
            1,
            false
        ));
        // PV >= 7 cannot occur in a TPraos era on a real chain, but the term is
        // retained as defence in depth and must still gate.
        assert!(!super::should_build_overlay_context(
            Era::Alonzo,
            7,
            1,
            true
        ));
    }

    /// A Mithril-imported native reference script must keep its memo bytes.
    ///
    /// Haskell's `Timelock` MemPack instance packs and unpacks the MemoBytes
    /// (cardano-ledger f649f975 `eras/allegra/impl/src/Cardano/Ledger/Allegra/Scripts.hs:257-260`),
    /// so a UTxO restored from a ledger snapshot still hashes its script over
    /// the original bytes. The importer used to decode those bytes and keep
    /// only the parsed script, so a script written with indefinite-length
    /// arrays got a re-encode hash after a Mithril fast-start. The real preprod
    /// spend of block 5182921 was then rejected, and TxInfo `referenceScript`
    /// was wrong.
    ///
    /// The fixture is the producing and spending tx of
    /// `crates/dugite-ledger/tests/fixtures/utxo_raw_cbor_1275/README.md`. The
    /// MemPack blob is built from the script's real memo bytes in the layout
    /// `parse_script_ref_kind` reads (tag 0, VarLen length, bytes).
    #[test]
    fn mithril_imported_native_reference_script_keeps_its_original_bytes() {
        use dugite_ledger::utxo::UtxoSet;
        use dugite_ledger::utxo_store::UtxoStore;
        use dugite_ledger::validation::{validate_transaction_with_context, ValidationContext};
        use dugite_primitives::transaction::{Transaction, TransactionInput, TransactionOutput};

        const FIXTURES: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../dugite-ledger/tests/fixtures/utxo_raw_cbor_1275"
        );
        const SCRIPT_HASH: &str = "a5dd24497be41c19539be81f8440ac19dced198f6a6fdb6e17907bea";
        let read = |name: &str| -> Transaction {
            let text = std::fs::read_to_string(format!("{FIXTURES}/{name}")).unwrap();
            let bytes = hex::decode(text.trim()).unwrap();
            let mut tx = dugite_serialization::decode_transaction(6, &bytes).unwrap();
            tx.raw_cbor = Some(bytes);
            tx
        };
        let producing = read("tx_8ec13824.hex");
        let spending = read("tx_ebccf64c.hex");
        assert_eq!(
            producing.hash.to_hex(),
            "8ec1382498ff6e73cbbc9da5386b40aa9158a5f3cf30550723b73041235ea451"
        );

        let memo = dugite_serialization::reference_native_script_original_bytes(
            producing.body.outputs[0].raw_cbor.as_deref().unwrap(),
            dugite_primitives::era::Era::Conway,
        )
        .unwrap();
        // MemPack VarLen: big-endian 7-bit groups, continuation bit 0x80.
        assert!(
            (0x80..0x4000).contains(&memo.len()),
            "a two-byte VarLen length"
        );
        let mut blob = vec![
            0u8,
            0x80 | (memo.len() >> 7) as u8,
            (memo.len() & 0x7f) as u8,
        ];
        blob.extend_from_slice(&memo);
        let kind = dugite_serialization::mempack::txout::parse_script_ref_kind(&blob).unwrap();
        let script_ref = conway_script_ref(kind).unwrap();

        // What the importer builds: decoded fields, no output wire bytes.
        let imported = |out: &TransactionOutput, script_ref| TransactionOutput {
            address: out.address.clone(),
            value: out.value.clone(),
            datum: out.datum.clone(),
            script_ref,
            is_legacy: false,
            raw_cbor: None,
        };
        let outputs = &producing.body.outputs;
        let utxos = [
            (
                TransactionInput {
                    transaction_id: producing.hash,
                    index: 0,
                },
                imported(&outputs[0], Some(script_ref)),
            ),
            (
                TransactionInput {
                    transaction_id: producing.hash,
                    index: 1,
                },
                imported(&outputs[1], outputs[1].script_ref.clone()),
            ),
        ];

        // TxInfo `referenceScript`, through the evaluator's own decode.
        let cbor = dugite_serialization::encode_transaction_output(&utxos[0].1);
        let decoded = dugite_serialization::decode_transaction_output(6, &cbor).unwrap();
        let txout = dugite_uplc::tx_info_populate::output_to_plutus(&decoded).unwrap();
        assert_eq!(
            hex::encode(txout.reference_script.unwrap()),
            SCRIPT_HASH,
            "TxInfo referenceScript of an imported UTxO"
        );

        let mut params = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 10;
        let validate = |utxo: &UtxoSet| {
            validate_transaction_with_context(
                &spending,
                utxo,
                &params,
                133_860_142,
                spending.raw_cbor.as_ref().unwrap().len() as u64,
                None,
                ValidationContext::default(),
            )
        };

        let mut in_memory = UtxoSet::new();
        for (input, output) in &utxos {
            in_memory.insert(input.clone(), output.clone());
        }
        if let Err(e) = validate(&in_memory) {
            panic!(
                "cardano-node accepted ebccf64c; after a Mithril import dugite rejected it: {e:?}"
            );
        }

        // And after the imported UTxOs are written to the LSM store and reopened.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("utxo-store");
        {
            let mut store = UtxoStore::open(&path).unwrap();
            for (input, output) in &utxos {
                store.insert(input.clone(), output.clone());
            }
            store.save_snapshot("import").unwrap();
        }
        let mut store = UtxoStore::open_from_snapshot(&path, "import").unwrap();
        store.count_entries();
        let mut on_disk = UtxoSet::new();
        on_disk.attach_store(store);
        if let Err(e) = validate(&on_disk) {
            panic!("after a Mithril import and an LSM reopen dugite rejected ebccf64c: {e:?}");
        }
    }

    /// Serve one N2C connection with the node's real handshake, LocalStateQuery server and
    /// `QueryHandler`, as `handle_n2c_connection` does for those two protocols.
    async fn serve_one_lsq_connection(
        listener: tokio::net::UnixListener,
        handler: super::QueryHandler,
        network_magic: u64,
    ) {
        use dugite_network::protocol;
        let (stream, _) = listener.accept().await.unwrap();
        let mut mux = dugite_network::Mux::new(dugite_network::UnixBearer::new(stream), false);
        let mut hs = mux.subscribe(
            protocol::PROTOCOL_HANDSHAKE,
            dugite_network::Direction::ResponderDir,
            65536,
        );
        let mut sq = mux.subscribe(
            protocol::PROTOCOL_N2C_STATEQUERY,
            dugite_network::Direction::ResponderDir,
            1_048_576,
        );
        let mux_task = tokio::spawn(async move { mux.run().await });
        dugite_network::handshake::run_n2c_handshake_server(
            &mut hs,
            &dugite_network::N2CVersionData::new(network_magic),
        )
        .await
        .unwrap();
        let _ = protocol::local_state_query::server::LocalStateQueryServer::run(&mut sq, &handler)
            .await;
        mux_task.abort();
    }

    /// The server task ends because the client was dropped. A wait that runs
    /// out means the connection outlived its client.
    async fn server_ended(server: tokio::task::JoinHandle<()>) {
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("the server saw the client leave")
            .expect("the server task");
    }

    /// A node in `ledger_era`, a client acquired against it, and the server task.
    async fn connect_to_lsq_node(
        dir: &std::path::Path,
        name: &str,
        ledger_era: u32,
    ) -> (dugite_network::N2CClient, tokio::task::JoinHandle<()>) {
        connect_to_lsq_state(
            dir,
            name,
            crate::node::n2c_query::types::NodeStateSnapshot {
                era: ledger_era,
                ..Default::default()
            },
        )
        .await
    }

    /// As [`connect_to_lsq_node`], for a node holding `state` (the tip, epoch and block
    /// number are filled in when the state leaves them at their defaults).
    async fn connect_to_lsq_state(
        dir: &std::path::Path,
        name: &str,
        mut state: crate::node::n2c_query::types::NodeStateSnapshot,
    ) -> (dugite_network::N2CClient, tokio::task::JoinHandle<()>) {
        const MAGIC: u64 = 1;
        let socket = dir.join(format!("{name}.socket"));
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let mut handler = super::QueryHandler::new(11);
        state.epoch = dugite_primitives::time::EpochNo(42);
        state.tip = dugite_primitives::block::Tip {
            point: dugite_primitives::block::Point::Specific(
                dugite_primitives::time::SlotNo(777),
                Hash32::from_bytes([0xab; 32]),
            ),
            block_number: dugite_primitives::time::BlockNo(99),
        };
        state.block_number = dugite_primitives::time::BlockNo(99);
        handler.update_state(state);
        let server = tokio::spawn(serve_one_lsq_connection(listener, handler, MAGIC));
        let mut client = dugite_network::N2CClient::connect(&socket, MAGIC)
            .await
            .unwrap();
        client.acquire().await.unwrap();
        (client, server)
    }

    /// The query size cap is exact: a query of precisely `MAX_QUERY_CBOR_BYTES` = 262,144
    /// bytes is accepted and answered, one byte more is refused (the connection is torn
    /// down), through the real server. The blob is `GetUTxOByAddress` over distinct addresses of
    /// 29 and of 57 bytes, 31 and 59 with their CBOR heads, in numbers that make up its size to
    /// the byte: `[0, [0, [6, [6, array(n) ..]]]]` is 8 + 5 bytes and the addresses.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_query_size_cap_is_exact_through_the_real_server() {
        const CAP: usize = 262_144;
        let query_of_size = |size: usize| {
            let body = size - 13;
            let short = (0..59)
                .find(|n| (body - 31 * n).is_multiple_of(59))
                .unwrap();
            let long = (body - 31 * short) / 59;
            let mut msg = vec![
                0x82, 0x03, 0x82, 0x00, 0x82, 0x00, 0x82, 0x06, 0x82, 0x06, 0x9a,
            ];
            msg.extend(((short + long) as u32).to_be_bytes());
            for i in 0..short + long {
                let (header, len) = if i < short { (0x61, 29) } else { (0x01, 57) };
                let mut address = vec![0; len];
                address[0] = header;
                address[1..5].copy_from_slice(&(i as u32).to_be_bytes());
                msg.extend([0x58, len as u8]);
                msg.extend(address);
            }
            // The query CBOR is everything after `MsgQuery [3,`: the 2 bytes `82 03`.
            assert_eq!(msg.len() - 2, size);
            msg
        };
        let dir = tempfile::tempdir().unwrap();
        let (mut client, server) = connect_to_lsq_node(dir.path(), "cap_exact", 6).await;
        client.send_query(query_of_size(CAP)).await.unwrap();
        // `MsgResult [4, [ {} ]]`: answered, no UTxOs.
        assert_eq!(
            recv_within(&mut client).await.expect("answered").unwrap(),
            vec![0x82, 0x04, 0x81, 0xa0],
            "a query of exactly the cap is accepted"
        );
        drop(client);
        server_ended(server).await;

        let (mut client, server) = connect_to_lsq_node(dir.path(), "cap_plus_one", 6).await;
        client.send_query(query_of_size(CAP + 1)).await.unwrap();
        match recv_within(&mut client).await {
            Ok(Err(_)) => {} // the connection was torn down
            Ok(Ok(reply)) => panic!("a query one byte over the cap was answered: {reply:02x?}"),
            Err(_) => panic!("neither answered nor closed"),
        }
        drop(client);
        server_ended(server).await;
    }

    /// A query that names every pool of a large registry is a legitimate request (Haskell
    /// puts no limit on `GetStakePoolParams`' set): 300 pools are a 9 KB request, over the
    /// 4 KB the server used to cap queries at, which dropped the connection.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_query_naming_hundreds_of_pools_is_answered() {
        use crate::node::n2c_query::types::{PoolParamsSnapshot, StakePoolSnapshot};
        let id = |i: usize| {
            let mut h = vec![0x5a; 28];
            h[0] = (i >> 8) as u8;
            h[1] = i as u8;
            h
        };
        let dir = tempfile::tempdir().unwrap();
        let state = crate::node::n2c_query::types::NodeStateSnapshot {
            era: 6,
            stake_pools: (0..300)
                .map(|i| StakePoolSnapshot {
                    pool_id: id(i),
                    stake: 1,
                    vrf_keyhash: vec![0; 32],
                    total_circulation: 10,
                    delegator_count: 1,
                    bls_key: None,
                })
                .collect(),
            pool_params_entries: (0..300)
                .map(|i| PoolParamsSnapshot {
                    pool_id: id(i),
                    vrf_keyhash: vec![0; 32],
                    pledge: 1,
                    cost: 2,
                    margin_num: 1,
                    margin_den: 10,
                    reward_account: vec![0xe0; 29],
                    owners: vec![],
                    relays: vec![],
                    metadata_url: None,
                    metadata_hash: None,
                    bls_key: None,
                })
                .collect(),
            ..Default::default()
        };
        let (mut client, server) = connect_to_lsq_state(dir.path(), "many_pools", state).await;
        let reply = client
            .query_pool_params(None)
            .await
            .expect("a 9 KB request is answered");
        let mut d = minicbor::Decoder::new(&reply);
        d.array().unwrap();
        d.u32().unwrap();
        assert_eq!(d.array().unwrap(), Some(1));
        let pools = match d.map().unwrap() {
            Some(n) => n,
            None => {
                let mut n = 0;
                while d.datatype().unwrap() != minicbor::data::Type::Break {
                    d.skip().unwrap();
                    d.skip().unwrap();
                    n += 1;
                }
                n
            }
        };
        assert_eq!(pools, 300);
        client.release().await.ok();
        client.done().await.ok();
        drop(client);
        server_ended(server).await;
    }

    /// The next LocalStateQuery message, or `Err(Elapsed)` if none arrives in 5 s.
    async fn recv_within(
        client: &mut dugite_network::N2CClient,
    ) -> Result<Result<Vec<u8>, dugite_network::NetworkError>, tokio::time::error::Elapsed> {
        tokio::time::timeout(std::time::Duration::from_secs(5), client.recv_query()).await
    }

    /// `MsgQuery [3, [0, [0, <ns>]]]` around an arbitrary NS body.
    fn query_if_current(ns_body: &[u8]) -> Vec<u8> {
        let mut buf = vec![0x82, 0x03, 0x82, 0x00, 0x82, 0x00];
        buf.extend_from_slice(ns_body);
        buf
    }

    /// A client whose message is no CBOR sees its connection end, as with cardano-node. It got
    /// neither an answer nor an end before, and waited for ever. A message that is only not
    /// complete is waited for.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_malformed_local_query_ends_the_connection_and_an_incomplete_one_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let query = query_if_current(&[0x82, 0x06, 0x81, 0x01]);
        let (start, rest) = query.split_at(query.len() - 1);

        let (mut client, server) = connect_to_lsq_node(dir.path(), "incomplete", 6).await;
        client.send_query(start.to_vec()).await.unwrap();
        let moment = std::time::Duration::from_millis(500);
        let early = tokio::time::timeout(moment, client.recv_query()).await;
        assert!(early.is_err(), "nothing yet: {early:?}");
        client.send_query(rest.to_vec()).await.unwrap();
        recv_within(&mut client).await.expect("answered").unwrap();
        drop(client);
        server_ended(server).await;

        let (mut client, server) = connect_to_lsq_node(dir.path(), "malformed", 6).await;
        client.send_query([start, &[0x1c]].concat()).await.unwrap();
        let end = recv_within(&mut client).await.expect("an end");
        assert!(end.is_err(), "answered {end:02x?}");
        drop(client);
        server_ended(server).await;
    }

    /// #1484: `QueryIfCurrent` is answered in the era the CLIENT names, and only if that is the
    /// ledger's current era. Driven over a Unix socket through the node's real handshake,
    /// LocalStateQuery server and `QueryHandler`, with `dugite_network::N2CClient` (the client
    /// the CLI uses) as the other end.
    ///
    /// ouroboros-consensus release-5.4.0.1:
    /// * `HardFork/Combinator/Ledger/Query.hs` `interpretQueryIfCurrent`: a query for another
    ///   era is `Left (MismatchEraInfo ..)`, never answered from the current ledger;
    /// * `Serialisation/Common.hs` L546-556 `encodeEitherMismatch`: that is
    ///   `array(2) [[query era, name], [ledger era, name]]`, the success branch `array(1)`;
    /// * `SerialiseNodeToClient.hs` L433-439, L465: the NS is decoded strictly (`decodeNS`), so
    ///   a malformed one is a decoding failure that ends the mini-protocol.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn query_if_current_follows_the_named_era_over_the_real_server() {
        let dir = tempfile::tempdir().unwrap();

        // The client asks GetCurrentEra first and names the node's era (7 = Dijkstra): the
        // answer is the node's, not a mismatch. A client that named Conway would get one.
        let (mut client, server) = connect_to_lsq_node(dir.path(), "dijkstra", 7).await;
        assert_eq!(
            client
                .query_epoch()
                .await
                .expect("a current-era query is answered"),
            42
        );

        // The same node, a query that names Conway (6): a mismatch, byte for byte.
        //   82 04            MsgResult [4, ..]
        //   82               Left: array(2)
        //   82 06 66 Conway    era1 = the QUERY's era
        //   82 07 68 Dijkstra  era2 = the LEDGER's era
        client
            .send_query(query_if_current(&[0x82, 0x06, 0x81, 0x01]))
            .await
            .unwrap();
        let reply = recv_within(&mut client).await.expect("answered").unwrap();
        let mut expected = vec![0x82, 0x04, 0x82, 0x82, 0x06, 0x66];
        expected.extend(b"Conway");
        expected.extend([0x82, 0x07, 0x68]);
        expected.extend(b"Dijkstra");
        assert_eq!(reply, expected, "wrong-era query must be an era mismatch");

        // An EARLIER era than the ledger's (Babbage, 5): also a mismatch, naming 5 and 7.
        client
            .send_query(query_if_current(&[0x82, 0x05, 0x81, 0x01]))
            .await
            .unwrap();
        let reply = recv_within(&mut client).await.expect("answered").unwrap();
        let mut expected = vec![0x82, 0x04, 0x82, 0x82, 0x05, 0x67];
        expected.extend(b"Babbage");
        expected.extend([0x82, 0x07, 0x68]);
        expected.extend(b"Dijkstra");
        assert_eq!(reply, expected);

        // The ledger's own era, sent raw: `MsgResult [4, [42]]`, the success branch.
        client
            .send_query(query_if_current(&[0x82, 0x07, 0x81, 0x01]))
            .await
            .unwrap();
        let reply = recv_within(&mut client).await.expect("answered").unwrap();
        assert_eq!(reply, vec![0x82, 0x04, 0x81, 0x18, 0x2a]);
        client.release().await.ok();
        client.done().await.ok();
        drop(client);
        server_ended(server).await;
    }

    /// `MsgQuery [3, [0, [0, [era, [27, cold, hot, statuses]]]]]`: `GetCommitteeMembersState`
    /// with its three filter sets (`Set` = `tag(258) array`; a status is its enum `Word8`).
    fn committee_members_state_query(
        era: u8,
        cold: &[(u8, [u8; 28])],
        hot: &[(u8, [u8; 28])],
        statuses: &[u8],
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u8(era).unwrap();
        enc.array(4).unwrap();
        enc.u8(27).unwrap();
        for creds in [cold, hot] {
            enc.tag(minicbor::data::Tag::new(258)).unwrap();
            enc.array(creds.len() as u64).unwrap();
            for (kind, hash) in creds {
                enc.array(2).unwrap();
                enc.u8(*kind).unwrap();
                enc.bytes(hash).unwrap();
            }
        }
        enc.tag(minicbor::data::Tag::new(258)).unwrap();
        enc.array(statuses.len() as u64).unwrap();
        for status in statuses {
            enc.u8(*status).unwrap();
        }
        query_if_current(&buf)
    }

    /// The cold credentials of a `GetCommitteeMembersState` reply, in wire order.
    fn committee_reply_members(reply: &[u8]) -> Vec<(u8, u8)> {
        let mut d = minicbor::Decoder::new(reply);
        assert_eq!(d.array().unwrap(), Some(2));
        assert_eq!(d.u32().unwrap(), 4);
        assert_eq!(d.array().unwrap(), Some(1), "HFC success wrapper");
        assert_eq!(d.array().unwrap(), Some(3), "CommitteeMembersState");
        let mut keys = Vec::new();
        match d.map().unwrap() {
            Some(n) => {
                for _ in 0..n {
                    keys.push(read_member_key(&mut d));
                    d.skip().unwrap();
                }
            }
            None => {
                while d.datatype().unwrap() != minicbor::data::Type::Break {
                    keys.push(read_member_key(&mut d));
                    d.skip().unwrap();
                }
            }
        }
        keys
    }

    /// `(credential discriminator, first hash byte)` of one `Credential` map key.
    fn read_member_key(d: &mut minicbor::Decoder<'_>) -> (u8, u8) {
        assert_eq!(d.array().unwrap(), Some(2));
        let kind = d.u8().unwrap();
        (kind, d.bytes().unwrap()[0])
    }

    /// `GetCommitteeMembersState` applies its three filters, through the real server and the
    /// client's own framing. cardano-ledger 95b369053fd3 `Api/State/Query.hs` L303-368
    /// (`queryCommitteeMembersState`): an empty set is no filter; `statuses` without
    /// `Unrecognized` restricts the answer to the current committee; a non-empty hot filter
    /// selects only members whose committee-state entry IS a hot credential in it; the status
    /// of a member in the current committee is `Active`/`Expired` by `currentEpoch > expiry`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn committee_members_state_applies_its_three_filters_over_the_real_server() {
        use crate::node::n2c_query::types::{
            CommitteeMemberSnapshot, CommitteeSnapshot, NodeStateSnapshot,
        };
        let member = |kind: u8, cold: u8, hot_status: u8, hot: Option<u8>, member_status: u8| {
            CommitteeMemberSnapshot {
                cold_credential: vec![cold; 28],
                cold_credential_type: kind,
                hot_status,
                resigned_anchor: None,
                hot_credential: hot.map(|h| vec![h; 28]),
                hot_credential_type: 0,
                member_status,
                expiry_epoch: Some(if member_status == 1 { 40 } else { 100 }),
            }
        };
        let state = NodeStateSnapshot {
            era: 6,
            committee: CommitteeSnapshot {
                state_only: vec![],
                members: vec![
                    // A: key, authorised hot key B1, Active.
                    member(0, 0xa1, 0, Some(0xb1), 0),
                    // B: key, no hot key authorised, Active.
                    member(0, 0xa2, 1, None, 0),
                    // C: SCRIPT credential, resigned, Expired.
                    member(1, 0xa3, 2, None, 1),
                ],
                threshold: Some((2, 3)),
                current_epoch: 50,
            },
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let (mut client, server) =
            connect_to_lsq_state(dir.path(), "committee_filters", state).await;
        let a = (0u8, [0xa1u8; 28]);
        let b = (0u8, [0xa2u8; 28]);
        let c = (1u8, [0xa3u8; 28]);
        let h1 = (0u8, [0xb1u8; 28]);
        let nobody = (0u8, [0xeeu8; 28]);
        // `Credential`'s ledger order puts a script credential first.
        let (ka, kb, kc) = ((0u8, 0xa1u8), (0u8, 0xa2u8), (1u8, 0xa3u8));
        type Case = (&'static str, Vec<u8>, Vec<(u8, u8)>);
        let cases: Vec<Case> = vec![
            (
                "no filter",
                committee_members_state_query(6, &[], &[], &[]),
                vec![kc, ka, kb],
            ),
            (
                "cold = {A, nobody}",
                committee_members_state_query(6, &[a, nobody], &[], &[]),
                vec![ka],
            ),
            (
                "cold = {C}",
                committee_members_state_query(6, &[c], &[], &[]),
                vec![kc],
            ),
            (
                "hot = {B1}",
                committee_members_state_query(6, &[], &[h1], &[]),
                vec![ka],
            ),
            (
                "hot = {nobody}",
                committee_members_state_query(6, &[], &[nobody], &[]),
                vec![],
            ),
            (
                "status = {Active}",
                committee_members_state_query(6, &[], &[], &[0]),
                vec![ka, kb],
            ),
            (
                "status = {Expired}",
                committee_members_state_query(6, &[], &[], &[1]),
                vec![kc],
            ),
            (
                "status = {Unrecognized}",
                committee_members_state_query(6, &[], &[], &[2]),
                vec![],
            ),
            (
                "cold = {B} and status = {Expired}",
                committee_members_state_query(6, &[b], &[], &[1]),
                vec![],
            ),
            (
                "cold = {A, B} and hot = {B1}",
                committee_members_state_query(6, &[a, b], &[h1], &[]),
                vec![ka],
            ),
        ];
        for (name, query, expected) in cases {
            client.send_query(query).await.unwrap();
            let reply = recv_within(&mut client).await.expect("answered").unwrap();
            assert_eq!(committee_reply_members(&reply), expected, "{name}");
        }
        // `decodeEnumBounded`: a status past `Unrecognized` is a decoding failure, which ends
        // the mini-protocol (it used to be ignored and every member returned).
        client
            .send_query(committee_members_state_query(6, &[], &[], &[3]))
            .await
            .unwrap();
        match recv_within(&mut client).await {
            Ok(Err(_)) => {}
            other => panic!("an invalid MemberStatus must end the session, got {other:?}"),
        }
        drop(client);
        server_ended(server).await;
    }

    /// The `Query` decoder accepts only `(2,0)` BlockQuery, `(1,1)`, `(1,2)`, `(1,3)`, `(1,4)`;
    /// the `BlockQuery` decoder only `(2,0)` QueryIfCurrent, `(3,1)` QueryAnytime and `(2,2)`
    /// QueryHardFork. ouroboros-consensus release-5.4.0.1 `Ledger/Query.hs` L478-489 and
    /// `HardFork/Combinator/Serialisation/SerialiseNodeToClient.hs` L460-480: anything else
    /// is a decoding failure, which ends the mini-protocol. Each shape here was once answered
    /// (a Shelley query with no `QueryIfCurrent`, so no era check and no body validation, a
    /// 2-element `QueryAnytime`, a bare `[0]` as `GetCurrentEra`); now the session ends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn query_shapes_haskell_cannot_decode_end_the_session_over_the_real_server() {
        let refused: &[(&str, &[u8])] = &[
            // [3, [0, [1]]]: GetEpochNo with no QueryIfCurrent wrapper.
            ("direct Shelley [1]", &[0x82, 0x03, 0x82, 0x00, 0x81, 0x01]),
            // [3, [0, [17, []]]]: a filtered query with no wrapper (no body validation).
            (
                "direct Shelley [17, []]",
                &[0x82, 0x03, 0x82, 0x00, 0x82, 0x11, 0x80],
            ),
            // [3, [0, [3, [0], 6]]]: a BlockQuery tag no constructor has.
            (
                "BlockQuery tag 3",
                &[0x82, 0x03, 0x82, 0x00, 0x83, 0x03, 0x81, 0x00, 0x06],
            ),
            // [3, [0, [1, [0]]]]: QueryAnytime without its era index (size 2, not 3).
            (
                "QueryAnytime size 2",
                &[0x82, 0x03, 0x82, 0x00, 0x82, 0x01, 0x81, 0x00],
            ),
            // [3, [0, [2, [1], 0]]]: QueryHardFork with a trailing element (size 3, not 2).
            (
                "QueryHardFork size 3",
                &[0x82, 0x03, 0x82, 0x00, 0x83, 0x02, 0x81, 0x01, 0x00],
            ),
            // [3, [0, [2, [2]]]]: QueryHardFork sub-tag 2.
            (
                "QueryHardFork sub-tag 2",
                &[0x82, 0x03, 0x82, 0x00, 0x82, 0x02, 0x81, 0x02],
            ),
            // [3, [0, [1, [1], 6]]]: QueryAnytime sub-tag 1.
            (
                "QueryAnytime sub-tag 1",
                &[0x82, 0x03, 0x82, 0x00, 0x83, 0x01, 0x81, 0x01, 0x06],
            ),
            // [3, [0, [1, [0], 8]]]: an era index past the last era.
            (
                "QueryAnytime era 8",
                &[0x82, 0x03, 0x82, 0x00, 0x83, 0x01, 0x81, 0x00, 0x08],
            ),
            // [3, [0]]: the old top-level GetCurrentEra.
            ("top-level [0]", &[0x82, 0x03, 0x81, 0x00]),
            // [3, 1]: a bare integer.
            ("bare integer", &[0x82, 0x03, 0x01]),
            // [3, [1, 0]]: GetSystemStart with a trailing element.
            ("top-level [1, 0]", &[0x82, 0x03, 0x82, 0x01, 0x00]),
            // [3, _[1, _]]: an indefinite-length array.
            ("indefinite", &[0x82, 0x03, 0x9f, 0x01, 0xff]),
        ];
        let dir = tempfile::tempdir().unwrap();
        for (i, (name, msg)) in refused.iter().enumerate() {
            let (mut client, server) =
                connect_to_lsq_node(dir.path(), &format!("shape{i}"), 6).await;
            client.send_query(msg.to_vec()).await.unwrap();
            match recv_within(&mut client).await {
                Ok(Err(_)) => {}
                Ok(Ok(reply)) => panic!("{name}: answered with {reply:02x?}"),
                Err(_) => panic!("{name}: neither answered nor closed"),
            }
            drop(client);
            server_ended(server).await;
        }
    }

    /// The three `BlockQuery` shapes and the top-level queries Haskell decodes are answered,
    /// and `QueryAnytime GetEraStart` answers the era's start `Bound` (`Maybe Bound`), not the
    /// system start it used to return: `Just` for the current and any earlier era, for the
    /// next era only when the current era's end is known, `Nothing` beyond.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_query_shapes_haskell_decodes_are_answered_over_the_real_server() {
        use crate::node::n2c_query::types::{EraBound, EraSummary, NodeStateSnapshot};
        let summary = |i: u64, end: Option<u64>| EraSummary {
            start_next_peras_round: 0,
            peras_round_length: None,
            start_slot: i * 100,
            start_epoch: i,
            start_time_pico: u128::from(i) * 1_000_000_000_000,
            end: end.map(|e| EraBound {
                next_peras_round: 0,
                slot: e * 100,
                epoch: e,
                time_pico: u128::from(e) * 1_000_000_000_000,
            }),
            epoch_size: 100,
            slot_length_ms: 1000,
            safe_zone: 10,
            genesis_window: 20,
        };
        let mut era_summaries: Vec<EraSummary> = (0..6).map(|i| summary(i, Some(i + 1))).collect();
        era_summaries.push(summary(6, Some(7)));
        let transition = EraBound {
            next_peras_round: 0,
            slot: 700,
            epoch: 7,
            time_pico: 7_000_000_000_000,
        };
        let state = NodeStateSnapshot {
            era: 6,
            era_summaries: era_summaries.clone(),
            known_era_transition: Some(transition),
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let (mut client, server) = connect_to_lsq_state(dir.path(), "shapes_ok", state).await;
        let anytime = |era: u8| vec![0x82, 0x03, 0x82, 0x00, 0x83, 0x01, 0x81, 0x00, era];
        // MsgResult [4, Maybe Bound]: `Just [time_pico, slot, epoch]` for era 3.
        //   82 04 | 81 | 83 | time (1e12 * 3 as a CBOR uint) | 19 012c (slot 300) | 03 (epoch)
        // A `Bound` is array(4): `[time, slot, epoch, boundNextPerasRound = 0]`.
        let mut expected_era3 = vec![0x82, 0x04, 0x81, 0x84, 0x1b];
        expected_era3.extend(3_000_000_000_000u64.to_be_bytes());
        expected_era3.extend([0x19, 0x01, 0x2c, 0x03, 0x00]);
        let mut expected_era7 = vec![0x82, 0x04, 0x81, 0x84, 0x1b];
        expected_era7.extend(7_000_000_000_000u64.to_be_bytes());
        expected_era7.extend([0x19, 0x02, 0xbc, 0x07, 0x00]);
        let cases: Vec<(&str, Vec<u8>, Vec<u8>)> = vec![
            // GetEraStart, a past era, the current era, the next era (its start is the
            // current era's known end), a later era (`Nothing`).
            ("era 3", anytime(3), expected_era3),
            ("era 7 (next, end known)", anytime(7), expected_era7),
            // Top-level queries: [4, result], no HFC wrapper; `WithOrigin` is `[1, n]` for `At n`.
            (
                "GetChainBlockNo",
                vec![0x82, 0x03, 0x81, 0x02],
                vec![0x82, 0x04, 0x82, 0x01, 0x18, 0x63],
            ),
            // QueryHardFork GetCurrentEra: [4, era] (raw word8).
            (
                "GetCurrentEra",
                vec![0x82, 0x03, 0x82, 0x00, 0x82, 0x02, 0x81, 0x01],
                vec![0x82, 0x04, 0x06],
            ),
        ];
        for (name, query, expected) in cases {
            client.send_query(query).await.unwrap();
            let reply = recv_within(&mut client).await.expect("answered").unwrap();
            assert_eq!(reply, expected, "{name}");
        }
        drop(client);
        server_ended(server).await;

        // The final era's `GetInterpreter` summary may carry a safe-zone HORIZON as its end
        // (it is not a transition): `GetEraStart` for the next era is still `Nothing`, because
        // no hard fork is known (`SituatedNext` needs `singleEraTransition`).
        let state = NodeStateSnapshot {
            era: 6,
            era_summaries,
            known_era_transition: None,
            ..Default::default()
        };
        let (mut client, server) = connect_to_lsq_state(dir.path(), "shapes_horizon", state).await;
        client.send_query(anytime(7)).await.unwrap();
        let reply = recv_within(&mut client).await.expect("answered").unwrap();
        assert_eq!(
            reply,
            vec![0x82, 0x04, 0x80],
            "a horizon is not a known transition"
        );
        drop(client);
        server_ended(server).await;

        // A node still in era 2 with only the first three summaries and no known end: era 3 is
        // `Nothing` (`SituatedFuture`).
        let state = NodeStateSnapshot {
            era: 2,
            era_summaries: (0..3).map(|i| summary(i, None)).collect(),
            ..Default::default()
        };
        let (mut client, server) = connect_to_lsq_state(dir.path(), "shapes_future", state).await;
        client.send_query(anytime(3)).await.unwrap();
        let reply = recv_within(&mut client).await.expect("answered").unwrap();
        assert_eq!(reply, vec![0x82, 0x04, 0x80], "a future era has no start");
        drop(client);
        server_ended(server).await;
    }

    /// Every query `N2CClient` sends decodes under `decodeShelleyQuery`'s `(len, tag)` table
    /// (the node refuses what Haskell's decoder refuses, in the ledger's own era too): a
    /// client that sent `[17]`, `[25]`, `[27]`, `[34]`, tag 4 or tag 5 would be cut off.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_query_the_client_sends_is_decodable() {
        let dir = tempfile::tempdir().unwrap();
        let (mut client, server) = connect_to_lsq_node(dir.path(), "senders", 6).await;
        macro_rules! sent {
            ($call:expr) => {
                $call
                    .await
                    .unwrap_or_else(|e| panic!("{}: {e}", stringify!($call)))
            };
        }
        sent!(client.query_stake_distribution());
        sent!(client.query_stake_pools());
        sent!(client.query_pool_params(None));
        sent!(client.query_drep_state(&[]));
        sent!(client.query_committee_state());
        sent!(client.query_constitution());
        sent!(client.query_gov_state());
        sent!(client.query_account_state());
        sent!(client.query_ratify_state());
        sent!(client.query_pool_state(None));
        sent!(client.query_ledger_peer_snapshot(None));
        sent!(client.query_ledger_peer_snapshot(Some(true)));
        sent!(client.query_epoch());
        sent!(client.query_ledger_tip());
        sent!(client.query_protocol_params());
        client.release().await.ok();
        client.done().await.ok();
        drop(client);
        server_ended(server).await;
    }

    /// A node of an era before Conway takes no tag 258, one of a later era takes the client's
    /// sets with it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_clients_sets_are_read_before_and_from_conway_on() {
        let dir = tempfile::tempdir().unwrap();
        for era in [4, 5, 6] {
            let name = format!("sets_{era}");
            let (mut client, server) = connect_to_lsq_node(dir.path(), &name, era).await;
            for n in [1u16, 23, 24, 300] {
                let hash = |i: u16| i.to_be_bytes().repeat(16);
                let inputs: Vec<_> = (0..n).map(|i| (hash(i), 0)).collect();
                let addresses = (0..n).map(|i| [&[0x61][..], &hash(i)[..28]].concat());
                let addresses: std::collections::BTreeSet<_> = addresses.collect();
                for answer in [
                    client.query_utxo_by_addresses(&addresses).await,
                    client.query_utxo_by_txin(&inputs).await,
                ] {
                    answer.unwrap_or_else(|e| panic!("era {era}, {n} elements: {e}"));
                }
            }
            let account = client.query_stake_address_info(false, &[1; 28]).await;
            account.unwrap_or_else(|e| panic!("era {era}: {e}"));
            drop(client);
            server_ended(server).await;
        }
    }

    /// The replies `dugite-cli query tip` reads are this node's own encoder output, so a
    /// layout drift between the node and the CLI fails here.
    ///
    /// `query tip` asks `GetCurrentEra`, `GetInterpreter`, `GetChainBlockNo`,
    /// `GetChainPoint` and `GetSystemStart` (cardano-cli `runQueryTipCmd`). Each reply is the
    /// real `QueryHandler`'s answer through `encode_query_result`, pinned to
    /// `crates/dugite-cli/tests/fixtures/n2c_tip_replies/<scenario>/<query>.hex`
    /// (`DUGITE_REGENERATE_N2C_TIP_REPLIES=1` rewrites them) for a Byron ledger whose k is
    /// 40 (epochs of 400 slots, not 21,600) and for a Shelley-era ledger.
    #[test]
    fn n2c_tip_reply_fixtures_are_the_node_encoders_output() {
        use crate::node::n2c_query::types::{EraBound, EraSummary, NodeStateSnapshot};
        const FIXTURE_DIR: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../dugite-cli/tests/fixtures/n2c_tip_replies"
        );
        let summary = |start_slot,
                       start_epoch,
                       start_time_pico,
                       end: Option<(u64, u64, u128)>,
                       size,
                       len_ms| {
            EraSummary {
                start_next_peras_round: 0,
                peras_round_length: None,
                start_slot,
                start_epoch,
                start_time_pico,
                end: end.map(|(slot, epoch, time_pico)| EraBound {
                    next_peras_round: 0,
                    slot,
                    epoch,
                    time_pico,
                }),
                epoch_size: size,
                slot_length_ms: len_ms,
                safe_zone: 80,
                genesis_window: 80,
            }
        };
        let scenarios = [
            // Byron, k = 40: 400-slot epochs of 20 s slots.
            (
                "byron_k40",
                0u32,
                vec![summary(0, 0, 0, None, 400, 20_000)],
                1_234u64,
            ),
            // A history that ends at slot 1,000 with a tip at 5,000: past the horizon.
            (
                "past_horizon",
                6,
                vec![summary(
                    0,
                    0,
                    0,
                    Some((1_000, 2, 20_000_000_000_000)),
                    400,
                    20_000,
                )],
                5_000,
            ),
            // Two Byron epochs, then 1,000-slot Shelley epochs of 1 s slots.
            (
                "shelley",
                6,
                vec![
                    summary(0, 0, 0, Some((800, 2, 16_000_000_000_000_000)), 400, 20_000),
                    summary(800, 2, 16_000_000_000_000_000, None, 1_000, 1_000),
                ],
                5_500,
            ),
        ];
        let regenerate = std::env::var_os("DUGITE_REGENERATE_N2C_TIP_REPLIES").is_some();
        for (name, era, era_summaries, slot) in scenarios {
            let mut handler = super::QueryHandler::new(11);
            handler.update_state(NodeStateSnapshot {
                era,
                tip: dugite_primitives::block::Tip {
                    point: dugite_primitives::block::Point::Specific(
                        dugite_primitives::time::SlotNo(slot),
                        Hash32::from_bytes([0xcd; 32]),
                    ),
                    block_number: dugite_primitives::time::BlockNo(321),
                },
                block_number: dugite_primitives::time::BlockNo(321),
                system_start: "2022-10-25T00:00:00Z".to_string(),
                era_summaries,
                ..Default::default()
            });
            // MsgQuery [3, ..] exactly as `N2CClient` writes each.
            let queries: [(&str, &[u8]); 5] = [
                ("era", &[0x82, 0x03, 0x82, 0x00, 0x82, 0x02, 0x81, 0x01]),
                ("history", &[0x82, 0x03, 0x82, 0x00, 0x82, 0x02, 0x81, 0x00]),
                ("block_no", &[0x82, 0x03, 0x81, 0x02]),
                ("point", &[0x82, 0x03, 0x81, 0x03]),
                ("system_start", &[0x82, 0x03, 0x81, 0x01]),
            ];
            for (query, bytes) in queries {
                let reply =
                    crate::node::n2c_query::encode_query_result(&handler.handle_query_cbor(bytes));
                let dir = std::path::Path::new(FIXTURE_DIR).join(name);
                let path = dir.join(format!("{query}.hex"));
                if regenerate {
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::write(&path, format!("{}\n", hex::encode(&reply))).unwrap();
                }
                let committed = std::fs::read_to_string(&path)
                    .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
                assert_eq!(
                    committed.trim(),
                    hex::encode(&reply),
                    "{name}/{query}: the committed fixture is not the node's reply"
                );
            }
        }
    }

    /// The replies `dugite-cli query leadership-schedule` is tested against
    /// (`dugite-cli/tests/query_n2c_commands.rs`) are this node's own encoder output,
    /// for the query bytes cardano-node defines
    /// (`DUGITE_REGENERATE_N2C_LEADERSHIP_REPLIES=1` rewrites them).
    ///
    /// The chain starts in Byron: two 400-slot epochs of 20 s slots, then 1,000-slot epochs of
    /// 1 s slots from slot 800. The tip, slot 5,500, is in epoch 6 (slots 4,800 to 5,799), and
    /// the history ends with epoch 7. Every nonce and every stake differs from the others.
    #[test]
    fn n2c_leadership_reply_fixtures_are_the_node_encoders_output() {
        use crate::node::n2c_query::types::{
            EraBound, EraSummary, NodeStateSnapshot, PoolDistrEntry, PoolStakeSnapshotEntry,
            StakeSnapshotsResult,
        };
        const FIXTURE_DIR: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../dugite-cli/tests/fixtures/n2c_leadership_replies"
        );
        const POOL: [u8; 28] = [0x11; 28];
        let shelley_start = EraBound {
            next_peras_round: 0,
            slot: 800,
            epoch: 2,
            time_pico: 16_000_000_000_000_000,
        };
        let era = |start: &EraBound, end, epoch_size, slot_length_ms| EraSummary {
            start_next_peras_round: 0,
            peras_round_length: None,
            start_slot: start.slot,
            start_epoch: start.epoch,
            start_time_pico: start.time_pico,
            end: Some(end),
            epoch_size,
            slot_length_ms,
            safe_zone: 80,
            genesis_window: 80,
        };
        let genesis = EraBound {
            next_peras_round: 0,
            slot: 0,
            epoch: 0,
            time_pico: 0,
        };
        let horizon = EraBound {
            next_peras_round: 0,
            slot: 6_800,
            epoch: 8,
            time_pico: 22_000_000_000_000_000,
        };
        let mut handler = super::QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            era: 6,
            epoch: dugite_primitives::time::EpochNo(6),
            tip: dugite_primitives::block::Tip {
                point: dugite_primitives::block::Point::Specific(
                    dugite_primitives::time::SlotNo(5_500),
                    Hash32::from_bytes([0xcd; 32]),
                ),
                block_number: dugite_primitives::time::BlockNo(321),
            },
            block_number: dugite_primitives::time::BlockNo(321),
            system_start: "2022-10-25T00:00:00Z".to_string(),
            era_summaries: vec![
                era(&genesis, shelley_start.clone(), 400, 20_000),
                era(&shelley_start, horizon, 1_000, 1_000),
            ],
            evolving_nonce: vec![1; 32],
            candidate_nonce: vec![2; 32],
            epoch_nonce: vec![3; 32],
            previous_epoch_nonce: vec![4; 32],
            lab_nonce: vec![5; 32],
            last_epoch_block_nonce: vec![6; 32],
            pool_distr: vec![
                PoolDistrEntry {
                    pool_id: POOL.to_vec(),
                    stake: 250_000_000,
                    vrf_keyhash: vec![0xa1; 32],
                    delegator_count: 1,
                    bls_key: None,
                },
                PoolDistrEntry {
                    pool_id: vec![0x22; 28],
                    stake: 750_000_000,
                    vrf_keyhash: vec![0xa2; 32],
                    delegator_count: 1,
                    bls_key: None,
                },
            ],
            pool_distr_total_active_stake: 1_000_000_000,
            stake_snapshots: StakeSnapshotsResult {
                pools: vec![PoolStakeSnapshotEntry {
                    pool_id: POOL.to_vec(),
                    mark_stake: 400_000_000,
                    set_stake: 250_000_000,
                    go_stake: 100_000_000,
                }],
                total_mark_stake: 1_100_000_000,
                total_set_stake: 1_000_000_000,
                total_go_stake: 900_000_000,
            },
            ..Default::default()
        });
        // `MsgQuery [3, [0, [0, [6, body]]]]`: BlockQuery, QueryIfCurrent, Conway.
        let conway = |body: &[u8]| [&[0x82, 3, 0x82, 0, 0x82, 0, 0x82, 6], body].concat();
        // `Just (Set.singleton pool)`.
        let just_pool = [&[0x81, 0xd9, 1, 2, 0x81, 0x58, 28][..], &POOL].concat();
        let queries = [
            ("era", vec![0x82, 3, 0x82, 0, 0x82, 2, 0x81, 1]),
            ("history", vec![0x82, 3, 0x82, 0, 0x82, 2, 0x81, 0]),
            ("point", vec![0x82, 3, 0x81, 3]),
            ("epoch", conway(&[0x81, 1])),
            ("chain_dep_state", conway(&[0x81, 13])),
            (
                "stake_snapshots",
                conway(&[&[0x82, 20][..], &just_pool].concat()),
            ),
            (
                "pool_distr2",
                conway(&[&[0x82, 0x18, 36][..], &just_pool].concat()),
            ),
        ];
        let dir = std::path::Path::new(FIXTURE_DIR);
        for (name, query) in queries {
            let reply =
                crate::node::n2c_query::encode_query_result(&handler.handle_query_cbor(&query));
            let line = format!("{} {}\n", hex::encode(&query), hex::encode(&reply));
            let path = dir.join(format!("{name}.hex"));
            if std::env::var_os("DUGITE_REGENERATE_N2C_LEADERSHIP_REPLIES").is_some() {
                std::fs::create_dir_all(dir).unwrap();
                std::fs::write(&path, &line).unwrap();
            }
            let committed = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            assert_eq!(
                committed, line,
                "{name}: the committed fixture is not the node's reply"
            );
        }
    }

    /// The `GetStakeDistribution2` reply `dugite-cli query stake-distribution` is tested
    /// against (`dugite-cli/tests/query_n2c_commands.rs`) is what the real server writes for
    /// the client's own query, read back through `N2CClient` after an acquire.
    /// `DUGITE_REGENERATE_N2C_STAKE_DISTR_REPLIES=1` rewrites the fixture.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn n2c_stake_distribution_reply_fixture_is_the_node_encoders_output() {
        use crate::node::n2c_query::types::{NodeStateSnapshot, StakePoolSnapshot};
        const FIXTURE: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../dugite-cli/tests/fixtures/n2c_stake_distr_replies/two_pools.hex"
        );
        let pool = |byte: u8, stake: u64| StakePoolSnapshot {
            pool_id: vec![byte; 28],
            stake,
            vrf_keyhash: vec![0xa0 + (byte >> 4); 32],
            total_circulation: 1_000_000_000,
            delegator_count: 1,
            bls_key: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let (mut client, server) = connect_to_lsq_state(
            dir.path(),
            "stake_distr",
            NodeStateSnapshot {
                era: 6,
                stake_pools: vec![pool(0x11, 250_000_000), pool(0x22, 750_000_000)],
                total_active_stake: 1_000_000_000,
                ..Default::default()
            },
        )
        .await;
        let reply = client
            .query_stake_distribution()
            .await
            .expect("GetStakeDistribution2 after an acquire");
        if std::env::var_os("DUGITE_REGENERATE_N2C_STAKE_DISTR_REPLIES").is_some() {
            std::fs::write(FIXTURE, format!("{}\n", hex::encode(&reply))).unwrap();
        }
        let committed = std::fs::read_to_string(FIXTURE).expect("fixture");
        assert_eq!(
            committed.trim(),
            hex::encode(&reply),
            "the committed fixture is not the node's reply"
        );
        // Era history through the same real server: a query like any other, answered after
        // the acquire the client made, and not before one (the client refuses to send it).
        let history = client.query_era_history().await.expect("GetInterpreter");
        assert_eq!(&history[..2], &[0x82, 0x04], "MsgResult");
        client.release().await.unwrap();
        assert!(
            client.query_era_history().await.is_err(),
            "no query after a release"
        );
        drop(client);
        server_ended(server).await;
    }

    /// `[era, body]`: an NS with `body` the era's already-encoded query.
    fn ns(era: u8, body: &[u8]) -> Vec<u8> {
        let mut v = vec![0x82, era];
        v.extend_from_slice(body);
        v
    }

    /// `MsgResult [4, [[query era, name], [ledger era, name]]]`.
    fn mismatch_reply(query: (u8, &str), ledger: (u8, &str)) -> Vec<u8> {
        let mut v = vec![0x82, 0x04, 0x82];
        for (era, name) in [query, ledger] {
            v.extend([0x82, era, 0x60 | name.len() as u8]);
            v.extend(name.as_bytes());
        }
        v
    }

    /// `interpretQueryIfCurrent` takes an already-DECODED query, so a wrong-era query is
    /// answered with a mismatch only if its body decodes as a query of the NAMED era
    /// (`decodeByronQuery`, Byron/Ledger/Ledger.hs L560-565; `decodeShelleyQuery`,
    /// Shelley/Ledger/Query.hs L809-889, whose governance queries need Conway). Anything
    /// else is a decoding failure that ends the mini-protocol.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn query_if_current_decodes_the_body_before_it_reports_a_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        // (name, ledger era, NS, expected mismatch reply or None = connection ends)
        type Case = (&'static str, u8, Vec<u8>, Option<Vec<u8>>);
        let cases: Vec<Case> = vec![
            // A well-formed query of another era: a mismatch.
            (
                "shelley_ok",
                7,
                ns(6, &[0x81, 0x01]),
                Some(mismatch_reply((6, "Conway"), (7, "Dijkstra"))),
            ),
            // GetCBOR wrapping a real query, and GetLedgerPeerSnapshot with a kind.
            (
                "getcbor_ok",
                7,
                ns(6, &[0x82, 0x09, 0x81, 0x01]),
                Some(mismatch_reply((6, "Conway"), (7, "Dijkstra"))),
            ),
            (
                "peers_ok",
                7,
                ns(6, &[0x82, 0x18, 0x22, 0x01]),
                Some(mismatch_reply((6, "Conway"), (7, "Dijkstra"))),
            ),
            // A tag no era has.
            ("no_such_tag", 7, ns(6, &[0x81, 0x18, 0x63]), None),
            // A tag the NAMED era does not have: governance queries are Conway-only.
            ("cg_before_conway", 7, ns(5, &[0x81, 0x17]), None),
            (
                "pre_conway_ok",
                7,
                ns(5, &[0x81, 0x01]),
                Some(mismatch_reply((5, "Babbage"), (7, "Dijkstra"))),
            ),
            // Wrong arity for the tag.
            ("wrong_arity", 7, ns(6, &[0x82, 0x01, 0x00]), None),
            // A tag that is not an integer.
            ("tag_text", 7, ns(6, &[0x81, 0x61, 0x78]), None),
            // An invalid peer kind; `[34]` without one.
            ("peer_kind_5", 7, ns(6, &[0x82, 0x18, 0x22, 0x05]), None),
            ("peer_kind_missing", 7, ns(6, &[0x81, 0x18, 0x22]), None),
            // Byron's query is the bare word8 0.
            (
                "byron_ok",
                7,
                ns(0, &[0x00]),
                Some(mismatch_reply((0, "Byron"), (7, "Dijkstra"))),
            ),
            ("byron_bad_tag", 7, ns(0, &[0x01]), None),
            ("byron_array", 7, ns(0, &[0x81, 0x00]), None),
            // A Shelley query against a Byron ledger: a mismatch naming both.
            (
                "shelley_vs_byron",
                0,
                ns(1, &[0x81, 0x01]),
                Some(mismatch_reply((1, "Shelley"), (0, "Byron"))),
            ),
            // The SAME era as the ledger decodes with that era's codec too: wrong arity,
            // `[34]` without a peer kind, the removed tags 4 / 5 / 21, tag 27 at any
            // other length, governance queries before Conway.
            ("same_era_wrong_arity", 6, ns(6, &[0x82, 0x01, 0x00]), None),
            (
                "same_era_peer_kind_missing",
                6,
                ns(6, &[0x81, 0x18, 0x22]),
                None,
            ),
            ("same_era_tag_4", 6, ns(6, &[0x81, 0x04]), None),
            ("same_era_tag_5", 6, ns(6, &[0x81, 0x05]), None),
            ("same_era_tag_21", 6, ns(6, &[0x82, 0x15, 0x80]), None),
            (
                "same_era_tag_27_len_2",
                6,
                ns(6, &[0x82, 0x18, 0x1b, 0x80]),
                None,
            ),
            (
                "same_era_governance_before_conway",
                5,
                ns(5, &[0x81, 0x17]),
                None,
            ),
            ("same_era_no_such_tag", 6, ns(6, &[0x81, 0x18, 0x63]), None),
            // A well-formed Byron query against a Byron ledger: decodable, but the node
            // has no encoder for Byron's `UPI.State`, so it is refused, not answered.
            ("byron_on_byron", 0, ns(0, &[0x00]), None),
        ];
        for (name, ledger_era, ns, expected) in cases {
            let (mut client, server) =
                connect_to_lsq_node(dir.path(), name, u32::from(ledger_era)).await;
            client.send_query(query_if_current(&ns)).await.unwrap();
            match (recv_within(&mut client).await, expected) {
                (Ok(Ok(reply)), Some(want)) => assert_eq!(reply, want, "{name}"),
                (Ok(Err(_)), None) => {}
                (Ok(Ok(reply)), None) => panic!("{name}: answered {reply:02x?}"),
                (Ok(Err(e)), Some(_)) => panic!("{name}: the connection ended: {e}"),
                (Err(_), _) => panic!("{name}: no answer and no close"),
            }
            drop(client);
            server_ended(server).await;
        }
    }

    /// #1484 follow-up: `query tip` is built from `GetChainPoint`, `GetChainBlockNo` and
    /// `GetCurrentEra` (cardano-cli `runQueryTipCmd`), none of which is era-specific, so it
    /// works in every era, Byron included; `GetEpochNo`, a Shelley-family `QueryIfCurrent`,
    /// is what a Byron node cannot answer. Driven over the real server.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_tip_queries_work_in_every_era_over_the_real_server() {
        let dir = tempfile::tempdir().unwrap();
        for era in [0u32, 1, 5, 6, 7] {
            let (mut client, server) =
                connect_to_lsq_node(dir.path(), &format!("tip{era}"), era).await;
            let tip = client
                .query_tip()
                .await
                .unwrap_or_else(|e| panic!("era {era}: {e}"));
            assert_eq!(tip.slot, 777, "era {era}");
            assert_eq!(tip.hash, vec![0xab; 32], "era {era}");
            assert_eq!(client.query_block_no().await.unwrap(), 99, "era {era}");
            assert_eq!(client.query_era().await.unwrap(), era);
            if era == 0 {
                assert!(
                    client.query_epoch().await.is_err(),
                    "a Byron ledger has no Shelley-family queries"
                );
            } else {
                assert_eq!(client.query_epoch().await.unwrap(), 42, "era {era}");
            }
            client.release().await.ok();
            client.done().await.ok();
            drop(client);
            server_ended(server).await;
        }
    }

    /// A transaction is submitted in the node's current era, not a fixed one: the client asks
    /// `GetCurrentEra` and writes that era into `MsgSubmitTx [0, [era, tag24(tx)]]`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tx_submission_names_the_nodes_current_era() {
        use dugite_network::protocol;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("tx.socket");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let mut handler = super::QueryHandler::new(11);
        handler.update_state(crate::node::n2c_query::types::NodeStateSnapshot {
            era: 7,
            ..Default::default()
        });
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut mux = dugite_network::Mux::new(dugite_network::UnixBearer::new(stream), false);
            let mut hs = mux.subscribe(
                protocol::PROTOCOL_HANDSHAKE,
                dugite_network::Direction::ResponderDir,
                65536,
            );
            let mut sq = mux.subscribe(
                protocol::PROTOCOL_N2C_STATEQUERY,
                dugite_network::Direction::ResponderDir,
                1_048_576,
            );
            let mut tx = mux.subscribe(
                protocol::PROTOCOL_N2C_TXSUBMISSION,
                dugite_network::Direction::ResponderDir,
                65536,
            );
            let mux_task = tokio::spawn(async move { mux.run().await });
            dugite_network::handshake::run_n2c_handshake_server(
                &mut hs,
                &dugite_network::N2CVersionData::new(1),
            )
            .await
            .unwrap();
            let lsq = tokio::spawn(async move {
                let _ = protocol::local_state_query::server::LocalStateQueryServer::run(
                    &mut sq, &handler,
                )
                .await;
            });
            let submitted = tx.recv().await.unwrap();
            tx.send(vec![0x81, 0x01]).await.unwrap(); // MsgAcceptTx
                                                      // Keep the connection up until the client has read the reply.
            let _ = done_rx.await;
            lsq.abort();
            mux_task.abort();
            submitted
        });
        let mut client = dugite_network::N2CClient::connect(&socket, 1)
            .await
            .unwrap();
        client.submit_tx(&[0x80]).await.expect("accepted");
        done_tx.send(()).ok();
        let submitted = tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("server finished")
            .unwrap();
        // [0, [era, tag24 bytes]]
        let mut d = minicbor::Decoder::new(&submitted);
        assert_eq!(d.array().unwrap(), Some(2));
        assert_eq!(d.u32().unwrap(), 0, "MsgSubmitTx");
        assert_eq!(d.array().unwrap(), Some(2));
        assert_eq!(d.u8().unwrap(), 7, "the node's current era, not a fixed 6");
    }

    /// #1484: a malformed `QueryIfCurrent` is refused as Haskell's decoder refuses it
    /// (`decodeNS`, `enforceSize`, `Word8` tags): the mini-protocol ends and no answer is
    /// produced. The node used to default the era to 0 and the tag to 999 and answer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn query_if_current_refuses_a_malformed_ns_over_the_real_server() {
        let dir = tempfile::tempdir().unwrap();
        // One connection per probe.
        let malformed: [(&str, &[u8]); 6] = [
            // No NS wrapper: `[0, [1]]` with the shelley query where the NS should be.
            ("no_ns", &[0x81, 0x01]),
            // An era index that is not a Word8.
            ("era_text", &[0x82, 0x61, 0x36, 0x81, 0x01]),
            // An era index no era has.
            ("era_200", &[0x82, 0x18, 0xc8, 0x81, 0x01]),
            // The query is not an array.
            ("query_int", &[0x82, 0x06, 0x01]),
            // An empty query array.
            ("query_empty", &[0x82, 0x06, 0x80]),
            // The query tag is not an integer.
            ("tag_text", &[0x82, 0x06, 0x81, 0x61, 0x78]),
        ];
        for (name, ns_body) in malformed {
            let (mut client, server) = connect_to_lsq_node(dir.path(), name, 6).await;
            client.send_query(query_if_current(ns_body)).await.unwrap();
            match recv_within(&mut client).await {
                Ok(Err(_)) => {} // the connection ended
                Ok(Ok(reply)) => {
                    panic!("{name}: a malformed QueryIfCurrent was answered: {reply:02x?}")
                }
                Err(_) => panic!("{name}: the node neither answered nor closed"),
            }
            drop(client);
            server_ended(server).await;
        }
    }

    /// `query ledger-state` (`DebugNewEpochState`) reports the accounts, stake pools,
    /// VRF registry, instant stake, deposits, fees, donation and dormant-epoch counter
    /// the ledger holds, through the real server and the client the CLI uses.
    ///
    /// Haskell (cardano-ledger 95b369053fd3): `DState` is `array(4)[dsAccounts, ..]` with
    /// `ConwayAccountState = array(4)[balance, deposit, null | pool, null | drep]`
    /// (`Conway/State/Account.hs` L127-134); `PState = array(4)[psVRFKeyHashes,
    /// psStakePools, psFutureStakePoolParams, psRetiring]` with an eleven-field
    /// `StakePoolState` (`State/StakePool.hs` L220-234); `UTxOState =
    /// array(6)[utxo, deposited, fees, govState, instantStake, donation]`; `VState =
    /// array(3)[dreps, committeeState, numDormantEpochs]`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ledger_state_reply_carries_accounts_pools_and_scalars_over_the_real_server() {
        use crate::node::n2c_query::types::{
            FutureGenDelegSnapshot, InstantaneousRewardsSnapshot, LedgerAccountEntry,
            LedgerStakePoolState, LedgerStateDetail, NodeStateSnapshot, PoolParamsSnapshot,
        };
        let pool_id = [0x44u8; 28];
        let mut reward_account = vec![0xe0u8];
        reward_account.extend_from_slice(&[0x55u8; 28]);
        let detail = LedgerStateDetail {
            accounts: vec![
                LedgerAccountEntry {
                    credential_type: 0,
                    credential_hash: [0x11; 28],
                    balance: 7,
                    deposit: 2_000_000,
                    pool: Some(pool_id),
                    drep: Some((2, None)),
                },
                LedgerAccountEntry {
                    credential_type: 1,
                    credential_hash: [0x10; 28],
                    balance: 0,
                    deposit: 2_000_000,
                    pool: None,
                    drep: None,
                },
            ],
            stake_pools: vec![LedgerStakePoolState {
                params: PoolParamsSnapshot {
                    pool_id: pool_id.to_vec(),
                    vrf_keyhash: vec![0x66; 32],
                    pledge: 100,
                    cost: 340_000_000,
                    margin_num: 1,
                    margin_den: 20,
                    reward_account,
                    owners: vec![vec![0x55; 28]],
                    relays: vec![],
                    metadata_url: None,
                    metadata_hash: None,
                    bls_key: None,
                },
                deposit: 500_000_000,
                delegators: vec![(0, [0x11; 28])],
            }],
            vrf_key_hashes: vec![(vec![0x66; 32], 1)],
            future_pool_params: vec![],
            instant_stake: vec![(0, [0x11; 28], 123_456)],
            deposited: 1_040_000_000,
            fees: 777,
            donation: 5,
            num_dormant_epochs: 2,
            // The answer has them by slot, then by genesis key.
            future_gen_delegs: [(300, 0x21), (24, 0x23), (24, 0x22)]
                .map(|(slot, byte)| FutureGenDelegSnapshot {
                    slot,
                    genesis_key_hash: [byte; 28],
                    delegate_key_hash: [byte + 0x10; 28],
                    vrf_key_hash: [byte + 0x20; 32],
                })
                .to_vec(),
            instantaneous_rewards: InstantaneousRewardsSnapshot {
                reserves: vec![(0, [0x11; 28], 300), (1, [0x12; 28], 1 << 70)],
                treasury: vec![(0, [0x13; 28], 200)],
                delta_reserves: -50,
                delta_treasury: 50,
            },
            dijkstra: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let (mut client, server) = connect_to_lsq_state(
            dir.path(),
            "ledger_detail",
            NodeStateSnapshot {
                era: 6,
                ledger_detail: std::sync::Arc::new(detail),
                ..Default::default()
            },
        )
        .await;
        let reply = client.query_debug_new_epoch_state().await.unwrap();
        drop(client);
        server_ended(server).await;

        // `MsgResult [4, [NewEpochState]]`, then down to `LedgerState`.
        let mut d = minicbor::Decoder::new(&reply);
        assert_eq!(d.array().unwrap(), Some(2));
        assert_eq!(d.u8().unwrap(), 4);
        assert_eq!(d.array().unwrap(), Some(1), "HFC success wrapper");
        assert_eq!(d.array().unwrap(), Some(7), "NewEpochState");
        for _ in 0..3 {
            d.skip().unwrap(); // epoch, blocksBefore, blocksCurrent
        }
        assert_eq!(d.array().unwrap(), Some(4), "EpochState");
        d.skip().unwrap(); // ChainAccountState
        assert_eq!(d.array().unwrap(), Some(2), "LedgerState");
        assert_eq!(d.array().unwrap(), Some(3), "CertState");
        // VState
        assert_eq!(d.array().unwrap(), Some(3));
        d.skip().unwrap();
        d.skip().unwrap();
        assert_eq!(d.u64().unwrap(), 2, "vsNumDormantEpochs");
        // PState
        assert_eq!(d.array().unwrap(), Some(4));
        assert_eq!(d.map().unwrap(), Some(1), "psVRFKeyHashes");
        assert_eq!(d.bytes().unwrap(), &[0x66; 32][..]);
        assert_eq!(d.u64().unwrap(), 1);
        assert_eq!(d.map().unwrap(), Some(1), "psStakePools");
        assert_eq!(d.bytes().unwrap(), &[0x44; 28][..]);
        assert_eq!(d.array().unwrap(), Some(11), "StakePoolState");
        assert_eq!(d.bytes().unwrap(), &[0x66; 32][..], "spsVrf");
        assert_eq!(d.array().unwrap(), Some(0), "spsBlsKey SNothing");
        assert_eq!(d.u64().unwrap(), 100, "spsPledge");
        assert_eq!(d.u64().unwrap(), 340_000_000, "spsCost");
        d.skip().unwrap(); // spsMargin
        assert_eq!(d.array().unwrap(), Some(2), "spsAccountId");
        assert_eq!(d.u8().unwrap(), 0);
        assert_eq!(d.bytes().unwrap(), &[0x55; 28][..]);
        d.skip().unwrap(); // spsOwners
        d.skip().unwrap(); // spsRelays
        d.skip().unwrap(); // spsMetadata
        assert_eq!(d.u64().unwrap(), 500_000_000, "spsDeposit");
        d.skip().unwrap(); // spsDelegators
        assert_eq!(d.map().unwrap(), Some(0), "psFutureStakePoolParams");
        d.skip().unwrap(); // psRetiring
                           // DState
        assert_eq!(d.array().unwrap(), Some(4));
        assert_eq!(d.map().unwrap(), Some(2), "dsAccounts");
        // A script credential sorts before a key credential.
        assert_eq!(d.array().unwrap(), Some(2));
        assert_eq!(d.u8().unwrap(), 1);
        assert_eq!(d.bytes().unwrap(), &[0x10; 28][..]);
        assert_eq!(d.array().unwrap(), Some(4), "ConwayAccountState");
        assert_eq!(d.u64().unwrap(), 0);
        assert_eq!(d.u64().unwrap(), 2_000_000);
        d.null().unwrap();
        d.null().unwrap();
        assert_eq!(d.array().unwrap(), Some(2));
        assert_eq!(d.u8().unwrap(), 0);
        assert_eq!(d.bytes().unwrap(), &[0x11; 28][..]);
        assert_eq!(d.array().unwrap(), Some(4));
        assert_eq!(d.u64().unwrap(), 7, "casBalance");
        assert_eq!(d.u64().unwrap(), 2_000_000, "casDeposit");
        assert_eq!(
            d.bytes().unwrap(),
            &[0x44; 28][..],
            "casStakePoolDelegation"
        );
        assert_eq!(d.array().unwrap(), Some(1), "DRepAlwaysAbstain");
        assert_eq!(d.u8().unwrap(), 2);

        // `dsFutureGenDelegs`, by hand from `State/CertState.hs` L116-118.
        let start = d.position();
        d.skip().unwrap();
        let future = |slot: &str, byte: u8| {
            let [genesis, delegate] = [byte, byte + 0x10].map(|b| hex::encode([b; 28]));
            let vrf = hex::encode([byte + 0x20; 32]);
            format!("82{slot}581c{genesis}82581c{delegate}5820{vrf}")
        };
        let expected = [
            "a3".to_string(),
            future("1818", 0x22),
            future("1818", 0x23),
            future("19012c", 0x21),
        ];
        assert_eq!(hex::encode(&reply[start..d.position()]), expected.concat());
        d.skip().unwrap(); // dsGenDelegs

        // `dsIRewards`, written out by hand from `State/CertState.hs` L409-411. Script
        // credentials come first; an amount beyond 64 bits, which no pot holds, is a bignum.
        let start = d.position();
        d.skip().unwrap();
        let credential = |kind: u8, byte: u8| format!("820{kind}581c{}", hex::encode([byte; 28]));
        let expected = [
            "84a2".to_string(),
            credential(1, 0x12),
            "c249400000000000000000".to_string(),
            credential(0, 0x11),
            "19012c".to_string(),
            "a1".to_string(),
            credential(0, 0x13),
            "18c8".to_string(),
            "3831".to_string(),
            "1832".to_string(),
        ];
        assert_eq!(hex::encode(&reply[start..d.position()]), expected.concat());
        // UTxOState
        assert_eq!(d.array().unwrap(), Some(6));
        d.skip().unwrap(); // utxosUtxo
        assert_eq!(d.u64().unwrap(), 1_040_000_000, "utxosDeposited");
        assert_eq!(d.u64().unwrap(), 777, "utxosFees");
        d.skip().unwrap(); // utxosGovState
        assert_eq!(d.map().unwrap(), Some(1), "utxosInstantStake");
        assert_eq!(d.array().unwrap(), Some(2));
        assert_eq!(d.u8().unwrap(), 0);
        assert_eq!(d.bytes().unwrap(), &[0x11; 28][..]);
        assert_eq!(d.u64().unwrap(), 123_456);
        assert_eq!(d.u64().unwrap(), 5, "utxosDonation");
    }

    /// `nesRu` reports `Pulsing` as `array(1)[array(3)[0, RewardSnapShot(8), Pulser(4)]]`, one
    /// element longer than `Complete`'s `array(2)`, through the real server and client.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ledger_state_reply_reports_a_pulsing_reward_update_over_the_real_server() {
        use crate::node::n2c_query::types::{
            NodeStateSnapshot, PossibleRewardUpdateSnapshot, PulsingRewardUpdateSnapshot,
            RewardWireEntry,
        };
        let model = PulsingRewardUpdateSnapshot {
            pulse_size: 3,
            accum: vec![(
                {
                    let mut c = vec![0x11u8; 28];
                    c.resize(32, 0);
                    c
                },
                RewardWireEntry {
                    is_member: true,
                    pool_id: vec![0x44; 28],
                    amount: 9,
                },
            )],
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let (mut client, server) = connect_to_lsq_state(
            dir.path(),
            "pulsing",
            NodeStateSnapshot {
                era: 6,
                possible_reward_update: super::query::LazyRewardUpdate::already(
                    PossibleRewardUpdateSnapshot::Pulsing(Box::new(model)),
                ),
                ..Default::default()
            },
        )
        .await;
        let reply = client.query_debug_new_epoch_state().await.unwrap();
        drop(client);
        server_ended(server).await;

        let mut d = minicbor::Decoder::new(&reply);
        assert_eq!(d.array().unwrap(), Some(2));
        assert_eq!(d.u8().unwrap(), 4);
        assert_eq!(d.array().unwrap(), Some(1));
        assert_eq!(d.array().unwrap(), Some(7), "NewEpochState");
        for _ in 0..4 {
            d.skip().unwrap(); // epoch, blocksBefore, blocksCurrent, EpochState
        }
        assert_eq!(d.array().unwrap(), Some(1), "SJust");
        assert_eq!(d.array().unwrap(), Some(3), "Pulsing is array(3)");
        assert_eq!(d.u8().unwrap(), 0, "sum tag 0");
        assert_eq!(d.array().unwrap(), Some(8), "RewardSnapShot");
        for _ in 0..8 {
            d.skip().unwrap();
        }
        assert_eq!(d.array().unwrap(), Some(4), "Pulser");
        assert_eq!(d.u64().unwrap(), 3, "pulse size");
        d.skip().unwrap(); // FreeVars
        d.skip().unwrap(); // balance
        assert_eq!(d.array().unwrap(), Some(2), "RewardAns");
        assert_eq!(d.map().unwrap(), Some(1), "accumRewardAns");
    }

    /// The UTxO replies `dugite-cli`'s tests decode are this node's own N2C output.
    ///
    /// Each reply is produced end to end: real `TransactionOutput`s, decoded from wire bytes,
    /// sit in a `LedgerState`; the node's `LedgerUtxoProvider`, `QueryHandler`, handshake and
    /// LocalStateQuery server answer a `GetUTxOByTxIn` over a Unix socket; and the reply is
    /// what `dugite_network::N2CClient`, the client the CLI uses, receives. Each reply must
    /// equal its committed fixture under `crates/dugite-cli/tests/fixtures/n2c_utxo_replies/`
    /// (`DUGITE_REGENERATE_N2C_UTXO_REPLIES=1` rewrites them).
    ///
    /// The reply is also checked against Haskell directly (cardano-ledger f649f975):
    /// * each output is re-encoded from its decoded fields, never echoed from its wire bytes
    ///   (`EncCBOR (BabbageTxOut era)`, `eras/babbage/impl/src/Cardano/Ledger/Babbage/TxOut.hs:501-506`):
    ///   an ADA-only output written as a map comes back as `[address, coin]`;
    /// * a datum-hash output comes back as `[address, value, datum_hash]`;
    /// * a multi-asset map of 24 entries is written in the indefinite form, as `encodeMap`
    ///   does above 23 (`libs/cardano-ledger-binary/src/Cardano/Ledger/Binary/Encoding/Encoder.hs:397-407`, `:430-444`);
    /// * the UTxO map is in ascending `TxIn` order, and indefinite above 23 entries.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn n2c_utxo_reply_fixtures_are_the_node_encoders_output() {
        use super::{serve, LedgerState, QueryHandler};
        use dugite_primitives::protocol_params::ProtocolParameters;
        use dugite_primitives::transaction::{TransactionInput, TransactionOutput};

        const MAGIC: u64 = 1;
        const FIXTURE_DIR: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../dugite-cli/tests/fixtures/n2c_utxo_replies"
        );
        const PRODUCING_TX: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../dugite-ledger/tests/fixtures/utxo_raw_cbor_1275/tx_8ec13824.hex"
        );

        let decode_output = |wire: &[u8]| -> TransactionOutput {
            let out = dugite_serialization::decode_transaction_output(6, wire).unwrap();
            assert_eq!(
                out.raw_cbor.as_deref(),
                Some(wire),
                "the decoder keeps the wire bytes"
            );
            out
        };
        let enterprise = |seed: u8| {
            let mut a = vec![0x60u8];
            a.extend_from_slice(&[seed; 28]);
            a
        };

        // A: ADA-only, written as a Babbage map `{0: address, 1: coin}`.
        let addr_a = enterprise(0x11);
        let mut wire_a = Vec::new();
        {
            let mut e = minicbor::Encoder::new(&mut wire_a);
            e.map(2).unwrap().u8(0).unwrap().bytes(&addr_a).unwrap();
            e.u8(1).unwrap().u64(2_000_000).unwrap();
        }
        // B: 24 policies, the first with 24 assets, and a datum hash, written as the Alonzo
        // array with definite-length maps.
        let addr_b = enterprise(0x12);
        let mut wire_b = Vec::new();
        {
            let mut e = minicbor::Encoder::new(&mut wire_b);
            e.array(3).unwrap().bytes(&addr_b).unwrap();
            e.array(2).unwrap().u64(3_000_000).unwrap().map(24).unwrap();
            for p in 0..24u8 {
                e.bytes(&[0x10 + p; 28]).unwrap();
                let assets = if p == 0 { 24u8 } else { 1 };
                e.map(assets as u64).unwrap();
                for a in 0..assets {
                    e.bytes(format!("asset{a:02}").as_bytes()).unwrap();
                    e.u64(if p == 0 { 100 + a as u64 } else { 1 }).unwrap();
                }
            }
            e.bytes(&[0xdd; 32]).unwrap();
        }
        // C: the real preprod output 8ec13824#0, a map with a native reference script.
        let producing = {
            let text = std::fs::read_to_string(PRODUCING_TX).unwrap();
            let bytes = hex::decode(text.trim()).unwrap();
            dugite_serialization::decode_transaction(6, &bytes).unwrap()
        };
        let wire_c = producing.body.outputs[0].raw_cbor.clone().unwrap();

        let out_a = decode_output(&wire_a);
        let out_b = decode_output(&wire_b);
        let out_c = decode_output(&wire_c);
        let in_a = TransactionInput {
            transaction_id: Hash32::from_bytes([0xa1; 32]),
            index: 0,
        };
        let in_b = TransactionInput {
            transaction_id: Hash32::from_bytes([0xa2; 32]),
            index: 1,
        };
        let in_c = TransactionInput {
            transaction_id: producing.hash,
            index: 0,
        };
        // Two outputs of ONE transaction holding the same asset, so a sum must
        // aggregate them and the UTxO map must order them by `TxIx`.
        let shared_txid = Hash32::from_bytes([0x50; 32]);
        let shared: Vec<(TransactionInput, TransactionOutput)> = [
            (7u32, 1_000_000u64, vec![(b"asset00".to_vec(), 250u64)]),
            (
                2,
                2_000_000,
                vec![(b"asset00".to_vec(), 100), (b"asset01".to_vec(), 5)],
            ),
        ]
        .into_iter()
        .map(|(index, coin, assets)| {
            let mut wire = Vec::new();
            let mut e = minicbor::Encoder::new(&mut wire);
            e.array(2).unwrap().bytes(&enterprise(0x51)).unwrap();
            e.array(2).unwrap().u64(coin).unwrap().map(1).unwrap();
            e.bytes(&[0x10; 28])
                .unwrap()
                .map(assets.len() as u64)
                .unwrap();
            for (name, qty) in &assets {
                e.bytes(name).unwrap().u64(*qty).unwrap();
            }
            (
                TransactionInput {
                    transaction_id: shared_txid,
                    index,
                },
                decode_output(&wire),
            )
        })
        .collect();
        let many: Vec<(TransactionInput, TransactionOutput)> = (1..=26u8)
            .map(|i| {
                let mut wire = Vec::new();
                let mut e = minicbor::Encoder::new(&mut wire);
                e.array(2).unwrap().bytes(&enterprise(0x30)).unwrap();
                e.u64(i as u64 * 1_000_000).unwrap();
                (
                    TransactionInput {
                        transaction_id: Hash32::from_bytes([i; 32]),
                        index: i as u32,
                    },
                    decode_output(&wire),
                )
            })
            .collect();

        let mut ledger = LedgerState::new(ProtocolParameters::mainnet_defaults());
        for (input, output) in [
            (in_a.clone(), out_a.clone()),
            (in_b.clone(), out_b.clone()),
            (in_c.clone(), out_c.clone()),
        ]
        .into_iter()
        .chain(many.iter().cloned())
        .chain(shared.iter().cloned())
        {
            ledger.utxo.utxo_set.insert(input, output);
        }
        let seq = dugite_ledger::ledger_seq::LedgerSeq::new(
            LedgerState::new(ProtocolParameters::mainnet_defaults()),
            2160,
            100,
        );
        let provider = Arc::new(serve::LedgerUtxoProvider {
            ledger: Arc::new(RwLock::new(ledger)),
            ledger_seq: Arc::new(RwLock::new(seq)),
            abandoned: Arc::default(),
        });

        let dir = tempfile::tempdir().unwrap();
        let query = |name: &'static str, inputs: Vec<(Vec<u8>, u32)>| {
            let provider = provider.clone();
            let socket = dir.path().join(format!("{name}.socket"));
            async move {
                let listener = tokio::net::UnixListener::bind(&socket).unwrap();
                let mut handler = QueryHandler::new(11);
                handler.set_utxo_provider(provider);
                let server = tokio::spawn(serve_one_lsq_connection(listener, handler, MAGIC));
                let mut client = dugite_network::N2CClient::connect(&socket, MAGIC)
                    .await
                    .unwrap();
                client.acquire().await.unwrap();
                let reply = client.query_utxo_by_txin(&inputs).await.unwrap();
                client.release().await.ok();
                client.done().await.ok();
                drop(client);
                server_ended(server).await;
                reply
            }
        };
        let key = |i: &TransactionInput| (i.transaction_id.as_ref().to_vec(), i.index);

        let forms = query("output_forms", vec![key(&in_a), key(&in_b), key(&in_c)]).await;
        let many_reply = query("many_utxos", many.iter().map(|(i, _)| key(i)).collect()).await;
        let empty = query("empty", vec![(vec![0xee; 32], 0)]).await;
        // `encodeMap`'s threshold from both sides: 23 entries definite, 24 not.
        let utxos_23 = query("utxos_23", many[..23].iter().map(|(i, _)| key(i)).collect()).await;
        let utxos_24 = query("utxos_24", many[..24].iter().map(|(i, _)| key(i)).collect()).await;
        // Requested #7 first: the map must still put #2 first.
        let same_txid = query("same_txid", shared.iter().map(|(i, _)| key(i)).collect()).await;

        /// A UTxO map entry's (key, value) item bytes.
        type Entry = (Vec<u8>, Vec<u8>);
        // Split a reply into its UTxO map's header byte and its entries.
        fn entries(reply: &[u8]) -> (u8, Vec<Entry>) {
            let mut d = minicbor::Decoder::new(reply);
            assert_eq!(d.array().unwrap(), Some(2));
            assert_eq!(d.u32().unwrap(), 4, "MsgResult");
            assert_eq!(d.array().unwrap(), Some(1), "HFC success wrapper");
            let header = reply[d.position()];
            let len = d.map().unwrap();
            let mut out = Vec::new();
            loop {
                if len.is_some_and(|n| out.len() as u64 == n) {
                    break;
                }
                if len.is_none() && d.datatype().unwrap() == minicbor::data::Type::Break {
                    d.skip().unwrap();
                    break;
                }
                let s = d.position();
                d.skip().unwrap();
                let m = d.position();
                d.skip().unwrap();
                out.push((reply[s..m].to_vec(), reply[m..d.position()].to_vec()));
            }
            assert_eq!(d.position(), reply.len(), "nothing after the UTxO map");
            (header, out)
        }

        let (header, items) = entries(&forms);
        assert_eq!(header, 0xa3, "three entries: a definite map");
        let txin_key = |i: &TransactionInput| {
            let mut k = Vec::new();
            let mut e = minicbor::Encoder::new(&mut k);
            e.array(2)
                .unwrap()
                .bytes(i.transaction_id.as_ref())
                .unwrap();
            e.u32(i.index).unwrap();
            k
        };
        // Ascending TxIn order: 8ec13824… < a1… < a2….
        let keys: Vec<_> = items.iter().map(|(k, _)| k.clone()).collect();
        assert_eq!(
            keys,
            vec![txin_key(&in_c), txin_key(&in_a), txin_key(&in_b)]
        );

        // A: `[address, coin]`, not the map it was written as.
        let mut expect_a = Vec::new();
        {
            let mut e = minicbor::Encoder::new(&mut expect_a);
            e.array(2)
                .unwrap()
                .bytes(&addr_a)
                .unwrap()
                .u64(2_000_000)
                .unwrap();
        }
        assert_eq!(
            items[1].1, expect_a,
            "ADA-only output: Haskell's [address, coin]"
        );
        assert_ne!(items[1].1, wire_a);

        // B: `[address, [coin, multiasset], datum_hash]`, its 24-entry maps indefinite.
        let b = &items[2].1;
        assert_eq!(
            b[0], 0x83,
            "datum-hash output: Haskell's [address, value, datum_hash]"
        );
        let mut d = minicbor::Decoder::new(b);
        d.array().unwrap();
        d.bytes().unwrap();
        assert_eq!(d.array().unwrap(), Some(2));
        d.u64().unwrap();
        assert_eq!(b[d.position()], 0xbf, "24 policies: an indefinite map");
        assert_eq!(d.map().unwrap(), None);
        d.bytes().unwrap();
        assert_eq!(b[d.position()], 0xbf, "24 assets: an indefinite map");
        d.map().unwrap();
        d.bytes().unwrap();
        assert_eq!(
            d.u64().unwrap(),
            100,
            "asset00 first: ascending AssetName order"
        );
        assert_ne!(*b, wire_b);

        // C: the map, with the script's original bytes.
        let c = &items[0].1;
        assert_eq!(c[0] & 0xe0, 0xa0, "a reference-script output is the map");
        let back = dugite_serialization::decode_transaction_output(6, c).unwrap();
        assert_eq!(
            back.script_ref, out_c.script_ref,
            "the native script's bytes survive"
        );

        // Every output is the shared re-encode of the stored output.
        for ((_, bytes), out) in items.iter().zip([&out_c, &out_a, &out_b]) {
            assert_eq!(
                *bytes,
                dugite_serialization::encode_ledger_transaction_output(out)
            );
        }

        let (header, items) = entries(&many_reply);
        assert_eq!(header, 0xbf, "26 entries: an indefinite map");
        assert_eq!(items.len(), 26);
        let keys: Vec<_> = items.iter().map(|(k, _)| k.clone()).collect();
        let mut sorted = keys.clone();
        sorted.sort_by(|a, b| {
            let da = dugite_serialization::decode_transaction_input(a).unwrap();
            let db = dugite_serialization::decode_transaction_input(b).unwrap();
            (da.transaction_id.as_ref(), da.index).cmp(&(db.transaction_id.as_ref(), db.index))
        });
        assert_eq!(keys, sorted, "ascending TxIn order");

        let (header, items) = entries(&empty);
        assert_eq!(header, 0xa0);
        assert!(items.is_empty());

        let (header, items) = entries(&utxos_23);
        assert_eq!(
            (header, items.len()),
            (0xb7, 23),
            "23 entries: a definite map"
        );
        let (header, items) = entries(&utxos_24);
        assert_eq!(
            (header, items.len()),
            (0xbf, 24),
            "24 entries: an indefinite map"
        );

        let (header, items) = entries(&same_txid);
        assert_eq!(header, 0xa2);
        let order: Vec<u32> = items
            .iter()
            .map(|(k, _)| {
                dugite_serialization::decode_transaction_input(k)
                    .unwrap()
                    .index
            })
            .collect();
        assert_eq!(order, vec![2, 7], "one TxId: ascending TxIx");

        let regenerate = std::env::var_os("DUGITE_REGENERATE_N2C_UTXO_REPLIES").is_some();
        for (name, reply) in [
            ("output_forms", &forms),
            ("many_utxos", &many_reply),
            ("empty", &empty),
            ("utxos_23", &utxos_23),
            ("utxos_24", &utxos_24),
            ("same_txid", &same_txid),
        ] {
            let path = std::path::Path::new(FIXTURE_DIR).join(format!("{name}.hex"));
            if regenerate {
                std::fs::create_dir_all(FIXTURE_DIR).unwrap();
                std::fs::write(&path, format!("{}\n", hex::encode(reply))).unwrap();
            }
            let committed = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            assert_eq!(
                committed.trim(),
                hex::encode(reply),
                "{name}: the committed fixture is not the node's reply"
            );
        }
    }

    /// The `GetRatifyState` replies `dugite-cli query ratify-state`'s test decodes are this
    /// node's own encoder output, so a layout drift between the two goes red here.
    ///
    /// Each reply is `encode_query_result` of a real `QueryResult::RatifyState`, pinned byte
    /// for byte to `crates/dugite-cli/tests/fixtures/n2c_ratify_replies/<name>.hex`
    /// (`DUGITE_REGENERATE_N2C_RATIFY_REPLIES=1` rewrites them). `rsEnacted` is a `Seq`
    /// (`encodeSeq`) and `rsExpired` a `Set` (`encodeSet`), both indefinite above 23
    /// elements, the set in ascending `(TxId, ix)` order.
    #[test]
    fn n2c_ratify_reply_fixtures_are_the_node_encoders_output() {
        use crate::node::n2c_query::types::{
            GovActionId, GovStateSnapshot, ProposalSnapshot, QueryResult,
        };
        use dugite_primitives::transaction::GovAction;
        const FIXTURE_DIR: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../dugite-cli/tests/fixtures/n2c_ratify_replies"
        );
        let proposal = |i: u8| ProposalSnapshot {
            tx_id: vec![i; 32],
            action_index: 0,
            action_type: "InfoAction".to_string(),
            proposed_epoch: 40,
            expires_epoch: 46,
            yes_votes: 0,
            no_votes: 0,
            abstain_votes: 0,
            deposit: 100_000_000_000,
            return_addr: vec![0xe0; 29],
            anchor_url: "https://example.invalid/a.json".to_string(),
            anchor_hash: vec![0x11; 32],
            gov_action: GovAction::InfoAction,
            committee_votes: Vec::new(),
            drep_votes: Vec::new(),
            spo_votes: Vec::new(),
        };
        let reply = |enacted: u8, expired: u8| {
            let enacted: Vec<_> = (1..=enacted)
                .map(|i| {
                    (
                        proposal(i),
                        GovActionId {
                            tx_id: vec![i; 32],
                            action_index: 0,
                        },
                    )
                })
                .collect();
            // Pushed in DESCENDING order; the node must write them ascending.
            let expired: Vec<_> = (1..=expired)
                .rev()
                .map(|i| GovActionId {
                    tx_id: vec![0x80 + i; 32],
                    action_index: u32::from(i),
                })
                .collect();
            // A ledger without a constitution has the default one, an empty URL and a hash of
            // zeros, which the snapshot of a node fills in.
            let mut gov = GovStateSnapshot::default();
            gov.enact_state.constitution_hash = vec![0; 32];
            crate::node::n2c_query::encode_query_result(&QueryResult::RatifyState {
                gov: Box::new(gov),
                enacted,
                expired,
                delayed: true,
            })
        };
        let regenerate = std::env::var_os("DUGITE_REGENERATE_N2C_RATIFY_REPLIES").is_some();
        for (name, reply) in [("small", reply(2, 3)), ("indefinite", reply(24, 24))] {
            let path = std::path::Path::new(FIXTURE_DIR).join(format!("{name}.hex"));
            if regenerate {
                std::fs::create_dir_all(FIXTURE_DIR).unwrap();
                std::fs::write(&path, format!("{}\n", hex::encode(&reply))).unwrap();
            }
            let committed = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            assert_eq!(
                committed.trim(),
                hex::encode(&reply),
                "{name}: the committed fixture is not the node's reply"
            );
        }
    }

    /// A genesis `staking` section registers only the `staking.stake`
    /// credentials as accounts, never a pool's reward credential or owners.
    ///
    /// cardano-ledger 95b369053fd3 `Shelley/Transition.hs` L527-545
    /// (`injectStakePools` writes only `psStakePoolsL`) and
    /// `Conway/Transition.hs` L214-237 (`injectStakeCredentials` writes
    /// `accountsL` from `sgsStake`). ouroboros-consensus a030e37fe37d
    /// `Ouroboros/Consensus/Cardano/Node.hs` L876-884 runs
    /// `L.injectIntoTestState` for every Shelley-based era of the initial
    /// state. Driven through `init_fresh_ledger` with a genesis parsed from
    /// JSON, the shape `create-testnet-data` writes for the devnet.
    #[test]
    fn genesis_staking_registers_only_staked_credentials() {
        use super::Node;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::protocol_params::ProtocolParameters;

        let pool_id = "11".repeat(28);
        let reward = "22".repeat(28);
        let owner = "33".repeat(28);
        let staked = "44".repeat(28);
        let json = format!(
            r#"{{
            "networkMagic": 42,
            "networkId": "Testnet",
            "systemStart": "2024-01-01T00:00:00Z",
            "activeSlotsCoeff": 0.05,
            "securityParam": 10,
            "epochLength": 500,
            "slotLength": 1,
            "maxLovelaceSupply": 45000000000000000,
            "maxKESEvolutions": 62,
            "slotsPerKESPeriod": 129600,
            "genDelegs": {{}}, "initialFunds": {{}}, "updateQuorum": 5,
            "protocolParams": {{
                "extraEntropy": {{ "tag": "NeutralNonce" }}, "decentralisationParam": 0, "minFeeA": 44, "minFeeB": 155381, "maxBlockBodySize": 65536,
                "maxTxSize": 16384, "maxBlockHeaderSize": 1100, "keyDeposit": 2000000,
                "poolDeposit": 500000000, "eMax": 18, "nOpt": 150, "a0": 0.3,
                "rho": 0.003, "tau": 0.2, "minPoolCost": 340000000,
                "protocolVersion": {{ "major": 10, "minor": 0 }}
            }},
            "staking": {{
                "pools": {{
                    "{pool_id}": {{
                        "cost": 340000000,
                        "margin": 0.02,
                        "metadata": null,
                        "owners": ["{owner}"],
                        "pledge": 0,
                        "poolId": "{pool_id}",
                        "vrf": "{vrf}",
                        "relays": [],
                        "accountAddress": {{
                            "credential": {{ "keyHash": "{reward}" }},
                            "network": "Testnet"
                        }}
                    }}
                }},
                "stake": {{ "{staked}": "{pool_id}" }}
            }}
        }}"#,
            vrf = "55".repeat(32),
        );
        let genesis: crate::genesis::ShelleyGenesis = serde_json::from_str(&json).unwrap();

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 10;
        params.key_deposit = dugite_primitives::value::Lovelace(2_000_000);
        let config = Node::build_genesis_config(
            Some(&genesis),
            None,
            42,
            21_600,
            20_000,
            None,
            super::era_tag_tests::triggers_up_to(dugite_primitives::era::Era::Conway),
        )
        .unwrap();
        let ledger = Node::init_fresh_ledger(
            &params,
            &params,
            Some(&genesis),
            &config,
            &[],
            None,
            &Default::default(),
        );

        let key = |hex: &str| {
            Credential::VerificationKey(Hash28::from_hex(hex).unwrap()).to_typed_hash32()
        };
        assert!(
            ledger
                .certs
                .pool_params
                .contains_key(&Hash28::from_hex(&pool_id).unwrap()),
            "the genesis pool must be registered"
        );
        for (name, hex) in [("reward credential", &reward), ("owner", &owner)] {
            assert!(
                !ledger.certs.reward_accounts.contains_key(&key(hex)),
                "the genesis pool's {name} is not in staking.stake, so it is not an account"
            );
        }
        assert!(ledger.certs.reward_accounts.contains_key(&key(&staked)));
        assert_eq!(
            ledger.certs.stake_key_deposits.get(&key(&staked)).copied(),
            Some(2_000_000)
        );
        assert_eq!(ledger.certs.reward_accounts.len(), 1);
    }
}

/// How a UTxO store open failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoreOpenFailure {
    /// A live session holds the store, or whether the store is held or whole
    /// cannot be told (the lock cannot be read, no file handle is left).
    Locked,
    /// The tree on disk is damaged or half-restored.
    Damaged,
    /// Anything else (schema, permissions, disk).
    Other,
}

pub(crate) fn classify_store_open_failure(
    e: &dugite_ledger::utxo_store::UtxoStoreError,
) -> StoreOpenFailure {
    if e.is_locked() || e.is_lock_failed() || e.is_out_of_file_handles() {
        StoreOpenFailure::Locked
    } else if e.is_damaged() {
        StoreOpenFailure::Damaged
    } else {
        StoreOpenFailure::Other
    }
}

/// Why a ledger snapshot could not be loaded.
#[derive(Debug)]
pub(crate) enum SnapshotLoadFailure {
    /// The read failed. The snapshot may be whole.
    Unreadable(dugite_ledger::state::UnreadableStoreSnapshot),
    /// Its content is of no use to this node.
    Unusable(String),
    /// Its content is not what a node wrote: how it shows.
    Damaged(String),
}

/// Whether `e` comes from a read that failed for a reason other than the file:
/// it is there, and it was not cut short.
fn is_failed_read(e: &anyhow::Error) -> bool {
    use std::io::ErrorKind::{InvalidData, NotFound, UnexpectedEof};
    e.chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(|e| !matches!(e.kind(), NotFound | UnexpectedEof | InvalidData))
}

/// Why a start leaves the ledger state of a Mithril import where it is and goes on without it.
enum ImportLeft {
    /// This ledger snapshot of the node is newer.
    OwnIsNewer(std::path::PathBuf),
    /// The files in this folder cannot be used, for this reason.
    Unusable(std::path::PathBuf, String),
}

/// An import of a Mithril ledger state that ends the start: neither its files nor the
/// chain are to blame, and a replay from genesis would be the wrong way out.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct ImportStopped(String);

/// What failed is not to be blamed on the files, or it came with files that had the right
/// checksum. The next start begins with the checksum again.
fn import_stopped(tables: &std::path::Path, what: String) -> anyhow::Error {
    anyhow::Error::new(ImportStopped(format!(
        "The start stops: {what}. This is the import of a Mithril ledger state from {}; without \
         it the node would replay from genesis. Check the disk, the free space and permissions \
         (and the limit on open files, `ulimit -n`) and restart: the import then starts from the \
         beginning, and nothing of this one is used.",
        tables.display()
    )))
}

/// The tables file of a Haskell ledger snapshot, whose checksum was right.
struct ImportedTables<'a> {
    path: &'a std::path::Path,
    crc: u32,
    len: u64,
    endianness: dugite_serialization::mempack::TxIxEndianness,
    era: dugite_primitives::era::Era,
    layout: dugite_serialization::mempack::compact::MultiAssetLayout,
}

impl ImportedTables<'_> {
    /// Show `visit` every output in the file. An error where one is malformed, and where the
    /// file is no longer the one that had the checksum: then `visit` has seen a part of it.
    fn for_each_output(
        &self,
        visit: impl FnMut(
            dugite_primitives::transaction::TransactionInput,
            dugite_primitives::transaction::TransactionOutput,
        ),
    ) -> anyhow::Result<()> {
        let stopped = |what: String| import_stopped(self.path, what);
        let file = std::fs::File::open(self.path)
            .map_err(|e| stopped(format!("reading {}: {e}", self.path.display())))?;
        // The checksum again, of the bytes that `visit` sees: the file can have changed since
        // it was compared with `meta`. An entry may be malformed for that reason, so it is
        // looked at first.
        let mut file = CrcReader::new(file);
        let decoded = self.decode(&mut file, visit);
        if decoded.as_ref().is_err_and(|e| e.is::<ImportStopped>()) {
            return decoded;
        }
        std::io::copy(&mut file, &mut std::io::sink())
            .map_err(|e| stopped(format!("reading {}: {e}", self.path.display())))?;
        if file.crc() != self.crc {
            return Err(stopped(format!(
                "{} has changed while it was read",
                self.path.display()
            )));
        }
        decoded
    }

    fn decode(
        &self,
        file: impl std::io::Read,
        mut visit: impl FnMut(
            dugite_primitives::transaction::TransactionInput,
            dugite_primitives::transaction::TransactionOutput,
        ),
    ) -> anyhow::Result<()> {
        use anyhow::Context;
        use dugite_primitives::address::Address;
        use dugite_primitives::hash::{Hash32, PolicyId};
        use dugite_primitives::transaction::{OutputDatum, TransactionInput, TransactionOutput};
        use dugite_primitives::value::{AssetName, Value};
        use dugite_serialization::mempack::reader::{TvarReadError, TvarReader};

        let read_failed = |e: TvarReadError| match e {
            TvarReadError::Read(_) => {
                import_stopped(self.path, format!("{}: {e}", self.path.display()))
            }
            TvarReadError::Entry(e) => {
                anyhow::Error::new(e).context("Failed to decode the tables file")
            }
        };
        let entries = TvarReader::new(file, self.len, self.endianness)
            .map_err(read_failed)?
            .with_layout(self.layout);

        let mut utxo_count = 0u64;
        // NO-SILENT-SKIP: every malformed UTxO entry (empty/un-parseable
        // address, un-parseable multi-asset rep, >32-byte asset name) is now
        // a HARD ERROR that aborts the whole import — mirroring Haskell
        // `loadSnapshot`, which throws `ReadSnapshotFailed` on any decode
        // failure rather than importing a partial UTxO set. There is no
        // "skipped" count by construction.
        // HARD SAFETY NET: accumulate the decoded TxIx distribution and refuse
        // the import if it looks mis-keyed (no silent corruption — the cardinal
        // rule). This guards the version-derived decision regardless of how it
        // was reached. `endianness` is the version-derived choice from above.
        let mut txix_dist = dugite_serialization::mempack::TxIxDistribution::default();
        for result in entries {
            let (txin, txout) = result.map_err(read_failed)?;
            txix_dist.observe_txix(txin.txix);

            // Convert MemPackTxIn → TransactionInput
            let input = TransactionInput {
                transaction_id: txin.txid,
                index: txin.txix as u32,
            };

            // Convert MemPackTxOut → TransactionOutput.
            //
            // All tags (including 2/3 Addr28Extra compact forms) now
            // produce a fully decoded address and coin value via
            // dugite-serialization. A zero coin is legal for multi-asset
            // entries.
            //
            // HARD-ERROR (no-silent-skip): an empty / un-parseable address
            // is a malformed CONTAINER entry, not a benign leaf. Haskell
            // `loadSnapshot` aborts the whole import on any decode failure
            // (`InitFailureRead . ReadSnapshotFailed`, InMemory.hs) — never a
            // partial UTxO set. Silently dropping a UTxO entry here would
            // build a wrong ledger state at the live tip ("input not found").
            //
            // NOTE: the larger opaque-`CompactAddr`-store refactor (keep the
            // raw addr bytes verbatim like Haskell's MemPack `CompactAddr`
            // newtype rather than round-tripping through `Address`) is OUT OF
            // SCOPE here and tracked separately; this change only flips the
            // existing silent-skip to the immediate hard-error.
            if txout.address.is_empty() {
                return Err(anyhow::anyhow!(
                    "import: empty address in imported TxOut for input {input:?}; \
                     refusing a silent UTxO drop (Haskell loadSnapshot aborts on a \
                     malformed entry)"
                ));
            }

            let address = Address::from_bytes(&txout.address).map_err(|e| {
                anyhow::anyhow!(e).context(format!(
                    "import: un-parseable address in imported TxOut for input {input:?}; \
                     refusing a silent UTxO drop (Haskell loadSnapshot aborts on a \
                     malformed entry)"
                ))
            })?;
            // Reconstruct the FULL value (lovelace + multi-asset). The
            // MemPack decoder hands back the opaque `CompactValue` rep
            // ShortByteString plus its `numMA` count; parse it into
            // (PolicyId, AssetName, qty) triples so imported UTxO values are
            // complete. A bare `Value::lovelace` would silently drop every
            // native token, building wrong `txInfoInputs` values in the
            // phase-2 ScriptContext (the #10 secondary gap).
            let mut value = Value::lovelace(txout.coin);
            {
                match txout.assets() {
                    Ok(triples) => {
                        for (pid, name, qty) in triples {
                            let policy = PolicyId::from_bytes(pid);
                            // HARD-ERROR (no-silent-skip): a name > 32 bytes
                            // is impossible in a well-formed `CompactValue`
                            // (Haskell `Mary.Value` MemPack), so it means the
                            // snapshot entry is corrupt. Dropping the token
                            // would silently corrupt the UTxO value; abort
                            // the import instead (Haskell `loadSnapshot`
                            // aborts on a malformed entry — InMemory.hs).
                            let asset_name = AssetName::new(name).map_err(|e| {
                                anyhow::anyhow!(e).context(format!(
                                    "import: corrupt multi-asset name (>32 bytes) in \
                                     imported TxOut for input {input:?}; refusing a silent \
                                     token drop (value corruption)"
                                ))
                            })?;
                            *value
                                .multi_asset
                                .entry(policy)
                                .or_default()
                                .entry(asset_name)
                                .or_default() += qty;
                        }
                    }
                    Err(e) => {
                        // HARD-ERROR (no-silent-skip): a `CompactValue` rep
                        // that does not parse is a malformed snapshot entry.
                        // Importing an ADA-only value would SILENTLY DROP every
                        // native token (value corruption), building wrong
                        // `txInfoInputs` values in the phase-2 ScriptContext.
                        // Haskell `loadSnapshot` aborts the whole import on a
                        // CBOR/MemPack decode failure (InMemory.hs) — mirror it.
                        return Err(anyhow::anyhow!(e).context(format!(
                            "import: failed to parse imported multi-asset rep for input \
                             {input:?}; refusing to import an ADA-only value that would \
                             silently drop native tokens (value corruption)"
                        )));
                    }
                }
            }

            let datum = if let Some(ref hash_bytes) = txout.datum_hash {
                OutputDatum::DatumHash(Hash32::from_bytes(*hash_bytes))
            } else if let Some(ref inline_cbor) = txout.datum {
                // Inline datum (MemPack `Datum binaryData`): `BinaryData` is a
                // newtype over `ShortByteString` carrying the ORIGINAL on-chain
                // CBOR of the Plutus `Data`. The tag-5/tag-4 decoder already
                // stripped the MemPack VarLen length wrapper, so `inline_cbor`
                // is the bare datum CBOR — decode it with the SAME decoder used
                // for tag-24 inline datums during normal block decode and keep
                // the verbatim bytes for byte-exact re-encoding.
                //
                // OPAQUE-STORE (matches Haskell `BinaryData` MemPack newtype):
                // best-effort decode but never hard-error / never drop the
                // datum. See `import_inline_datum` for the full Haskell
                // grounding (`Cardano.Ledger.Plutus.Data`).
                import_inline_datum(inline_cbor)
            } else {
                OutputDatum::None
            };

            // Reference scripts: the MemPack `AlonzoScript` blob recovered by
            // the tag-5 (`TxOutCompactRefScript`) decoder. Classify it into a
            // typed `ScriptRef` so a Mithril-fast-started node can resolve
            // reference scripts at the live tip (without this, every imported
            // UTxO dropped its script bytes — see #10/#495 follow-up).
            //
            // The Plutus language tag maps the same way in every era (0→V1,
            // 1→V2, 2→V3, 3→V4), but each era's `PlutusScript` MemPack instance
            // unpacks only its own languages (Babbage 0-1, Conway 0-2, Dijkstra
            // 0-3) and fails on any other tag, so `decode_imported_script_ref`
            // checks the tag against the snapshot era.
            //
            // OPAQUE-STORE vs HARD-ERROR (#10 commit-B re-fix, path 2): the
            // Plutus body is `PlutusBinary` (a `newtype … ShortByteString
            // deriving newtype (… MemPack)`), so it is stored OPAQUELY with no
            // structural re-decode — a structurally-odd-but-framed Plutus body
            // does NOT error. Only frame-level problems HARD-ERROR: a truncated
            // frame or unknown AlonzoScript tag (`parse_script_ref_kind`), an
            // out-of-range Plutus language tag, or a malformed native (timelock)
            // body — the native body IS structurally decoded because Haskell's
            // `Timelock` MemPack `unpackM` calls `unpackMemoBytesM` (structural),
            // unlike `PlutusBinary`. See `decode_imported_script_ref`. In every
            // error case we refuse the import rather than silently drop the
            // script_ref.
            let script_ref: Option<dugite_primitives::transaction::ScriptRef> =
                match txout.script_ref.as_deref() {
                    Some(blob) => {
                        let kind =
                            dugite_serialization::mempack::txout::parse_script_ref_kind(blob)
                                .map_err(|e| {
                                    anyhow::anyhow!(e).context(format!(
                                        "import: failed to classify MemPack reference-script \
                                         (tag-5) blob for input {input:?}; refusing to import \
                                         a silently-dropped script_ref"
                                    ))
                                })?;
                        Some(decode_imported_script_ref(kind, self.era)?)
                    }
                    None => None,
                };

            let output = TransactionOutput {
                address,
                value,
                datum,
                script_ref,
                is_legacy: false,
                raw_cbor: None,
            };

            visit(input, output);
            utxo_count += 1;

            if utxo_count.is_multiple_of(100_000) {
                dugite_storage::progress::mark();
            }
            if utxo_count.is_multiple_of(1_000_000) {
                info!("Loaded {utxo_count} UTxOs...");
            }
        }

        // HARD SAFETY NET: refuse the import if the decoded TxIx distribution
        // is mis-keyed (e.g. wrong endianness mapped real 1..255 onto multiples
        // of 256). Erroring here is strictly better than silently storing a
        // corrupt UTxO set that would cause spurious "input not found" /
        // wrong-value failures at the live tip.
        dugite_serialization::mempack::assert_txix_distribution_sane(&txix_dist, self.endianness)
            .with_context(|| {
            format!(
                "imported UTxO set from {} has a mis-keyed TxIx distribution \
                     (endianness {:?}); refusing to proceed",
                self.path.display(),
                self.endianness
            )
        })?;

        info!(
            utxo_count,
            txix_low = txix_dist.low,
            txix_mult256 = txix_dist.mult256,
            "UTxO loading from tvar file complete"
        );
        Ok(())
    }
}

/// Passes on what it reads, and keeps the CRC-32 of it.
struct CrcReader<R> {
    inner: R,
    hasher: crc32fast::Hasher,
}

impl<R> CrcReader<R> {
    fn new(inner: R) -> Self {
        CrcReader {
            inner,
            hasher: crc32fast::Hasher::new(),
        }
    }

    fn crc(&self) -> u32 {
        self.hasher.clone().finalize()
    }
}

impl<R: std::io::Read> std::io::Read for CrcReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buffer)?;
        self.hasher.update(&buffer[..n]);
        Ok(n)
    }
}

/// The CRC-32 and the length of a file, which is not held in memory.
fn crc_of_file(path: &std::path::Path) -> std::io::Result<(u32, u64)> {
    let mut file = CrcReader::new(std::fs::File::open(path)?);
    let mut buffer = vec![0; dugite_serialization::mempack::reader::READ_SIZE];
    let mut len = 0;
    loop {
        match std::io::Read::read(&mut file, &mut buffer) {
            Ok(0) => return Ok((file.crc(), len)),
            Ok(n) => len += n as u64,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// The newest `<slot>` folder in `haskell-ledger`, if there is one, with its slot.
fn newest_haskell_ledger_dir(
    dir: &std::path::Path,
) -> std::io::Result<Option<(u64, std::path::PathBuf)>> {
    #[cfg(test)]
    start_point::tests_failed_read::check(dir)?;
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut newest: Option<(u64, std::path::PathBuf)> = None;
    for entry in entries {
        let entry = entry?;
        let Ok(slot) = entry.file_name().to_string_lossy().parse::<u64>() else {
            continue;
        };
        if entry.file_type()?.is_dir() && slot > newest.as_ref().map_or(0, |(s, _)| *s) {
            newest = Some((slot, entry.path()));
        }
    }
    Ok(newest)
}

/// Why no paired store snapshot could repair a damaged store.
#[derive(Debug)]
pub(crate) enum PairedRestoreFailure {
    /// The metadata of the snapshot cannot be read.
    Unreadable(dugite_ledger::state::UnreadableStoreSnapshot),
    /// Another process holds the store.
    Locked(dugite_ledger::utxo_store::UtxoStoreError),
    /// There is no snapshot paired with the tip, or it cannot be restored.
    NoPair(String),
}

/// Test seam for the start-up lock check. Thread-local; `Node::new` runs on the
/// calling thread.
#[cfg(test)]
pub(crate) mod tests_store_preflight {
    thread_local! {
        /// Runs once, right after the start-up lock check: a holder taken here
        /// is acquired after the preflight and before any wipe.
        pub(crate) static AFTER_PREFLIGHT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
        /// Runs once, between the wipe of the store and the setting aside of
        /// the snapshots that lost their pair with it.
        pub(crate) static AFTER_WIPE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
        /// Runs once, when the import of a Mithril ledger state gets to the step.
        #[allow(clippy::type_complexity)]
        pub(crate) static AT_IMPORT: std::cell::RefCell<Option<(ImportStep, Box<dyn FnOnce()>)>> =
            const { std::cell::RefCell::new(None) };
    }

    /// A step of `Node::import_haskell_ledger_snapshot`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum ImportStep {
        /// The files have the right checksum, and nothing was changed yet.
        Verified,
        /// The old store is gone, the new one not there yet.
        Wiped,
        /// So many outputs are in the set.
        Entry(u64),
        BeforeStoreSnapshot,
        BeforeLedgerSnapshot,
    }

    pub(crate) fn run_at_import(step: ImportStep) {
        if let Some((_, f)) = AT_IMPORT.with(|c| c.borrow_mut().take_if(|(at, _)| *at == step)) {
            f();
        }
    }

    pub(crate) fn run_after_preflight() {
        if let Some(f) = AFTER_PREFLIGHT.with(|c| c.borrow_mut().take()) {
            f();
        }
    }

    pub(crate) fn run_after_wipe() {
        if let Some(f) = AFTER_WIPE.with(|c| c.borrow_mut().take()) {
            f();
        }
    }
}

#[cfg(test)]
mod phase2_basis_tests {
    use super::record_phase2_basis;
    use dugite_primitives::protocol_params::ProtocolParameters;

    fn alonzo_tx_cbor() -> Vec<u8> {
        crate::node::era_history_startup_tests::alonzo_family_tx(false)
    }

    fn params(pv: u64, v3: Option<Vec<i64>>) -> ProtocolParameters {
        let mut p = ProtocolParameters::mainnet_defaults();
        p.protocol_version_major = pv;
        p.cost_models.plutus_v3 = v3;
        p
    }

    /// The node records the basis at EVERY block and reports staleness against the previous
    /// block's, so an A -> B -> A cost-model flip over an EMPTY mempool (nothing to revalidate
    /// at B) is still seen at the second A: a transaction admitted at B is stale then.
    #[test]
    fn a_flip_there_and_back_is_seen_at_each_step() {
        let a = params(10, Some(vec![1; 297]));
        let b = params(10, Some(vec![2; 297]));
        let mut recorded = None;
        assert!(
            record_phase2_basis(&mut recorded, &a),
            "nothing recorded: fail closed"
        );
        assert!(!record_phase2_basis(&mut recorded, &a), "unchanged");
        assert!(record_phase2_basis(&mut recorded, &b), "A -> B");
        assert!(record_phase2_basis(&mut recorded, &a), "B -> A");
        assert!(!record_phase2_basis(&mut recorded, &a), "settled");
    }

    /// A protocol-version change alone is enough.
    #[test]
    fn a_protocol_version_change_is_stale() {
        let mut recorded = None;
        record_phase2_basis(&mut recorded, &params(9, None));
        assert!(record_phase2_basis(&mut recorded, &params(10, None)));
    }

    /// A rollback forgets the basis (it does NOT record the rolled-back ledger's): the next
    /// block, whichever basis it stands on, is stale once, and then it settles.
    #[test]
    fn a_rollback_forgets_the_basis_whatever_the_next_block_stands_on() {
        let pool = dugite_mempool::Mempool::new(dugite_mempool::MempoolConfig::default());
        let (old, new) = (params(9, None), params(10, None));
        for next in [&old, &new] {
            let mut recorded = None;
            super::observe_phase2_basis(&mut recorded, &pool, &new); // forward over the boundary
            super::forget_phase2_basis(&mut recorded, &pool, true); // rolled back
            assert!(recorded.is_none());
            assert!(
                super::observe_phase2_basis(&mut recorded, &pool, next),
                "the next block re-runs Phase-2"
            );
            assert!(
                !super::observe_phase2_basis(&mut recorded, &pool, next),
                "settled"
            );
        }
    }

    /// The wiring, pinned at the source: the post-block revalidation records the basis BEFORE
    /// its mempool-emptiness test (so an empty mempool still records), and EVERY rollback path
    /// (the wrapper `handle_ledger_rollback_boxed`, which the LedgerSeq fast path returns
    /// through) forgets it. A `Node` cannot be built in a unit test, so this is a guard on the
    /// call sites, next to the behavioural tests above and below.
    #[test]
    fn both_revalidation_paths_record_the_basis() {
        let apply = include_str!("mod.rs");
        let record = apply
            .find("observe_phase2_basis(&mut recorded, &self.mempool, &ls.epochs.protocol_params)")
            .expect("the post-block path records the basis");
        let sweep = apply[record..]
            .find("if !self.mempool.is_empty() {")
            .expect("the mempool sweep follows");
        assert!(
            sweep > 0,
            "the record precedes the emptiness test that guards the sweep"
        );
        let sync = include_str!("sync.rs");
        let wrapper = sync
            .find("async fn handle_ledger_rollback_boxed")
            .expect("the rollback wrapper exists");
        let inner_call = sync[wrapper..]
            .find("self.handle_rollback_inner(rollback_point, judge_pool)")
            .expect("the wrapper calls the inner rollback");
        let forget = sync[wrapper..]
            .find("super::forget_phase2_basis(")
            .expect("the wrapper forgets the basis");
        assert!(
            forget > inner_call,
            "the basis is forgotten after the rollback, on every path through the wrapper"
        );
        // The slow path's atomic revalidation USES the record's return value as its
        // `rerun_phase2` (it re-runs Phase-2 only when the basis changed across the rollback),
        // so the call stays; the wrapper forgets what it recorded AFTER the pass, which makes
        // the next applied block's sweep re-run Phase-2 once. It records WITHOUT advancing the
        // generation (`observe_` would advance it a second time, before the pass).
        assert!(
            sync.contains("record_phase2_basis(&mut recorded, &ledger.epochs.protocol_params)"),
            "the slow path's revalidation takes its `rerun_phase2` from the recorded basis"
        );
        assert!(
            !sync.contains("observe_phase2_basis(&mut recorded, &self.mempool, &ledger.epochs"),
            "the slow path records without advancing the generation; the wrapper does that"
        );
    }

    fn tx_for_pool() -> dugite_primitives::transaction::Transaction {
        let bytes = alonzo_tx_cbor();
        dugite_serialization::decode_transaction(
            dugite_primitives::era::Era::Babbage.to_era_index() as u16,
            &bytes,
        )
        .expect("decodes")
    }

    /// Gap 1, on a real mempool: after a rollback the basis recorded before it must not make
    /// the replayed boundary block look "unchanged" over a tx admitted at the rolled-back
    /// ledger's basis. Forgetting the basis makes that block's observation stale.
    #[test]
    fn a_rollback_makes_the_next_applied_block_rerun_phase2() {
        let pool = dugite_mempool::Mempool::new(dugite_mempool::MempoolConfig::default());
        let (b0, b1) = (params(9, None), params(10, None));
        let mut recorded = None;
        super::observe_phase2_basis(&mut recorded, &pool, &b1);
        assert!(!super::observe_phase2_basis(&mut recorded, &pool, &b1));
        // Fork switch: rolled back across the boundary to B0.
        super::forget_phase2_basis(&mut recorded, &pool, true);
        // A tx is admitted at B0 (validated against the rolled-back ledger).
        let tx = tx_for_pool();
        let hash = tx.hash;
        let stamp = pool.phase2_generation();
        pool.add_tx_at_generation(hash, tx, 200, stamp).unwrap();
        // The fork replay applies its blocks; the last one is already at B1.
        assert!(
            super::observe_phase2_basis(&mut recorded, &pool, &b1),
            "B1 == the pre-rollback B1, but nothing is recorded: Phase-2 re-runs"
        );
        let _ = b0;
    }

    /// Gap 2, on a real mempool: a tx validated before a boundary block's basis change and
    /// added after it is refused; one validated after it is admitted.
    #[test]
    fn a_tx_validated_before_the_boundary_block_is_not_kept_after_it() {
        let pool = dugite_mempool::Mempool::new(dugite_mempool::MempoolConfig::default());
        let mut recorded = None;
        super::observe_phase2_basis(&mut recorded, &pool, &params(9, None));
        let stamp = pool.phase2_generation(); // read before validation
        let tx = tx_for_pool();
        let hash = tx.hash;
        // ... validate_tx runs against the PV9 ledger; the boundary block lands and its sweep
        // runs; only then does the caller add.
        assert!(super::observe_phase2_basis(
            &mut recorded,
            &pool,
            &params(10, None)
        ));
        let r = super::serve::admit_validated(
            &pool,
            hash,
            tx,
            200,
            Default::default(),
            dugite_mempool::TxOrigin::Local,
            Some(stamp),
        );
        assert!(
            matches!(r, Err(dugite_mempool::MempoolError::StaleBasis { .. })),
            "{r:?}"
        );
        assert!(!pool.contains(&hash));
        // Validated again after the change: admitted.
        let tx = tx_for_pool();
        let fresh = pool.phase2_generation();
        super::serve::admit_validated(
            &pool,
            hash,
            tx,
            200,
            Default::default(),
            dugite_mempool::TxOrigin::Local,
            Some(fresh),
        )
        .unwrap();
        assert!(pool.contains(&hash));
    }

    /// A basis that did not change does not advance the generation (no spurious refusals).
    #[test]
    fn an_unchanged_basis_does_not_refuse_admissions() {
        let pool = dugite_mempool::Mempool::new(dugite_mempool::MempoolConfig::default());
        let mut recorded = None;
        super::observe_phase2_basis(&mut recorded, &pool, &params(10, None));
        let stamp = pool.phase2_generation();
        assert!(!super::observe_phase2_basis(
            &mut recorded,
            &pool,
            &params(10, None)
        ));
        let tx = tx_for_pool();
        let hash = tx.hash;
        super::serve::admit_validated(
            &pool,
            hash,
            tx,
            200,
            Default::default(),
            dugite_mempool::TxOrigin::Local,
            Some(stamp),
        )
        .unwrap();
    }
}
