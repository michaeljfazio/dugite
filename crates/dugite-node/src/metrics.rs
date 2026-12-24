use crate::node::header_refusal::Reason;
use crate::node::header_shadow::{Finding, LeftOut};
use crate::node::sync::ChainSyncClientResult;
use dugite_network::accept::{limit_key, AcceptFailures, LogLimit};
use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{error, info, warn};

/// Duration in seconds after which the node is considered "stalled" if no blocks received
/// and sync progress is below 99%.
const STALLED_THRESHOLD_SECS: u64 = 300; // 5 minutes

/// Tracks process CPU utilization between samples.
///
/// Computes CPU percentage by comparing cumulative process CPU time (user +
/// kernel) across two wall-clock samples.  The percentage is relative to one
/// logical CPU core, so values > 100 are possible on multi-threaded workloads.
///
/// Platform notes:
/// - Linux: reads `/proc/self/stat` fields 14 (utime) and 15 (stime) in clock
///   ticks, then divides by the tick frequency obtained from `libc::sysconf`.
/// - macOS: shell out to `ps -o pcpu= -p <pid>` which reports instantaneous
///   CPU% directly — cheap enough for a 5-second polling window.
/// - Other platforms: returns 0.0 (no-op, no external dependencies needed).
struct CpuTracker {
    /// Wall-clock time of the previous sample.
    last_wall: std::time::Instant,
    /// Cumulative CPU ticks (utime + stime) at the previous sample.
    /// Stored as 0 on non-Linux platforms (unused).
    last_cpu_ticks: u64,
    /// CPU percentage from the most recent interval (updated on each `sample()`).
    last_pct: f64,
    /// Cumulative CPU seconds (utime + stime / CLK_TCK) updated on each sample.
    /// Used to expose `dugite_cpu_seconds_total`.
    cumulative_cpu_secs: f64,
}

impl CpuTracker {
    fn new() -> Self {
        Self {
            last_wall: std::time::Instant::now(),
            last_cpu_ticks: read_cpu_ticks_linux(),
            last_pct: 0.0,
            cumulative_cpu_secs: 0.0,
        }
    }

    /// Sample current CPU usage.
    ///
    /// Returns the CPU percentage consumed since the previous call (0.0–100.0+
    /// per core).  Also updates `self.cumulative_cpu_secs`.
    fn sample(&mut self) -> f64 {
        let pct = sample_cpu_pct_impl(
            &mut self.last_wall,
            &mut self.last_cpu_ticks,
            &mut self.cumulative_cpu_secs,
        );
        self.last_pct = pct;
        pct
    }
}

// ---------------------------------------------------------------------------
// Linux implementation — /proc/self/stat
// ---------------------------------------------------------------------------

/// Read the sum of `utime + stime` (in clock ticks) from `/proc/self/stat`.
/// Returns 0 on non-Linux platforms or if the file cannot be parsed.
#[cfg(target_os = "linux")]
fn read_cpu_ticks_linux() -> u64 {
    // /proc/self/stat is a single space-separated line; fields are 1-indexed
    // in the proc(5) man page.  Fields 14 (utime) and 15 (stime) are the
    // user-mode and kernel-mode CPU times in clock ticks.
    //
    // Field 2 (comm) can contain spaces inside parentheses, so we locate the
    // closing ')' and split from there to get the remaining positional fields.
    std::fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|s| {
            // Skip past the closing ')' of the comm field.
            let after_comm = s.find(')')? + 1;
            let rest = s[after_comm..].trim_start();
            // Remaining fields are whitespace-separated; 0-indexed from here:
            //   0 = state (field 3)
            //   ...
            //  11 = utime (field 14)
            //  12 = stime (field 15)
            let fields: Vec<&str> = rest.split_whitespace().collect();
            let utime: u64 = fields.get(11)?.parse().ok()?;
            let stime: u64 = fields.get(12)?.parse().ok()?;
            Some(utime + stime)
        })
        .unwrap_or(0)
}

#[cfg(not(target_os = "linux"))]
fn read_cpu_ticks_linux() -> u64 {
    0
}

/// Return the number of clock ticks per second (`_SC_CLK_TCK`).
///
/// 100 is the correct value on virtually all Linux systems but we read the
/// actual kernel-reported value to be accurate.  The result is cached after
/// the first call via a `std::sync::OnceLock`.
#[cfg(target_os = "linux")]
fn clk_tck() -> u64 {
    static CLK_TCK: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *CLK_TCK.get_or_init(|| {
        // SAFETY: sysconf is always safe to call with _SC_CLK_TCK.
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if ticks > 0 {
            ticks as u64
        } else {
            100
        }
    })
}

// ---------------------------------------------------------------------------
// Platform-dispatched sampling
// ---------------------------------------------------------------------------

/// Compute the CPU percentage consumed since the last call and update
/// the cumulative CPU seconds counter.
///
/// On Linux: delta_ticks / clk_tck / elapsed_wall_secs * 100.
/// On macOS: one `ps -o pcpu=` shell-out per call.
/// Elsewhere: 0.0 always.
#[cfg(target_os = "linux")]
fn sample_cpu_pct_impl(
    last_wall: &mut std::time::Instant,
    last_ticks: &mut u64,
    cumulative_secs: &mut f64,
) -> f64 {
    let now_wall = std::time::Instant::now();
    let elapsed_wall = now_wall.duration_since(*last_wall).as_secs_f64();

    let current_ticks = read_cpu_ticks_linux();
    let tck = clk_tck();

    // Guard against clock going backwards or zero elapsed time.
    if elapsed_wall < 0.001 || tck == 0 {
        return 0.0;
    }

    let delta_ticks = current_ticks.saturating_sub(*last_ticks);
    let delta_cpu_secs = delta_ticks as f64 / tck as f64;

    *cumulative_secs += delta_cpu_secs;
    *last_wall = now_wall;
    *last_ticks = current_ticks;

    // Clamp to a sane ceiling (400% = 4 fully-loaded cores).
    (delta_cpu_secs / elapsed_wall * 100.0).clamp(0.0, 400.0)
}

#[cfg(target_os = "macos")]
fn sample_cpu_pct_impl(
    last_wall: &mut std::time::Instant,
    _last_ticks: &mut u64,
    cumulative_secs: &mut f64,
) -> f64 {
    // `ps -o pcpu=` emits the CPU% since process start (not since last call),
    // which is what we want for the gauge display.  The shell-out takes ~5 ms
    // on macOS; acceptable for a monitoring interval of >= 2 seconds.
    let pct = std::process::Command::new("ps")
        .args(["-o", "pcpu=", "-p", &std::process::id().to_string()])
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .unwrap_or(0.0);

    // Update cumulative seconds from the elapsed wall time and the current %.
    let now_wall = std::time::Instant::now();
    let elapsed_wall = now_wall.duration_since(*last_wall).as_secs_f64();
    *last_wall = now_wall;
    // Approximate: pct is since-start average, so delta = pct/100 * elapsed_wall.
    *cumulative_secs += (pct / 100.0) * elapsed_wall;

    pct.clamp(0.0, 400.0)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn sample_cpu_pct_impl(
    _last_wall: &mut std::time::Instant,
    _last_ticks: &mut u64,
    _cumulative_secs: &mut f64,
) -> f64 {
    0.0
}

/// Sync progress threshold (as percentage * 100) at or above which the node is "healthy".
const SYNCED_THRESHOLD: u64 = 9990; // 99.9% (stored as pct * 100)

/// Fixed histogram bucket boundaries (in milliseconds) for latency tracking.
const LATENCY_BUCKETS_MS: &[f64] = &[
    1.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0, 10000.0,
];

/// The last and the longest of the durations recorded since the node started, in
/// milliseconds (part of one counts as nothing).
#[derive(Debug, Default)]
pub struct LastAndMax {
    pub last_ms: AtomicU64,
    pub max_ms: AtomicU64,
}

impl LastAndMax {
    pub fn record(&self, duration: Duration) {
        let ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        self.last_ms.store(ms, Ordering::Relaxed);
        self.max_ms.fetch_max(ms, Ordering::Relaxed);
    }
}

/// Prometheus-style histogram with fixed buckets.
#[derive(Debug)]
pub struct Histogram {
    /// Count of observations in each bucket (cumulative upper bound).
    buckets: Vec<AtomicU64>,
    /// Total count of observations.
    count: AtomicU64,
    /// Sum of all observed values (stored as f64 bits for atomicity).
    sum_bits: AtomicU64,
}

impl Histogram {
    fn new() -> Self {
        Histogram {
            buckets: (0..LATENCY_BUCKETS_MS.len())
                .map(|_| AtomicU64::new(0))
                .collect(),
            count: AtomicU64::new(0),
            sum_bits: AtomicU64::new(f64::to_bits(0.0)),
        }
    }

    /// Record an observation (value in milliseconds).
    /// Increments the first bucket whose upper bound >= value_ms.
    pub fn observe(&self, value_ms: f64) {
        for (i, &bound) in LATENCY_BUCKETS_MS.iter().enumerate() {
            if value_ms <= bound {
                self.buckets[i].fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
        self.count.fetch_add(1, Ordering::Relaxed);
        // Approximate sum update — relaxed ordering is fine for metrics
        loop {
            let old_bits = self.sum_bits.load(Ordering::Relaxed);
            let old_sum = f64::from_bits(old_bits);
            let new_sum = old_sum + value_ms;
            if self
                .sum_bits
                .compare_exchange_weak(
                    old_bits,
                    f64::to_bits(new_sum),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                break;
            }
        }
    }

    /// Format as Prometheus histogram lines.
    fn to_prometheus(&self, name: &str, help: &str) -> String {
        let mut out = String::new();
        out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} histogram\n"));
        let mut cumulative = 0u64;
        for (i, &bound) in LATENCY_BUCKETS_MS.iter().enumerate() {
            cumulative += self.buckets[i].load(Ordering::Relaxed);
            out.push_str(&format!("{name}_bucket{{le=\"{bound}\"}} {cumulative}\n"));
        }
        let total = self.count.load(Ordering::Relaxed);
        out.push_str(&format!("{name}_bucket{{le=\"+Inf\"}} {total}\n"));
        let sum = f64::from_bits(self.sum_bits.load(Ordering::Relaxed));
        out.push_str(&format!("{name}_sum {sum}\n"));
        out.push_str(&format!("{name}_count {total}\n"));
        out
    }
}

/// Get the current resident set size (RSS) of this process in bytes.
fn get_resident_memory_bytes() -> u64 {
    get_resident_memory_bytes_impl()
}

#[cfg(target_os = "linux")]
fn get_resident_memory_bytes_impl() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
        })
        .map(|kb| kb * 1024)
        .unwrap_or(0)
}

#[cfg(target_os = "macos")]
fn get_resident_memory_bytes_impl() -> u64 {
    std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|kb| kb * 1024)
        .unwrap_or(0)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn get_resident_memory_bytes_impl() -> u64 {
    0
}

/// Get total system physical memory in bytes.
///
/// Used to compute the process RSS fraction for the TUI memory bar.
/// Returns 0 on unsupported platforms (bar will be hidden).
fn get_total_memory_bytes() -> u64 {
    get_total_memory_bytes_impl()
}

#[cfg(target_os = "linux")]
fn get_total_memory_bytes_impl() -> u64 {
    // /proc/meminfo line: "MemTotal:       16384000 kB"
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("MemTotal:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
        })
        .map(|kb| kb * 1024)
        .unwrap_or(0)
}

#[cfg(target_os = "macos")]
fn get_total_memory_bytes_impl() -> u64 {
    // sysctl hw.memsize returns total physical RAM as a string integer.
    std::process::Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn get_total_memory_bytes_impl() -> u64 {
    0
}

/// Compute sync progress as a percentage in `[0, 100]`, **time-based**.
///
/// All three arguments are wall-clock milliseconds (UNIX epoch):
/// - `tip_time_ms` — the wall-clock time of the local tip's slot, converted
///   era-aware (Byron 20 s slots vs Shelley+ 1 s slots) via the HFC era history.
/// - `genesis_ms` — the chain's system start (Byron genesis).
/// - `now_ms` — the current wall-clock time.
///
/// Progress is `(tip_time − genesis) / (now − genesis)`, matching cardano-node's
/// definition (`Cardano.Slotting.Slot` / `getSyncPercentage` use tip-time vs
/// now). A raw slot ratio (`applied_slot / peer_tip_slot`) is WRONG across the
/// Byron→Shelley boundary: Byron's 4.49M slots are 20 s each (~2.85 yr) while
/// Shelley+ slots are 1 s, so at ~18% of the chain in time the slot ratio reads
/// only ~1.3% (the bug this replaces — dugite-monitor showed 1.2% at block
/// ~2.3M where the chain is ~18% synced by time/block count).
pub fn compute_sync_progress(tip_time_ms: i64, genesis_ms: i64, now_ms: i64) -> f64 {
    // Byte-faithful mirror of `cardano-cli query tip`'s `percentage`
    // (cardano-cli `Cardano.CLI.EraBased.Query.Run.percentage`): a time-based
    // ratio of the tip block's wall-clock time to now — both as RelativeTime
    // from the system start (`genesis_ms`) — with a **600-second tolerance**
    // that snaps to exactly 100.0 when the tip is within 600 s of now. This is
    // why a caught-up node reports 100.00% even though the latest block is
    // always ~20 s old (preprod/mainnet block time), instead of 99.99%.
    //
    // All arithmetic is in integer seconds (floored, matching Haskell's
    // `floor . nominalDiffTimeToSeconds`), with `+1` on both terms to keep them
    // strictly positive and avoid 0/0 at genesis.
    const TOLERANCE_SECS: i64 = 600;
    let tip_secs = (tip_time_ms - genesis_ms).max(0) / 1000;
    let now_secs = (now_ms - genesis_ms).max(0) / 1000;
    let sa = tip_secs + 1;
    let sb = now_secs + 1;
    // Fast-forward the tip by the tolerance, but never past now.
    let ua = (sa + TOLERANCE_SECS).min(sb);
    ((ua as f64 / sb as f64) * 100.0).clamp(0.0, 100.0)
}

/// Node metrics for monitoring
pub struct NodeMetrics {
    pub blocks_received: AtomicU64,
    pub blocks_applied: AtomicU64,
    pub transactions_received: AtomicU64,
    pub transactions_validated: AtomicU64,
    pub transactions_rejected: AtomicU64,
    /// Cumulative number of fetched blocks rejected by the ledger apply step.
    /// Incremented on every `LedgerError` from `apply_block_with_delta` in
    /// the live-tip path.  A non-zero, rising value is an operator-actionable
    /// signal that the chain has stalled and the failing block must be
    /// investigated (#669); without it the warn-and-return handler is
    /// indistinguishable from a network silence.
    pub block_apply_failures: AtomicU64,
    /// Times the LedgerSeq could not reconstruct the ledger tip before a block
    /// apply and was re-anchored on the live ledger. Every increment is an
    /// unmarked advance of the ledger that missed `reanchor_ledger_seq`: a
    /// bug to find (the counterpart of Haskell's `CriticalInvariantViolation`).
    pub ledger_seq_unusable_reanchors: AtomicU64,
    /// Cumulative number of fetched blocks that were stored in the ChainDB but
    /// SKIPPED at ledger apply because they did not connect to the ledger tip
    /// (`prev_hash != ledger.tip`).  Out-of-order pipelined blocks bump this
    /// transiently during healthy catch-up; a sustained rise while the applied
    /// tip is frozen AND the ledger tip is ahead of the ChainDB tip is the
    /// fingerprint of the #768 stranded-snapshot wedge (the apply-stall watchdog
    /// keys on it).
    pub fetched_blocks_not_connecting: AtomicU64,
    pub peers_connected: AtomicU64,
    pub peers_outbound: AtomicU64,
    pub peers_inbound: AtomicU64,
    pub peers_duplex: AtomicU64,
    pub peers_cold: AtomicU64,
    pub peers_warm: AtomicU64,
    pub peers_hot: AtomicU64,
    // Connection manager counters (Haskell ConnectionManagerCounters compat)
    pub conn_full_duplex: AtomicU64,
    pub conn_duplex: AtomicU64,
    pub conn_unidirectional: AtomicU64,
    pub conn_inbound: AtomicU64,
    pub conn_outbound: AtomicU64,
    pub conn_terminating: AtomicU64,
    pub sync_progress_pct: AtomicU64,
    /// Maximum tip slot ADVERTISED by any peer: the `Tip` field of its
    /// ChainSync `MsgIntersectFound` / `MsgIntersectNotFound` /
    /// `MsgRollForward` / `MsgRollBackward`.  Monotonic via `fetch_max`.
    ///
    /// UNTRUSTED, display only (the `dugite_max_peer_tip_slot` gauge, logs,
    /// and the forecast-park timeout magnitude). The field is whatever the
    /// server put there, no header backs it, and the maximum never decreases,
    /// so one peer on another fork, or one dishonest peer, sets it for the
    /// life of the process. Nothing that decides forging, chain selection,
    /// validation or durability may read it: the "at tip" judgements use the
    /// node's own tip against the wall clock (`node::own_tip_is_current`).
    pub max_peer_tip_slot: AtomicU64,
    pub slot_number: AtomicU64,
    pub block_number: AtomicU64,
    pub epoch_number: AtomicU64,
    /// Currently-active protocol major version (drives the era label in
    /// dugite-monitor: 1=Byron, 2=Shelley, 3=Allegra, 4=Mary, 5/6=Alonzo,
    /// 7/8=Babbage, 9+=Conway).
    pub protocol_version_major: AtomicU64,
    /// Current ledger era as the hard-fork-combinator era index (0=Byron,
    /// 1=Shelley, 2=Allegra, 3=Mary, 4=Alonzo, 5=Babbage, 6=Conway,
    /// 7=Dijkstra).  This is the AUTHORITATIVE era signal: it comes from the
    /// applied block's era tag, NOT from `protocol_version_major`.  During
    /// Byron the Shelley-shaped ledger `protocol_params.protocol_version_major`
    /// reads the Shelley-genesis value (2), so deriving the era from it
    /// mislabels Byron blocks as "Shelley" — the HFC era index is the source of
    /// truth (matches Haskell's `OneEraBlock`/telescope tag position).
    pub era: AtomicU64,
    /// Currently-active protocol minor version (paired with major; bumped
    /// on intra-era parameter changes).
    pub protocol_version_minor: AtomicU64,
    pub utxo_count: AtomicU64,
    pub mempool_tx_count: AtomicU64,
    pub mempool_tx_max: AtomicU64,
    pub mempool_bytes: AtomicU64,
    /// Per-peer ChainSync `MsgRollBackward` protocol messages received (the
    /// first, intersection-establishing rollback of each session excluded).
    /// This is routine protocol chatter — a peer resyncing its candidate
    /// fragment to a new intersection point — and fires ~15-20 times per
    /// peer resync even when the node's own chain never changes. It is
    /// **not** a count of ledger-level reorgs; see `ledger_reorg_total` for
    /// that (#1098).
    pub chainsync_rollback_messages: AtomicU64,
    /// ChainSync sessions that ended without a failure, by `ChainSyncClientResult`.
    chainsync_sessions_ended: [AtomicU64; ChainSyncClientResult::ALL.len()],
    /// ChainSync headers that were followed, and their blocks fetched, by what the full
    /// header check had found of them.
    chainsync_headers_followed: [AtomicU64; Finding::ALL.len()],
    /// ChainSync headers that ended their session, by what was wrong with them.
    chainsync_headers_refused: [AtomicU64; Reason::ALL.len()],
    /// Actual ledger-level chain-switch (reorg) events: every call to
    /// `Node::handle_ledger_rollback`, which is reached ONLY from a
    /// VolatileDB `TriggeredFork` chain switch or from `abandon_failed_fork`
    /// reverting a failed fork replay — never from a peer's ChainSync
    /// `MsgRollBackward` (see that function's doc comment). This is the
    /// signal an operator should watch for real reorg activity (#1098).
    pub ledger_reorg_total: AtomicU64,
    pub blocks_forged: AtomicU64,
    pub delegation_count: AtomicU64,
    pub treasury_lovelace: AtomicU64,
    pub reserves_lovelace: AtomicU64,
    /// Total currently-registered DReps (matches `cardano-cli conway query drep-state`
    /// length, i.e. the size of the `vsDReps` map).  Includes DReps whose activity
    /// window has expired — they remain registered until explicitly deregistered.
    pub drep_count: AtomicU64,
    /// Subset of `drep_count` still within their activity window (`active` flag is
    /// true).  Only active DReps contribute voting power during ratification.
    pub drep_active: AtomicU64,
    /// Monotonic counter of all `RegDRep` certificates ever observed.
    pub drep_registrations_total: AtomicU64,
    /// Number of stake credentials currently delegated to a DRep (any variant,
    /// including `AlwaysAbstain` / `AlwaysNoConfidence`).
    pub vote_delegation_count: AtomicU64,
    /// Active governance proposals (size of `proposals` BTreeMap).
    pub proposal_count: AtomicU64,
    pub pool_count: AtomicU64,
    /// Committee hot-key authorizations (cold → hot).  A hot-authorized cold key
    /// is considered an "active" constitutional committee member in Haskell.
    pub committee_hot_count: AtomicU64,
    /// Total committee members with a known expiration epoch (includes both
    /// hot-authorized and not-yet-authorized cold keys).
    pub committee_total_count: AtomicU64,
    /// Committee members that have resigned (still in `committee_resigned` map
    /// until the next UpdateCommittee action).
    pub committee_resigned_count: AtomicU64,
    /// 1 when the committee is in a no-confidence state (dissolved by a
    /// ratified `NoConfidence` action), 0 otherwise.
    pub committee_no_confidence: AtomicU64,
    /// Committee quorum threshold as basis points (0–10000).  0 when unset.
    pub committee_threshold_bps: AtomicU64,
    /// Cumulative dormant-epoch counter since Conway genesis.  A dormant epoch
    /// is one where the `proposals` map was empty at the epoch boundary.
    /// Inflated values directly reduce every future `drep_expiry` computed at
    /// registration/vote time, so this is useful as a divergence signal.
    pub gov_dormant_epochs: AtomicU64,
    /// 1 when a constitution is set in the governance state, 0 otherwise.
    pub constitution_present: AtomicU64,
    // Conway governance protocol parameters (surfaced from ProtocolParameters).
    pub pparam_drep_deposit_lovelace: AtomicU64,
    pub pparam_drep_activity_epochs: AtomicU64,
    pub pparam_gov_action_deposit_lovelace: AtomicU64,
    pub pparam_gov_action_lifetime_epochs: AtomicU64,
    pub pparam_committee_min_size: AtomicU64,
    pub pparam_committee_max_term_length: AtomicU64,
    pub disk_total_bytes: AtomicU64,
    pub disk_used_bytes: AtomicU64,
    pub disk_available_bytes: AtomicU64,
    // Sync-path Praos header validation (cardano-node updateChainDepState parity).
    /// Shelley+ peer blocks whose full header crypto (VRF proof + leader
    /// threshold + KES + opcert) was verified before entering VolatileDB.
    pub header_full_validations_total: AtomicU64,
    /// Shelley+ peer blocks REJECTED because full header validation failed.
    /// Non-zero during honest sync indicates either an adversarial peer or a
    /// dugite crypto-validation bug — investigate immediately.
    pub header_validation_failures_total: AtomicU64,
    /// ChainSync headers handed to the full header check.
    pub header_check_received_total: AtomicU64,
    /// ChainSync headers the full header check accepts.
    pub header_check_accepted_total: AtomicU64,
    /// ChainSync headers the full header check refused.
    pub header_check_refused_total: AtomicU64,
    /// ChainSync headers the full header check accepts again, most from another peer.
    pub header_check_repeated_total: AtomicU64,
    /// ChainSync headers that do not follow the header sent before them; the full header check does not judge them.
    pub header_check_out_of_place_total: AtomicU64,
    /// ChainSync headers not judged: the header state before them is not known.
    pub header_check_unmeasured_no_state_total: AtomicU64,
    /// ChainSync headers not judged: they would have to wait for our own chain.
    pub header_check_unmeasured_wait_total: AtomicU64,
    /// ChainSync headers not judged: their check did not come to an end, and ended the session.
    pub header_check_unmeasured_unfinished_total: AtomicU64,
    /// ChainSync headers not judged: Byron headers on Byron slots.
    pub header_check_unmeasured_byron_total: AtomicU64,
    /// ChainSync headers whose signatures were not judged: Shelley to Alonzo.
    pub header_check_unmeasured_older_era_total: AtomicU64,
    /// Headers on which the full header check and the ledger agree.
    pub header_check_confirmed_total: AtomicU64,
    /// Headers the full header check refused although the ledger applied their block; must stay 0.
    pub header_check_false_refusals_total: AtomicU64,
    /// Headers the full header check accepts although the ledger refuses them; must stay 0.
    pub header_check_missed_total: AtomicU64,
    /// Headers whose result was forgotten before the ledger got to their block.
    pub header_check_unconfirmed_total: AtomicU64,
    /// Header states of peer chains compared with the ledger state for the same block.
    pub header_check_states_compared_total: AtomicU64,
    /// Header states of peer chains not compared: the ledger was more than k blocks past them.
    pub header_check_states_skipped_total: AtomicU64,
    /// Header states of peer chains that differ from the ledger state for the same block; must stay 0.
    pub header_check_state_mismatches_total: AtomicU64,
    /// How often the header states of our own last k blocks were lost; must stay 0.
    pub header_history_lost_total: AtomicU64,
    /// ChainSync sessions ended because our own chain did not move while a header
    /// waited for it. The peer is not at fault.
    pub chainsync_own_chain_stalled_total: AtomicU64,
    /// States built for local clients (LocalStateQuery); see `node::local_state`.
    pub query_state_builds_total: AtomicU64,
    /// From the moment such a build had the ledger's lock to the finished state.
    pub query_state_build: LastAndMax,
    /// The part of it under the ledger's lock, for which a block has to wait.
    pub query_state_locked: LastAndMax,
    // Block production metrics
    pub leader_checks_total: AtomicU64,
    pub leader_checks_not_elected: AtomicU64,
    /// From the beginning of a slot to its leadership check.
    pub forge_check_delay_ms: Histogram,
    pub forge_check_delay: LastAndMax,
    /// Slots between two leadership checks that had none, though one was due, and slots given up
    /// because the ledger was not on the tip of the selected chain.
    pub forge_slots_missed_total: AtomicU64,
    pub forge_failures: AtomicU64,
    /// Blocks of our own that our own header or ledger rules refused
    /// (`TraceForgedInvalidBlock`): a defect of this node, or of its keys.
    pub forged_blocks_refused: AtomicU64,
    /// The KES periods of the forging key. Empty on a node that forges nothing.
    pub kes: KesGauges,
    pub blocks_announced: AtomicU64,
    /// Forged blocks that lost a race to incoming blocks and were NOT adopted
    /// as the selected-chain tip. These blocks are stored as fork blocks in
    /// VolatileDB but the ledger apply + announcement were skipped to keep
    /// the forge path correct. A persistently non-zero value here indicates
    /// forge scheduling lag or adversarial slot battles.
    pub forge_race_lost: AtomicU64,
    /// Forged blocks that were stored and not adopted although they are longer
    /// than the selected chain: the Limit on Eagerness (Genesis mode, while
    /// syncing) held them back. No block won against them.
    pub forge_deferred: AtomicU64,
    /// Forge broadcasts where the broadcast channel had zero subscribers
    /// at send time (no N2N peer connected). The forged block is stored
    /// locally but WILL be orphaned — every non-zero tick here is a
    /// propagation failure.
    pub forge_announce_no_subscribers: AtomicU64,
    // Protocol error metrics.
    //
    // `n2n_connections_total` is bumped in the N2N TCP accept loop in
    // `node/mod.rs` on each accepted inbound connection (before the handshake
    // task is spawned).  `n2c_connections_total` is bumped in the N2C Unix
    // socket accept loop likewise.  Both counters are safe to surface in
    // user-facing dashboards.
    pub n2n_connections_total: AtomicU64,
    /// Closed before the handshake by a limit per address.
    pub n2n_connections_refused_total: AtomicU64,
    pub n2c_connections_total: AtomicU64,
    pub n2n_connections_active: AtomicU64,
    /// `ConnectionLifecycleManager::inbound_tally`.
    pub n2n_inbound_places: AtomicU64,
    pub n2n_inbound_places_by_address: AtomicU64,
    pub n2n_inbound_open: AtomicU64,
    pub n2c_connections_active: AtomicU64,
    // N2C LocalTxSubmission counters (from dugite-cli submit-tx)
    pub n2c_txs_submitted: AtomicU64,
    pub n2c_txs_accepted: AtomicU64,
    pub n2c_txs_rejected: AtomicU64,
    /// Per-protocol-error-type counts (label → count).
    protocol_errors: std::sync::Mutex<HashMap<String, u64>>,
    /// Peer handshake RTT histogram (milliseconds) — cumulative, for Prometheus.
    pub peer_handshake_rtt_ms: Histogram,
    /// Block fetch latency histogram (milliseconds **per range request**, NOT
    /// per block). One `MsgRequestRange` streams a whole batch (up to
    /// `MAX_BLOCKS_PER_FETCH` blocks / an ~8 MiB byte-budget) on a single
    /// round-trip, so this observes the per-range wall time. (Previously
    /// mislabeled `dugite_peer_block_fetch_ms` "per block", which read ~450×
    /// low on dashboards.)
    pub peer_block_fetch_range_ms: Histogram,
    /// Total bytes received over BlockFetch (counter). Sum of per-range
    /// delivered bytes; divide by scrape interval for live rx bytes/sec. The
    /// dominant bulk-sync traffic — use to see whether the link is saturated.
    pub blockfetch_rx_bytes_total: AtomicU64,
    /// Number of peers currently streaming blocks (gauge). Reads ~1 under the
    /// single-`active_fetcher` design (`bfcMaxConcurrencyBulkSync=1`); rises to
    /// the real fetch concurrency once multi-peer parallel fetch is active —
    /// the headline signal for whether the single-fetcher gate is lifted.
    pub blockfetch_active_peers: AtomicU64,
    /// Cumulative microseconds the single fetch slot was HELD by some worker
    /// (counter). Fetcher utilization = rate(busy_us)/1e6; (1 - utilization) is
    /// the fraction of wall-time NO peer is fetching (idle-wait). The headline
    /// "are we fetching as fast as the network allows" signal: ~1.0 = network/
    /// peer-bound, well below 1.0 = idle-blocked (header-supply or backpressure).
    pub blockfetch_busy_us_total: AtomicU64,
    /// Cumulative microseconds a fetch worker received nothing, because the
    /// `fetched_blocks` channel had no room (counter) — i.e. the apply consumer could not keep up and
    /// backpressured the fetcher (slot held but no bytes downloaded). A nonzero
    /// rate means idle is apply-bound, NOT network-bound (#767 cascade class).
    pub blockfetch_send_blocked_us_total: AtomicU64,
    /// Cumulative count of fetch ticks where the slot was claimable but there
    /// were NO pending headers ahead to fetch (counter). A rising rate means the
    /// fetcher has drained the header supply and is waiting on ChainSync — the
    /// idle is header-supply-bound (ChainSync/forecast-paced), not the network.
    pub blockfetch_idle_no_headers_total: AtomicU64,
    /// Current average RTT across connected peers (milliseconds, gauge).
    /// Updated on each KeepAlive pong from the PeerManager's EWMA values.
    pub peer_rtt_avg_ms: AtomicU64,
    /// Current minimum RTT across connected peers (milliseconds, gauge).
    pub peer_rtt_min_ms: AtomicU64,
    /// Current maximum RTT across connected peers (milliseconds, gauge).
    pub peer_rtt_max_ms: AtomicU64,
    /// Number of currently-connected peers with EWMA RTT in [0, 50) ms.
    /// Gauge — refreshed on every KeepAlive pong.
    pub peer_rtt_band_0_50: AtomicU64,
    /// Number of currently-connected peers with EWMA RTT in [50, 100) ms.
    pub peer_rtt_band_50_100: AtomicU64,
    /// Number of currently-connected peers with EWMA RTT in [100, 200) ms.
    pub peer_rtt_band_100_200: AtomicU64,
    /// Number of currently-connected peers with EWMA RTT >= 200 ms.
    pub peer_rtt_band_200_plus: AtomicU64,
    /// Total number of currently-connected peers contributing to RTT bands
    /// (i.e. warm/hot peers with at least one keepalive measurement).
    pub peer_rtt_samples: AtomicU64,
    /// Node uptime in seconds
    startup_instant: std::time::Instant,
    /// Per-validation-error-type rejection counts (label → count).
    validation_errors: std::sync::Mutex<HashMap<String, u64>>,
    /// Epoch milliseconds when the last block was received (0 = never)
    pub last_block_received_at: AtomicU64,
    /// Unix milliseconds of the last piece of startup work, for `/live` only.
    pub last_progress_at: AtomicU64,
    /// Duration of last ledger replay in seconds (stored as f64 bits)
    pub replay_duration_secs: AtomicU64,
    /// Tip age in seconds (wall_clock - slot_to_time(tip_slot))
    pub tip_age_secs: AtomicU64,
    /// POSIX time of the tip slot in milliseconds (for dynamic tip_age computation).
    pub tip_slot_time_ms: AtomicU64,
    /// Seconds since last RollForward event
    pub chainsync_idle_secs: AtomicU64,
    /// CPU tracker for process CPU utilization measurement.
    cpu_tracker: std::sync::Mutex<CpuTracker>,
    /// Peak resident memory observed since node start, in bytes.
    /// Exposed as `dugite_mem_peak_bytes` Prometheus gauge.
    peak_mem_bytes: AtomicU64,
    /// Network magic number (764824073=mainnet, 2=preview, 1=preprod).
    pub network_magic: AtomicU64,
    /// Slots per epoch for the CURRENT epoch (era-aware). Exposed as
    /// `dugite_epoch_length` so downstream tools (dugite-monitor, dashboards)
    /// can compute epoch progress and ETA without hard-coding network defaults.
    ///
    /// Refreshed every block from the HFC era history (`set_epoch_progress`),
    /// so it correctly reports the Byron length (e.g. 21600) during Byron and
    /// the Shelley length (e.g. 432000) afterwards — rather than a single
    /// fixed value.  A fixed Shelley length made dugite-monitor's progress bar
    /// roll the epoch number at ~5 % during Byron.
    pub epoch_length_slots: AtomicU64,
    /// Offset of the current slot within the current epoch (era-aware), exposed
    /// as `dugite_slot_in_epoch`.  Computed by the node via the HFC era history
    /// so clients never have to re-derive the era boundaries (a plain
    /// `slot % epoch_length` is wrong: Shelley epochs do not start at slot 0).
    pub slot_in_epoch: AtomicU64,
    /// Active consensus mode, exposed as `dugite_consensus_mode`
    /// (0 = Praos, 1 = Ouroboros Genesis).  Set once at startup so dugite-monitor
    /// can show whether the node is running with Genesis (LoE/GDD) protection.
    pub consensus_mode_genesis: AtomicU64,
    /// Cumulative count of deferred Phase-2 (cross-block Plutus) window flushes
    /// (`dugite_deferred_phase2_flushes_total`). Only moves when the experimental
    /// `DUGITE_DEFER_PHASE2_WINDOW` deferral is enabled; a non-zero, rising value
    /// confirms the deferral path actually engaged during catch-up (vs staying
    /// inert), so a soak can tell it exercised the pooled-flush code.
    pub deferred_phase2_flushes: AtomicU64,
    /// Cumulative count of blocks confirmed through the deferred Phase-2 pooled
    /// flush (`dugite_deferred_phase2_blocks_total`). Paired with the flush
    /// counter to show the window fill size over the run.
    pub deferred_phase2_blocks: AtomicU64,
    /// Genesis State Machine state: 0=PreSyncing, 1=Syncing, 2=CaughtUp.
    /// `dugite_gsm_state`.
    pub gsm_state: AtomicU64,
    /// LoE tip slot published to chain selection. `dugite_loe_tip_slot`.
    pub loe_tip_slot: AtomicU64,
    /// Cumulative GDD density disconnects. `dugite_gdd_disconnects_total`.
    pub gdd_disconnects_total: AtomicU64,
    /// CSJ role counts. `dugite_csj_dynamos` / `_objectors` / `_jumpers` /
    /// `_disengaged`.
    pub csj_dynamos: AtomicU64,
    pub csj_objectors: AtomicU64,
    pub csj_jumpers: AtomicU64,
    pub csj_disengaged: AtomicU64,
    /// Slot duration in milliseconds from the active Shelley genesis. Exposed
    /// as `dugite_slot_length_ms`. With this and `epoch_length_slots` clients
    /// can derive total epoch wall-clock time and remaining time precisely.
    pub slot_length_ms: AtomicU64,
    /// `activeSlotsCoeff` × 1000 from the active Shelley genesis (Praos f).
    /// Exposed as `dugite_active_slots_coeff_x1000` (rational scaled to an
    /// integer for the Prometheus encoder). 200 means f=0.20.
    pub active_slots_coeff_x1000: AtomicU64,
    /// Liveness threshold in seconds — `/live` returns 503 when no block has
    /// been applied within this window (and the node is not freshly started).
    /// Default 600s (10 minutes). 0 disables the threshold (always 200).
    pub liveness_threshold_secs: AtomicU64,
    /// 1 when running as a block producer (forge credentials loaded), 0 for relay.
    ///
    /// Exposed as `dugite_is_block_producer` gauge so the TUI can show the
    /// correct role label without inspecting CLI arguments directly.
    pub is_block_producer: AtomicU64,
    /// Hex-encoded pool ID (28-byte Blake2b-224 of the cold verification key).
    ///
    /// Empty string when running as a relay.  Emitted as a Prometheus info metric
    /// with a `pool_id` label so operators can identify the producing pool at a
    /// glance in the TUI without opening the logs.
    pool_id_hex: std::sync::Mutex<String>,
    /// Active UTxO storage backend (`"lsm"` or `"in-memory"`). Emitted as the
    /// info metric `dugite_utxo_backend_info{backend="..."}` and set once at
    /// startup so dugite-monitor can show which backend the node is running.
    utxo_backend: std::sync::Mutex<String>,
    /// When true, emit additional `cardano_node_metrics_*` aliases alongside the
    /// native `dugite_*` metrics.  Allows existing cardano-node Grafana dashboards
    /// to work without modification.  Controlled by `--compat-metrics` CLI flag.
    compat_metrics: std::sync::atomic::AtomicBool,
    /// Diffusion mode: 0 = InitiatorAndResponder, 1 = InitiatorOnly.
    /// Set once at startup from the `DiffusionMode` config field.
    pub diffusion_mode: AtomicU64,
    /// 1 when peer sharing mini-protocol is enabled, 0 when disabled.
    /// Set once at startup based on config and block producer status.
    pub peer_sharing_enabled: AtomicU64,
    /// Number of slot-battle forge attempts (i.e. forges where our
    /// wall-clock slot equalled the ledger tip's slot at forge time —
    /// a peer's block for the same slot was applied milliseconds before
    /// our forge ticker fired). Each is a competing block parented at
    /// the tip's parent; chain selection's VRF tiebreaker decides which
    /// of the two ends up on the canonical chain. Mirrors Haskell's
    /// `mkCurrentBlockContext` EQ branch in NodeKernel.hs.
    pub forge_slot_battles_total: AtomicU64,
    /// `dugite_config_reload_total{result="applied"}` — SIGHUP reloads that
    /// updated at least one hot-reloadable field and applied the change live.
    ///
    /// # HELP dugite_config_reload_total Count of SIGHUP-triggered config reloads by result
    pub config_reload_applied: AtomicU64,
    /// `dugite_config_reload_total{result="ignored"}` — SIGHUP reloads where
    /// every changed field requires a restart; the live config was not altered.
    pub config_reload_ignored: AtomicU64,
    /// `dugite_config_reload_total{result="rejected"}` — SIGHUP reloads where
    /// the config file failed to parse; the live config was not altered.
    pub config_reload_rejected: AtomicU64,

    // ── Peer governor target gauges (hot-reloadable via SIGHUP) ────────────
    //
    // Exposed as `dugite_peer_governor_target{name="..."}` so the integration
    // test and Prometheus alerts can observe that SIGHUP target changes took
    // effect within 10 seconds.
    /// Target number of active (hot) peers (`TargetNumberOfActivePeers`).
    pub peer_governor_target_active: AtomicU64,
    /// Target number of established (warm) peers (`TargetNumberOfEstablishedPeers`).
    pub peer_governor_target_established: AtomicU64,
    /// Maximum number of known (cold) peers (`TargetNumberOfKnownPeers`).
    pub peer_governor_target_known: AtomicU64,
    /// Target number of root peers (`TargetNumberOfRootPeers`).
    pub peer_governor_target_root: AtomicU64,
    /// Target number of active big-ledger peers.
    pub peer_governor_target_active_big: AtomicU64,
    /// Target number of established big-ledger peers.
    pub peer_governor_target_established_big: AtomicU64,
    /// Maximum number of known big-ledger peers.
    pub peer_governor_target_known_big: AtomicU64,
    // ── Block-apply mode counters (issue #698) ───────────────────────────
    /// Blocks applied in `ApplyOnly` (reapply / catch-up) mode.
    ///
    /// Mirrors Haskell's `reupdateChainDepState` path — historical blocks
    /// from the immutable chain skip script re-evaluation and header crypto
    /// since they are already validated by hash-chain connectivity.  A
    /// monotonically rising value during initial sync is expected.  A
    /// non-zero value while at-tip indicates catch-up after a restart.
    pub apply_mode_reapply_total: AtomicU64,
    /// Blocks applied in `ValidateAll` (full validation) mode.
    ///
    /// Mirrors Haskell's `updateChainDepState` path — live-tip blocks and
    /// forged blocks undergo full Phase-1 + Phase-2 script evaluation.
    /// Should be zero during bulk catch-up and rise at ~1 block/20 s once
    /// synced.  Exposed as `dugite_apply_mode_validate_all_total`.
    pub apply_mode_validate_all_total: AtomicU64,

    // ── Snapshot worker metrics (issue #695) ────────────────────────────
    /// Total snapshot requests enqueued to the background worker. Bumps
    /// once per successful `try_send` from `Node::try_snapshot_async`.
    pub snapshot_enqueued_total: AtomicU64,
    /// Total snapshot requests skipped because the worker was still
    /// processing a prior request. A persistently rising value means the
    /// disk cannot keep up with the snapshot cadence — the apply path
    /// never blocks but on-disk durability falls behind.
    pub snapshot_skipped_busy_total: AtomicU64,
    /// Total snapshot writes that returned an error or panicked inside
    /// the worker. Each one leaves the prior on-disk snapshot intact via
    /// the `.tmp` + atomic-rename pattern.
    pub snapshot_failed_total: AtomicU64,
    /// Total LSM (UTxO store) flush failures observed during Phase A.
    /// Surfaces a stale-UTxO-vs-fresh-ledger inconsistency window of one
    /// save cycle.
    pub utxo_flush_failed_total: AtomicU64,
    /// Times the UTxO RPC server, or its feed of new blocks, stopped while the
    /// node ran on.
    pub rpc_server_failed_total: AtomicU64,
    /// 1 when the background snapshot worker task is running, 0 when it
    /// has exited. Operator gauge — a drop to 0 outside of shutdown
    /// means snapshots have stopped firing entirely.
    pub snapshot_worker_alive: AtomicU64,
}

/// Plain-data view of the governance-related ledger state and Conway
/// protocol parameters, passed to [`NodeMetrics::set_governance_snapshot`].
///
/// Kept as a primitive struct so `metrics.rs` stays free of `dugite-ledger`
/// type dependencies — the caller is responsible for flattening
/// `LedgerState` into these fields.
#[derive(Debug, Clone, Copy, Default)]
pub struct GovernanceSnapshot {
    pub delegation_count: u64,
    pub treasury_lovelace: u64,
    pub reserves_lovelace: u64,
    pub pool_count: u64,
    pub drep_total: u64,
    pub drep_active: u64,
    pub drep_registrations_total: u64,
    pub vote_delegation_count: u64,
    pub proposal_count: u64,
    pub committee_hot_count: u64,
    pub committee_total_count: u64,
    pub committee_resigned_count: u64,
    pub committee_no_confidence: bool,
    pub committee_threshold_bps: u64,
    pub gov_dormant_epochs: u64,
    pub constitution_present: bool,
    pub pparam_drep_deposit_lovelace: u64,
    pub pparam_drep_activity_epochs: u64,
    pub pparam_gov_action_deposit_lovelace: u64,
    pub pparam_gov_action_lifetime_epochs: u64,
    pub pparam_committee_min_size: u64,
    pub pparam_committee_max_term_length: u64,
}

impl NodeMetrics {
    pub fn new() -> Self {
        NodeMetrics {
            blocks_received: AtomicU64::new(0),
            blocks_applied: AtomicU64::new(0),
            transactions_received: AtomicU64::new(0),
            transactions_validated: AtomicU64::new(0),
            transactions_rejected: AtomicU64::new(0),
            block_apply_failures: AtomicU64::new(0),
            ledger_seq_unusable_reanchors: AtomicU64::new(0),
            fetched_blocks_not_connecting: AtomicU64::new(0),
            peers_connected: AtomicU64::new(0),
            peers_outbound: AtomicU64::new(0),
            peers_inbound: AtomicU64::new(0),
            peers_duplex: AtomicU64::new(0),
            peers_cold: AtomicU64::new(0),
            peers_warm: AtomicU64::new(0),
            peers_hot: AtomicU64::new(0),
            conn_full_duplex: AtomicU64::new(0),
            conn_duplex: AtomicU64::new(0),
            conn_unidirectional: AtomicU64::new(0),
            conn_inbound: AtomicU64::new(0),
            conn_outbound: AtomicU64::new(0),
            conn_terminating: AtomicU64::new(0),
            sync_progress_pct: AtomicU64::new(0),
            max_peer_tip_slot: AtomicU64::new(0),
            slot_number: AtomicU64::new(0),
            block_number: AtomicU64::new(0),
            epoch_number: AtomicU64::new(0),
            protocol_version_major: AtomicU64::new(0),
            era: AtomicU64::new(0),
            protocol_version_minor: AtomicU64::new(0),
            utxo_count: AtomicU64::new(0),
            mempool_tx_count: AtomicU64::new(0),
            mempool_tx_max: AtomicU64::new(0),
            mempool_bytes: AtomicU64::new(0),
            chainsync_rollback_messages: AtomicU64::new(0),
            chainsync_sessions_ended: Default::default(),
            chainsync_headers_followed: Default::default(),
            chainsync_headers_refused: Default::default(),
            ledger_reorg_total: AtomicU64::new(0),
            blocks_forged: AtomicU64::new(0),
            delegation_count: AtomicU64::new(0),
            treasury_lovelace: AtomicU64::new(0),
            reserves_lovelace: AtomicU64::new(0),
            drep_count: AtomicU64::new(0),
            drep_active: AtomicU64::new(0),
            drep_registrations_total: AtomicU64::new(0),
            vote_delegation_count: AtomicU64::new(0),
            proposal_count: AtomicU64::new(0),
            pool_count: AtomicU64::new(0),
            committee_hot_count: AtomicU64::new(0),
            committee_total_count: AtomicU64::new(0),
            committee_resigned_count: AtomicU64::new(0),
            committee_no_confidence: AtomicU64::new(0),
            committee_threshold_bps: AtomicU64::new(0),
            gov_dormant_epochs: AtomicU64::new(0),
            constitution_present: AtomicU64::new(0),
            pparam_drep_deposit_lovelace: AtomicU64::new(0),
            pparam_drep_activity_epochs: AtomicU64::new(0),
            pparam_gov_action_deposit_lovelace: AtomicU64::new(0),
            pparam_gov_action_lifetime_epochs: AtomicU64::new(0),
            pparam_committee_min_size: AtomicU64::new(0),
            pparam_committee_max_term_length: AtomicU64::new(0),
            disk_total_bytes: AtomicU64::new(0),
            disk_used_bytes: AtomicU64::new(0),
            disk_available_bytes: AtomicU64::new(0),
            header_full_validations_total: AtomicU64::new(0),
            header_validation_failures_total: AtomicU64::new(0),
            header_check_received_total: AtomicU64::new(0),
            header_check_accepted_total: AtomicU64::new(0),
            header_check_refused_total: AtomicU64::new(0),
            header_check_repeated_total: AtomicU64::new(0),
            header_check_out_of_place_total: AtomicU64::new(0),
            header_check_unmeasured_no_state_total: AtomicU64::new(0),
            header_check_unmeasured_wait_total: AtomicU64::new(0),
            header_check_unmeasured_unfinished_total: AtomicU64::new(0),
            header_check_unmeasured_byron_total: AtomicU64::new(0),
            header_check_unmeasured_older_era_total: AtomicU64::new(0),
            header_check_confirmed_total: AtomicU64::new(0),
            header_check_false_refusals_total: AtomicU64::new(0),
            header_check_missed_total: AtomicU64::new(0),
            header_check_unconfirmed_total: AtomicU64::new(0),
            header_check_states_compared_total: AtomicU64::new(0),
            header_check_states_skipped_total: AtomicU64::new(0),
            header_check_state_mismatches_total: AtomicU64::new(0),
            header_history_lost_total: AtomicU64::new(0),
            chainsync_own_chain_stalled_total: AtomicU64::new(0),
            query_state_builds_total: AtomicU64::new(0),
            query_state_build: LastAndMax::default(),
            query_state_locked: LastAndMax::default(),
            leader_checks_total: AtomicU64::new(0),
            leader_checks_not_elected: AtomicU64::new(0),
            forge_check_delay_ms: Histogram::new(),
            forge_check_delay: LastAndMax::default(),
            forge_slots_missed_total: AtomicU64::new(0),
            forge_failures: AtomicU64::new(0),
            forged_blocks_refused: AtomicU64::new(0),
            kes: KesGauges::default(),
            blocks_announced: AtomicU64::new(0),
            forge_race_lost: AtomicU64::new(0),
            forge_deferred: AtomicU64::new(0),
            forge_announce_no_subscribers: AtomicU64::new(0),
            n2n_connections_total: AtomicU64::new(0),
            n2n_connections_refused_total: AtomicU64::new(0),
            n2c_connections_total: AtomicU64::new(0),
            n2n_connections_active: AtomicU64::new(0),
            n2n_inbound_places: AtomicU64::new(0),
            n2n_inbound_places_by_address: AtomicU64::new(0),
            n2n_inbound_open: AtomicU64::new(0),
            n2c_connections_active: AtomicU64::new(0),
            n2c_txs_submitted: AtomicU64::new(0),
            n2c_txs_accepted: AtomicU64::new(0),
            n2c_txs_rejected: AtomicU64::new(0),
            protocol_errors: std::sync::Mutex::new(HashMap::new()),
            peer_handshake_rtt_ms: Histogram::new(),
            peer_block_fetch_range_ms: Histogram::new(),
            blockfetch_rx_bytes_total: AtomicU64::new(0),
            blockfetch_active_peers: AtomicU64::new(0),
            blockfetch_busy_us_total: AtomicU64::new(0),
            blockfetch_send_blocked_us_total: AtomicU64::new(0),
            blockfetch_idle_no_headers_total: AtomicU64::new(0),
            peer_rtt_avg_ms: AtomicU64::new(0),
            peer_rtt_min_ms: AtomicU64::new(0),
            peer_rtt_max_ms: AtomicU64::new(0),
            peer_rtt_band_0_50: AtomicU64::new(0),
            peer_rtt_band_50_100: AtomicU64::new(0),
            peer_rtt_band_100_200: AtomicU64::new(0),
            peer_rtt_band_200_plus: AtomicU64::new(0),
            peer_rtt_samples: AtomicU64::new(0),
            startup_instant: std::time::Instant::now(),
            validation_errors: std::sync::Mutex::new(HashMap::new()),
            last_block_received_at: AtomicU64::new(0),
            last_progress_at: AtomicU64::new(0),
            replay_duration_secs: AtomicU64::new(0),
            tip_age_secs: AtomicU64::new(0),
            tip_slot_time_ms: AtomicU64::new(0),
            chainsync_idle_secs: AtomicU64::new(0),
            cpu_tracker: std::sync::Mutex::new(CpuTracker::new()),
            peak_mem_bytes: AtomicU64::new(0),
            network_magic: AtomicU64::new(0),
            epoch_length_slots: AtomicU64::new(0),
            slot_in_epoch: AtomicU64::new(0),
            consensus_mode_genesis: AtomicU64::new(0),
            deferred_phase2_flushes: AtomicU64::new(0),
            deferred_phase2_blocks: AtomicU64::new(0),
            gsm_state: AtomicU64::new(0),
            loe_tip_slot: AtomicU64::new(0),
            gdd_disconnects_total: AtomicU64::new(0),
            csj_dynamos: AtomicU64::new(0),
            csj_objectors: AtomicU64::new(0),
            csj_jumpers: AtomicU64::new(0),
            csj_disengaged: AtomicU64::new(0),
            slot_length_ms: AtomicU64::new(0),
            active_slots_coeff_x1000: AtomicU64::new(0),
            liveness_threshold_secs: AtomicU64::new(600),
            is_block_producer: AtomicU64::new(0),
            pool_id_hex: std::sync::Mutex::new(String::new()),
            utxo_backend: std::sync::Mutex::new(String::new()),
            compat_metrics: std::sync::atomic::AtomicBool::new(false),
            diffusion_mode: AtomicU64::new(0),
            peer_sharing_enabled: AtomicU64::new(1),
            forge_slot_battles_total: AtomicU64::new(0),
            config_reload_applied: AtomicU64::new(0),
            config_reload_ignored: AtomicU64::new(0),
            config_reload_rejected: AtomicU64::new(0),
            peer_governor_target_active: AtomicU64::new(0),
            peer_governor_target_established: AtomicU64::new(0),
            peer_governor_target_known: AtomicU64::new(0),
            peer_governor_target_root: AtomicU64::new(0),
            peer_governor_target_active_big: AtomicU64::new(0),
            peer_governor_target_established_big: AtomicU64::new(0),
            peer_governor_target_known_big: AtomicU64::new(0),
            // Block-apply mode counters (#698)
            apply_mode_reapply_total: AtomicU64::new(0),
            apply_mode_validate_all_total: AtomicU64::new(0),
            // Snapshot worker (#695)
            snapshot_enqueued_total: AtomicU64::new(0),
            snapshot_skipped_busy_total: AtomicU64::new(0),
            snapshot_failed_total: AtomicU64::new(0),
            utxo_flush_failed_total: AtomicU64::new(0),
            rpc_server_failed_total: AtomicU64::new(0),
            snapshot_worker_alive: AtomicU64::new(0),
        }
    }

    // ── Block-apply mode counters (issue #698) ──────────────────────────

    /// Increment after each block applied in ApplyOnly (catch-up / reapply) mode.
    pub fn inc_apply_mode_reapply(&self) {
        self.apply_mode_reapply_total
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Increment after each block applied in ValidateAll (full validation) mode.
    pub fn inc_apply_mode_validate_all(&self) {
        self.apply_mode_validate_all_total
            .fetch_add(1, Ordering::Relaxed);
    }

    // ── Snapshot worker counters / gauges (issue #695) ──────────────────

    /// Increment after a successful `try_send` to the snapshot worker.
    pub fn inc_snapshot_enqueued(&self) {
        self.snapshot_enqueued_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Increment when the worker channel was full and the save was
    /// skipped.
    pub fn inc_snapshot_skipped_busy(&self) {
        self.snapshot_skipped_busy_total
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Increment when the worker returned an error or panicked while
    /// writing a snapshot.
    pub fn inc_snapshot_failed(&self) {
        self.snapshot_failed_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_rpc_server_failed(&self) {
        self.rpc_server_failed_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Increment when `save_utxo_snapshot` (LSM memtable flush) fails
    /// inside Phase A.
    pub fn inc_utxo_flush_failed(&self) {
        self.utxo_flush_failed_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Set the worker-alive gauge. Call with `true` when the worker
    /// task starts, `false` when it exits.
    pub fn set_snapshot_worker_alive(&self, alive: bool) {
        self.snapshot_worker_alive
            .store(u64::from(alive), Ordering::Relaxed);
    }

    /// Enable or disable `cardano_node_metrics_*` compatibility aliases.
    ///
    /// When enabled, `to_prometheus()` emits a second set of metric lines using
    /// the naming convention used by cardano-node (Haskell), so existing Grafana
    /// dashboards built for cardano-node continue to work without modification.
    pub fn set_compat_metrics(&self, enabled: bool) {
        self.compat_metrics
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    /// Record a transaction validation error by type.
    pub fn record_validation_error(&self, error_type: &str) {
        if let Ok(mut map) = self.validation_errors.lock() {
            *map.entry(error_type.to_string()).or_insert(0) += 1;
        }
    }

    /// Record a protocol-level error by label (e.g. "n2n_handshake_failed").
    ///
    /// Its only callers are `serve::N2NConnectionMetrics::on_error` and
    /// `N2CConnectionMetrics::on_error` (implementations of
    /// `dugite_network::ConnectionMetrics`), and those two bridge structs
    /// are themselves constructed only in `#[cfg(test)]` (see the comment
    /// on `N2NConnectionMetrics`) — the real N2N/N2C accept loops never
    /// construct a `ConnectionMetrics` implementor at all, so real
    /// protocol-level connection errors are not currently recorded to this
    /// metric. Not "networking rewrite" debt: a genuine wiring gap, tracked
    /// as a #1003 follow-up.
    #[allow(dead_code)]
    pub fn record_protocol_error(&self, label: &str) {
        if let Ok(mut map) = self.protocol_errors.lock() {
            *map.entry(label.to_string()).or_insert(0) += 1;
        }
    }

    /// Record a peer handshake latency observation.
    pub fn record_handshake_rtt(&self, rtt_ms: f64) {
        self.peer_handshake_rtt_ms.observe(rtt_ms);
    }

    /// Record a per-**range** fetch latency observation (wall time to stream
    /// one `MsgRequestRange` batch).
    pub fn record_block_fetch_range_latency(&self, ms_per_range: f64) {
        self.peer_block_fetch_range_ms.observe(ms_per_range);
    }

    /// Add `n` to the cumulative BlockFetch received-bytes counter.
    pub fn inc_blockfetch_rx_bytes(&self, n: u64) {
        self.blockfetch_rx_bytes_total
            .fetch_add(n, Ordering::Relaxed);
    }

    /// One leadership check begins, `delay` after its slot, and `missed` slots before it had
    /// none; see `node::forge_clock::CheckTimes`.
    pub fn record_leadership_check(&self, delay: Option<Duration>, missed: u64) {
        self.forge_slots_missed_total
            .fetch_add(missed, Ordering::Relaxed);
        if let Some(delay) = delay {
            self.forge_check_delay_ms
                .observe(delay.as_secs_f64() * 1_000.0);
            self.forge_check_delay.record(delay);
        }
    }

    /// Add `us` microseconds the fetch slot was held (busy). See
    /// [`Self::blockfetch_busy_us_total`].
    pub fn inc_blockfetch_busy_us(&self, us: u64) {
        self.blockfetch_busy_us_total
            .fetch_add(us, Ordering::Relaxed);
    }

    /// Add `us` microseconds blocked on the `fetched_blocks` channel send
    /// (apply backpressure). See [`Self::blockfetch_send_blocked_us_total`].
    pub fn inc_blockfetch_send_blocked_us(&self, us: u64) {
        self.blockfetch_send_blocked_us_total
            .fetch_add(us, Ordering::Relaxed);
    }

    /// Record one fetch tick that found the slot claimable but no headers ahead
    /// to fetch (header-supply-bound idle). See
    /// [`Self::blockfetch_idle_no_headers_total`].
    pub fn inc_blockfetch_idle_no_headers(&self) {
        self.blockfetch_idle_no_headers_total
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Mark a peer as having begun streaming blocks (gauge +1).
    pub fn inc_blockfetch_active_peers(&self) {
        self.blockfetch_active_peers.fetch_add(1, Ordering::Relaxed);
    }

    /// Mark a peer as having stopped streaming blocks (gauge -1, saturating).
    pub fn dec_blockfetch_active_peers(&self) {
        // Saturating decrement: never wrap below zero if inc/dec ever skew.
        let _ =
            self.blockfetch_active_peers
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                    Some(v.saturating_sub(1))
                });
    }

    /// Update the current peer RTT gauges from PeerManager EWMA values.
    ///
    /// `latencies` must be the set of EWMA latency values (ms) for all
    /// currently-connected peers (warm or hot) that have at least one
    /// keepalive measurement. The Haskell node aggregates an analogous
    /// `Map peer PeerGSV` by snapshot on each metric read; we refresh
    /// these gauges on every KeepAlive pong.
    ///
    /// All gauges (min/avg/max + per-band counts + sample total) are
    /// recomputed from scratch — when a peer disconnects its entry is
    /// dropped from `connected_peer_latencies()` and its contribution
    /// to the bands disappears on the next refresh.
    pub fn update_peer_rtt_gauges(&self, latencies: &[f64]) {
        let mut band_0_50: u64 = 0;
        let mut band_50_100: u64 = 0;
        let mut band_100_200: u64 = 0;
        let mut band_200_plus: u64 = 0;
        for &ms in latencies {
            if ms < 50.0 {
                band_0_50 += 1;
            } else if ms < 100.0 {
                band_50_100 += 1;
            } else if ms < 200.0 {
                band_100_200 += 1;
            } else {
                band_200_plus += 1;
            }
        }
        self.peer_rtt_band_0_50.store(band_0_50, Ordering::Relaxed);
        self.peer_rtt_band_50_100
            .store(band_50_100, Ordering::Relaxed);
        self.peer_rtt_band_100_200
            .store(band_100_200, Ordering::Relaxed);
        self.peer_rtt_band_200_plus
            .store(band_200_plus, Ordering::Relaxed);
        self.peer_rtt_samples
            .store(latencies.len() as u64, Ordering::Relaxed);

        if latencies.is_empty() {
            self.peer_rtt_avg_ms.store(0, Ordering::Relaxed);
            self.peer_rtt_min_ms.store(0, Ordering::Relaxed);
            self.peer_rtt_max_ms.store(0, Ordering::Relaxed);
            return;
        }
        let sum: f64 = latencies.iter().sum();
        let avg = sum / latencies.len() as f64;
        let min = latencies.iter().cloned().fold(f64::INFINITY, f64::min);
        let max = latencies.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        self.peer_rtt_avg_ms
            .store(f64::to_bits(avg), Ordering::Relaxed);
        self.peer_rtt_min_ms
            .store(f64::to_bits(min), Ordering::Relaxed);
        self.peer_rtt_max_ms
            .store(f64::to_bits(max), Ordering::Relaxed);
    }

    /// Update the peer governor target gauges from a live `RuntimeConfig`.
    ///
    /// Called both at node startup (to initialise the gauges) and on every
    /// SIGHUP reload so Prometheus reflects the new targets immediately.
    #[allow(clippy::too_many_arguments)]
    pub fn set_peer_governor_targets(
        &self,
        active: usize,
        established: usize,
        known: usize,
        root: usize,
        active_big: usize,
        established_big: usize,
        known_big: usize,
    ) {
        self.peer_governor_target_active
            .store(active as u64, Ordering::Relaxed);
        self.peer_governor_target_established
            .store(established as u64, Ordering::Relaxed);
        self.peer_governor_target_known
            .store(known as u64, Ordering::Relaxed);
        self.peer_governor_target_root
            .store(root as u64, Ordering::Relaxed);
        self.peer_governor_target_active_big
            .store(active_big as u64, Ordering::Relaxed);
        self.peer_governor_target_established_big
            .store(established_big as u64, Ordering::Relaxed);
        self.peer_governor_target_known_big
            .store(known_big as u64, Ordering::Relaxed);
    }

    #[allow(dead_code)] // orphaned when the unwired `process_forward_blocks` was deleted
    pub fn add_blocks_applied(&self, count: u64) {
        self.blocks_applied.fetch_add(count, Ordering::Relaxed);
    }

    pub fn set_slot(&self, slot: u64) {
        self.slot_number.store(slot, Ordering::Relaxed);
    }

    pub fn set_block_number(&self, block_no: u64) {
        self.block_number.store(block_no, Ordering::Relaxed);
    }

    pub fn set_epoch(&self, epoch: u64) {
        self.epoch_number.store(epoch, Ordering::Relaxed);
    }

    /// Record the active protocol version. dugite-monitor maps the major
    /// component to an era label, so this must be refreshed wherever
    /// `set_epoch` is called and after every era transition.
    pub fn set_protocol_version(&self, major: u64, minor: u64) {
        self.protocol_version_major.store(major, Ordering::Relaxed);
        self.protocol_version_minor.store(minor, Ordering::Relaxed);
    }

    /// Record the current ledger era from the applied block's HFC era index
    /// (`Era::to_era_index`). Authoritative era signal — see the `era` field.
    pub fn set_era(&self, era_index: u64) {
        self.era.store(era_index, Ordering::Relaxed);
    }

    pub fn set_sync_progress(&self, pct: f64) {
        self.sync_progress_pct
            .store((pct * 100.0) as u64, Ordering::Relaxed);
    }

    /// Record a peer-advertised tip slot.  Monotonic: only grows.
    /// Called from ChainSync with the `tip_slot` field of each intersection
    /// reply, `MsgRollForward` and `MsgRollBackward` (the peer's claimed tip,
    /// independent of how far we've fetched from it). Untrusted: see
    /// [`Self::max_peer_tip_slot`].
    pub fn record_advertised_peer_tip(&self, tip_slot: u64) {
        self.max_peer_tip_slot
            .fetch_max(tip_slot, Ordering::Relaxed);
    }

    /// The highest tip slot any peer has advertised. UNTRUSTED and
    /// never-decreasing (see [`Self::max_peer_tip_slot`]): for display and
    /// diagnostics only, never for a forging, consensus or durability decision.
    pub fn max_advertised_peer_tip_untrusted(&self) -> u64 {
        self.max_peer_tip_slot.load(Ordering::Relaxed)
    }

    pub fn set_utxo_count(&self, count: u64) {
        self.utxo_count.store(count, Ordering::Relaxed);
    }

    pub fn set_mempool_count(&self, count: u64) {
        self.mempool_tx_count.store(count, Ordering::Relaxed);
    }

    pub fn set_mempool_max(&self, max: u64) {
        self.mempool_tx_max.store(max, Ordering::Relaxed);
    }

    pub fn set_disk_available_bytes(&self, bytes: u64) {
        self.disk_available_bytes.store(bytes, Ordering::Relaxed);
    }

    pub fn set_disk_total_bytes(&self, bytes: u64) {
        self.disk_total_bytes.store(bytes, Ordering::Relaxed);
    }

    pub fn set_disk_used_bytes(&self, bytes: u64) {
        self.disk_used_bytes.store(bytes, Ordering::Relaxed);
    }

    /// Record that a block was just received (updates timestamp to now).
    pub fn record_block_received(&self) {
        let now_millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        self.last_block_received_at
            .store(now_millis, Ordering::Relaxed);
    }

    /// Record that the node got on with its startup: a block was replayed, a long
    /// step finished. Unlike a received block, it is only read by [`Self::is_alive`].
    /// Never call it from a timer: a stuck node must turn `/live` to 503.
    pub fn record_progress(&self) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        self.last_progress_at
            .store(now.as_millis() as u64, Ordering::Relaxed);
    }

    /// Returns the node health status: "healthy", "syncing", or "stalled".
    ///
    /// - "healthy": sync_progress >= 99.9%
    /// - "stalled": last block received > 5 minutes ago AND sync_progress < 99%
    /// - "syncing": everything else (actively catching up)
    pub fn health_status(&self) -> &'static str {
        let sync_pct = self.sync_progress_pct.load(Ordering::Relaxed);

        // Fully synced
        if sync_pct >= SYNCED_THRESHOLD {
            return "healthy";
        }

        // Check for stalled condition
        let last_block_ms = self.last_block_received_at.load(Ordering::Relaxed);
        if last_block_ms > 0 && sync_pct < 9900 {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let elapsed_secs = now_ms.saturating_sub(last_block_ms) / 1000;
            if elapsed_secs > STALLED_THRESHOLD_SECS {
                return "stalled";
            }
        }

        "syncing"
    }

    /// Returns the ISO 8601 timestamp of the last block received, or None if no block received yet.
    pub fn last_block_received_iso(&self) -> Option<String> {
        let ms = self.last_block_received_at.load(Ordering::Relaxed);
        if ms == 0 {
            return None;
        }
        let secs = (ms / 1000) as i64;
        let nanos = ((ms % 1000) * 1_000_000) as u32;
        let dt = chrono::DateTime::from_timestamp(secs, nanos)?;
        Some(dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    }

    /// Returns uptime in seconds since node startup.
    pub fn uptime_seconds(&self) -> u64 {
        self.startup_instant.elapsed().as_secs()
    }

    /// Check if the node is ready (sync_progress >= 99.9%).
    /// Used for Kubernetes readiness probes.
    pub fn is_ready(&self) -> bool {
        self.sync_progress_pct.load(Ordering::Relaxed) >= SYNCED_THRESHOLD
    }

    /// Liveness probe: returns true if the node has applied a block or made
    /// progress with its startup within `liveness_threshold_secs`, or if neither
    /// has happened yet but the node has been up for less than the threshold
    /// (warm-up grace period).
    ///
    /// Used by Kubernetes liveness probes — returns 503 from `/live` only when
    /// the event loop appears wedged (no recent progress, past warm-up).
    /// A threshold of 0 disables the check (always alive).
    pub fn is_alive(&self) -> bool {
        let threshold = self.liveness_threshold_secs.load(Ordering::Relaxed);
        if threshold == 0 {
            return true;
        }
        let last_block_ms = self
            .last_block_received_at
            .load(Ordering::Relaxed)
            .max(self.last_progress_at.load(Ordering::Relaxed));
        if last_block_ms == 0 {
            // No block yet — grant a warm-up grace equal to the threshold.
            return self.uptime_seconds() < threshold;
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let elapsed_secs = now_ms.saturating_sub(last_block_ms) / 1000;
        elapsed_secs <= threshold
    }

    /// A ChainSync session with an upstream peer ended with `result`.
    pub(crate) fn record_chainsync_session_ended(&self, result: ChainSyncClientResult) {
        self.count_of(result).fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn chainsync_sessions_ended(&self, result: ChainSyncClientResult) -> u64 {
        self.count_of(result).load(Ordering::Relaxed)
    }

    /// The count of one way a session ends. A new one does not compile before it has
    /// an arm here and an entry in [`ChainSyncClientResult::ALL`].
    fn count_of(&self, result: ChainSyncClientResult) -> &AtomicU64 {
        use ChainSyncClientResult::*;
        let [asked, too_deep, none_left, rolled_back, stalled] = &self.chainsync_sessions_ended;
        match result {
            AskedToTerminate => asked,
            ForkTooDeep => too_deep,
            NoMoreIntersection => none_left,
            RolledBackPastIntersection => rolled_back,
            OwnChainStalled => stalled,
        }
    }

    /// A ChainSync header of which the full check found `finding` was followed: it is in
    /// the peer's chain as we know it, and its block is fetched.
    pub(crate) fn record_chainsync_header_followed(&self, finding: Finding) {
        self.followed_with(finding).fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn chainsync_headers_followed(&self, finding: Finding) -> u64 {
        self.followed_with(finding).load(Ordering::Relaxed)
    }

    /// A ChainSync header was refused.
    pub(crate) fn record_header_refused(&self, reason: Reason) {
        for ((of, _), count) in Reason::ALL.iter().zip(&self.chainsync_headers_refused) {
            if *of == reason {
                count.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// As [`Self::count_of`]: a new finding needs an arm here and an entry in
    /// [`Finding::ALL`].
    fn followed_with(&self, finding: Finding) -> &AtomicU64 {
        use LeftOut::*;
        let [passed, refused, out_of_place, no_state, wait, byron, older_era] =
            &self.chainsync_headers_followed;
        match finding {
            Finding::Passed => passed,
            Finding::Refused => refused,
            Finding::LeftOut(OutOfPlace) => out_of_place,
            Finding::LeftOut(NoState) => no_state,
            Finding::LeftOut(Wait) => wait,
            Finding::LeftOut(Byron) => byron,
            Finding::LeftOut(OlderEra) => older_era,
        }
    }

    /// Render metrics in cardano-node's EKG (System.Remote.Monitoring) JSON
    /// shape so that existing dashboards polling `:12788/` continue to work.
    ///
    /// EKG groups metrics under a nested object tree where each leaf is
    /// `{"type": "c", "val": N}` (counter) or `{"type": "g", "val": N}` (gauge).
    /// The `cardano.node.metrics.*` namespace mirrors what cardano-node exposes.
    pub fn to_ekg_json(&self) -> String {
        use std::sync::atomic::Ordering::Relaxed;
        let g = |v: u64| format!(r#"{{"type":"g","val":{v}}}"#);
        let c = |v: u64| format!(r#"{{"type":"c","val":{v}}}"#);

        let slot = self.slot_number.load(Relaxed);
        let block = self.block_number.load(Relaxed);
        let epoch = self.epoch_number.load(Relaxed);
        let density = self.sync_progress_pct.load(Relaxed) as f64 / 10000.0;
        let mempool_tx = self.mempool_tx_count.load(Relaxed);
        let mempool_bytes = self.mempool_bytes.load(Relaxed);
        let utxo = self.utxo_count.load(Relaxed);
        let peers = self.peers_connected.load(Relaxed);
        let blocks_applied = self.blocks_applied.load(Relaxed);
        let blocks_forged = self.blocks_forged.load(Relaxed);
        let txs_processed = self.transactions_validated.load(Relaxed);

        format!(
            r#"{{"cardano":{{"node":{{"metrics":{{"slotNum_int":{slot_g},"blockNum_int":{block_g},"epoch_int":{epoch_g},"density_real":{{"type":"g","val":{density:.6}}},"txsInMempool_int":{mtx_g},"mempoolBytes_int":{mb_g},"utxoSize_int":{utxo_g},"connectedPeers_int":{peers_g},"blocksForgedNum_int":{forged_c},"served":{{"block":{{"count_int":{served_c}}}}},"txsProcessedNum_int":{txp_c},"Forge":{{"forge_adopted_int":{forged_c}}}}}}}}},"rts":{{"gc":{{"current_bytes_used":{used_g}}}}}}}"#,
            slot_g = g(slot),
            block_g = g(block),
            epoch_g = g(epoch),
            mtx_g = g(mempool_tx),
            mb_g = g(mempool_bytes),
            utxo_g = g(utxo),
            peers_g = g(peers),
            forged_c = c(blocks_forged),
            served_c = c(blocks_applied),
            txp_c = c(txs_processed),
            used_g = g(self.peak_mem_bytes.load(Relaxed)),
        )
    }

    /// Set the tip slot time in milliseconds (POSIX). Tip age is computed dynamically.
    pub fn set_tip_slot_time_ms(&self, slot_time_ms: u64) {
        self.tip_slot_time_ms.store(slot_time_ms, Ordering::Relaxed);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let age = now_ms.saturating_sub(slot_time_ms) / 1000;
        self.tip_age_secs.store(age, Ordering::Relaxed);
    }

    /// Set the replay duration in seconds.
    pub fn set_replay_duration_secs(&self, secs: u64) {
        self.replay_duration_secs.store(secs, Ordering::Relaxed);
    }

    /// Set the network magic number.
    pub fn set_network_magic(&self, magic: u64) {
        self.network_magic.store(magic, Ordering::Relaxed);
    }

    /// Record Shelley-derived chain parameters that don't change at runtime
    /// without a hard fork: epoch length (slots), slot duration (ms), and
    /// `activeSlotsCoeff` × 1000. Call once at startup after the Shelley
    /// genesis has been parsed.
    pub fn set_shelley_chain_params(
        &self,
        epoch_length_slots: u64,
        slot_length_ms: u64,
        active_slots_coeff: (u64, u64),
    ) {
        self.epoch_length_slots
            .store(epoch_length_slots, Ordering::Relaxed);
        self.slot_length_ms.store(slot_length_ms, Ordering::Relaxed);
        self.active_slots_coeff_x1000.store(
            (active_slots_coeff.0 as f64 * 1000.0 / active_slots_coeff.1 as f64).round() as u64,
            Ordering::Relaxed,
        );
    }

    /// Refresh the era-aware epoch-progress gauges (`dugite_epoch_length` and
    /// `dugite_slot_in_epoch`).  Called every block with values derived from the
    /// HFC era history, so the reported epoch length tracks the active era and
    /// the slot-in-epoch offset is correct across the Byron/Shelley boundary —
    /// letting dugite-monitor render an accurate progress bar without re-deriving
    /// the era schedule itself.
    pub fn set_epoch_progress(
        &self,
        epoch_length_slots: u64,
        slot_in_epoch: u64,
        slot_length_ms: u64,
    ) {
        self.epoch_length_slots
            .store(epoch_length_slots, Ordering::Relaxed);
        self.slot_in_epoch.store(slot_in_epoch, Ordering::Relaxed);
        // Keep `dugite_slot_length_ms` era-aware (Byron 20 000 ms vs Shelley+
        // 1 000 ms) — the startup `set_shelley_chain_params` value is the
        // Shelley one, which is wrong during Byron and makes downstream
        // slot→walltime / epoch-time-remaining calculations 20× too short.
        self.slot_length_ms.store(slot_length_ms, Ordering::Relaxed);
    }

    /// Record the active consensus mode (`dugite_consensus_mode`: 0 = Praos,
    /// 1 = Genesis).  Call once at startup.
    /// Record the GSM state (0/1/2), the LoE tip slot, and the CSJ role
    /// counts in one call (driven by the GSM/CSJ subsystems).
    pub fn set_genesis_state(
        &self,
        gsm_state: u64,
        loe_tip_slot: u64,
        csj_roles: (usize, usize, usize, usize),
    ) {
        self.gsm_state.store(gsm_state, Ordering::Relaxed);
        self.loe_tip_slot.store(loe_tip_slot, Ordering::Relaxed);
        self.csj_dynamos
            .store(csj_roles.0 as u64, Ordering::Relaxed);
        self.csj_objectors
            .store(csj_roles.1 as u64, Ordering::Relaxed);
        self.csj_jumpers
            .store(csj_roles.2 as u64, Ordering::Relaxed);
        self.csj_disengaged
            .store(csj_roles.3 as u64, Ordering::Relaxed);
    }

    /// Increment the GDD disconnect counter.
    pub fn record_gdd_disconnect(&self) {
        self.gdd_disconnects_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Record one completed deferred Phase-2 pooled flush over `blocks` blocks.
    pub fn record_deferred_phase2_flush(&self, blocks: u64) {
        self.deferred_phase2_flushes.fetch_add(1, Ordering::Relaxed);
        self.deferred_phase2_blocks
            .fetch_add(blocks, Ordering::Relaxed);
    }

    pub fn set_consensus_mode_genesis(&self, genesis: bool) {
        self.consensus_mode_genesis
            .store(genesis as u64, Ordering::Relaxed);
    }

    /// Record the active UTxO storage backend (`"lsm"` or `"in-memory"`),
    /// emitted as `dugite_utxo_backend_info{backend="..."}`. Call once at
    /// startup.
    pub fn set_utxo_backend(&self, backend: &str) {
        if let Ok(mut guard) = self.utxo_backend.lock() {
            *guard = backend.to_string();
        }
    }

    /// Record P2P networking configuration state.
    ///
    /// Call once during node startup to set the P2P-related gauges from the
    /// node configuration.  These are read by the TUI to display the correct
    /// P2P status and diffusion mode.
    ///
    /// - `diffusion_mode`: the `DiffusionMode` config enum
    /// - `peer_sharing`: whether peer sharing mini-protocol is enabled
    pub fn set_p2p_config(
        &self,
        diffusion_mode: &crate::config::DiffusionMode,
        peer_sharing: bool,
    ) {
        self.diffusion_mode.store(
            match diffusion_mode {
                crate::config::DiffusionMode::InitiatorAndResponder => 0,
                crate::config::DiffusionMode::InitiatorOnly => 1,
            },
            Ordering::Relaxed,
        );
        self.peer_sharing_enabled
            .store(u64::from(peer_sharing), Ordering::Relaxed);
    }

    /// Refresh just the pots gauges (`dugite_treasury_lovelace` /
    /// `dugite_reserves_lovelace`) from the live ledger state.
    ///
    /// Two O(1) atomic stores — cheap enough to run on the per-block apply
    /// path (`post_block_apply_updates`) so the gauges stay live at tip, not
    /// only during bulk-sync catch-up.  Without this, the at-tip apply path
    /// (which calls `publish_ledger_view`, not `set_governance_snapshot`)
    /// left the pots frozen at the last catch-up value, reading one epoch
    /// stale across every boundary the node did not forge itself.
    pub fn set_pots(&self, treasury_lovelace: u64, reserves_lovelace: u64) {
        self.treasury_lovelace
            .store(treasury_lovelace, Ordering::Relaxed);
        self.reserves_lovelace
            .store(reserves_lovelace, Ordering::Relaxed);
    }

    /// Update every governance-related gauge from a flattened snapshot.
    ///
    /// Called from the node's startup init path (`run`) and the sync loop's
    /// periodic metric-refresh site.  Single code path means the three
    /// previously-duplicated store sites cannot drift.
    pub fn set_governance_snapshot(&self, s: &GovernanceSnapshot) {
        self.delegation_count
            .store(s.delegation_count, Ordering::Relaxed);
        self.treasury_lovelace
            .store(s.treasury_lovelace, Ordering::Relaxed);
        self.reserves_lovelace
            .store(s.reserves_lovelace, Ordering::Relaxed);
        self.pool_count.store(s.pool_count, Ordering::Relaxed);
        self.drep_count.store(s.drep_total, Ordering::Relaxed);
        self.drep_active.store(s.drep_active, Ordering::Relaxed);
        self.drep_registrations_total
            .store(s.drep_registrations_total, Ordering::Relaxed);
        self.vote_delegation_count
            .store(s.vote_delegation_count, Ordering::Relaxed);
        self.proposal_count
            .store(s.proposal_count, Ordering::Relaxed);
        self.committee_hot_count
            .store(s.committee_hot_count, Ordering::Relaxed);
        self.committee_total_count
            .store(s.committee_total_count, Ordering::Relaxed);
        self.committee_resigned_count
            .store(s.committee_resigned_count, Ordering::Relaxed);
        self.committee_no_confidence
            .store(u64::from(s.committee_no_confidence), Ordering::Relaxed);
        self.committee_threshold_bps
            .store(s.committee_threshold_bps, Ordering::Relaxed);
        self.gov_dormant_epochs
            .store(s.gov_dormant_epochs, Ordering::Relaxed);
        self.constitution_present
            .store(u64::from(s.constitution_present), Ordering::Relaxed);
        self.pparam_drep_deposit_lovelace
            .store(s.pparam_drep_deposit_lovelace, Ordering::Relaxed);
        self.pparam_drep_activity_epochs
            .store(s.pparam_drep_activity_epochs, Ordering::Relaxed);
        self.pparam_gov_action_deposit_lovelace
            .store(s.pparam_gov_action_deposit_lovelace, Ordering::Relaxed);
        self.pparam_gov_action_lifetime_epochs
            .store(s.pparam_gov_action_lifetime_epochs, Ordering::Relaxed);
        self.pparam_committee_min_size
            .store(s.pparam_committee_min_size, Ordering::Relaxed);
        self.pparam_committee_max_term_length
            .store(s.pparam_committee_max_term_length, Ordering::Relaxed);
    }

    /// Record block producer mode.
    ///
    /// Call when forging is enabled: at startup, or by a SIGHUP.
    /// Sets `dugite_is_block_producer` to 1 and stores the pool ID hex string
    /// so the TUI can display the role and abbreviated pool identifier.
    pub fn set_block_producer(&self, pool_id_hex: &str) {
        self.is_block_producer.store(1, Ordering::Relaxed);
        if let Ok(mut guard) = self.pool_id_hex.lock() {
            *guard = pool_id_hex.to_string();
        }
    }

    /// Forging was disabled by a SIGHUP: `dugite_is_block_producer` back to 0,
    /// which also withdraws `dugite_pool_id_info`.
    pub fn clear_block_producer(&self) {
        self.is_block_producer.store(0, Ordering::Relaxed);
    }

    /// Format metrics as Prometheus exposition format
    pub(crate) fn to_prometheus(&self) -> String {
        // Recompute tip_age dynamically for freshness
        let slot_time_ms = self.tip_slot_time_ms.load(Ordering::Relaxed);
        if slot_time_ms > 0 {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            self.tip_age_secs.store(
                now_ms.saturating_sub(slot_time_ms) / 1000,
                Ordering::Relaxed,
            );
        }
        // Sample the CPU tracker on every scrape.  This computes the
        // percentage CPU consumed since the previous scrape interval and
        // accumulates cumulative seconds.  Both values are emitted below.
        let (cpu_pct, cpu_secs_total) = if let Ok(mut tracker) = self.cpu_tracker.lock() {
            let pct = tracker.sample();
            (pct, tracker.cumulative_cpu_secs)
        } else {
            (0.0, 0.0)
        };

        let mut out = String::with_capacity(2048);

        let era_rule_disagreements = AtomicU64::new(dugite_ledger::era_rule_disagreements());

        // Counters (monotonically increasing totals)
        let counters: &[(&str, &str, &AtomicU64)] = &[
            (
                "dugite_blocks_received_total",
                "Total blocks received from peers",
                &self.blocks_received,
            ),
            (
                "dugite_blocks_applied_total",
                "Total blocks applied to ledger",
                &self.blocks_applied,
            ),
            (
                "dugite_transactions_received_total",
                "Total transactions received",
                &self.transactions_received,
            ),
            (
                "dugite_transactions_validated_total",
                "Total transactions validated",
                &self.transactions_validated,
            ),
            (
                "dugite_transactions_rejected_total",
                "Total transactions rejected",
                &self.transactions_rejected,
            ),
            (
                "dugite_chainsync_rollback_messages_total",
                "Per-peer ChainSync MsgRollBackward protocol messages received \
                 (routine resync chatter, NOT ledger reorgs — see \
                 dugite_ledger_reorg_total)",
                &self.chainsync_rollback_messages,
            ),
            (
                "dugite_ledger_reorg_total",
                "Actual ledger-level chain-switch (reorg) events",
                &self.ledger_reorg_total,
            ),
            (
                "dugite_block_apply_failures_total",
                "Fetched blocks rejected by the ledger apply step (#669). \
                 A rising value means the chain has stalled at the offending block; \
                 inspect logs for the structured ERROR with peer and tx context.",
                &self.block_apply_failures,
            ),
            (
                "dugite_ledger_seq_unusable_reanchors_total",
                "Block applies that found the LedgerSeq unable to reconstruct the ledger \
                 tip and re-anchored it first. Any non-zero value means some path advanced \
                 the ledger without re-anchoring the seq; report it with the WARN/ERROR \
                 context.",
                &self.ledger_seq_unusable_reanchors,
            ),
            (
                "dugite_phase1_divergences_counted_total",
                "Phase-1 failures of fetched-block transactions counted, rather than \
                 refusing the block, because DUGITE_PHASE1_COUNT_AND_CONTINUE=1 is set. A \
                 counted block may still be refused for another reason. Always 0 by \
                 default, where such a block is refused.",
                &dugite_ledger::state::PHASE1_DIVERGENCES_COUNTED,
            ),
            (
                "dugite_phase2_tag_mismatches_counted_total",
                "Fetched-block transactions whose is_valid tag contradicts the Plutus \
                 evaluation of their scripts (ValidationTagMismatch), counted rather than \
                 refusing the block, because DUGITE_PHASE1_COUNT_AND_CONTINUE=1 is set. A \
                 counted block may still be refused for another reason. Always 0 by \
                 default, where such a block is refused.",
                &dugite_ledger::state::PHASE2_TAG_MISMATCHES_COUNTED,
            ),
            (
                "dugite_fetched_blocks_not_connecting_total",
                "Fetched blocks stored but skipped at apply because they did not \
                 connect to the ledger tip (#768). A sustained rise while the applied \
                 tip is frozen and the ledger tip is ahead of the ChainDB tip is the \
                 stranded-snapshot wedge fingerprint.",
                &self.fetched_blocks_not_connecting,
            ),
            (
                "dugite_blocks_forged_total",
                "Total blocks forged by this node",
                &self.blocks_forged,
            ),
            (
                "dugite_header_full_validations_total",
                "Shelley+ peer blocks whose full Praos header crypto was verified during sync",
                &self.header_full_validations_total,
            ),
            (
                "dugite_header_validation_failures_total",
                "Shelley+ peer blocks rejected because full header validation failed",
                &self.header_validation_failures_total,
            ),
            (
                "dugite_header_check_received_total",
                "ChainSync headers handed to the full header check",
                &self.header_check_received_total,
            ),
            (
                "dugite_header_check_accepted_total",
                "ChainSync headers the full header check accepts",
                &self.header_check_accepted_total,
            ),
            (
                "dugite_header_check_refused_total",
                "ChainSync headers the full header check refused",
                &self.header_check_refused_total,
            ),
            (
                "dugite_header_check_repeated_total",
                "ChainSync headers the full header check accepts again",
                &self.header_check_repeated_total,
            ),
            (
                "dugite_header_check_out_of_place_total",
                "ChainSync headers that do not follow the header sent before them; not judged",
                &self.header_check_out_of_place_total,
            ),
            (
                "dugite_header_check_unmeasured_no_state_total",
                "ChainSync headers not judged: the header state before them is not known",
                &self.header_check_unmeasured_no_state_total,
            ),
            (
                "dugite_header_check_unmeasured_wait_total",
                "ChainSync headers not judged: they would have to wait for our own chain",
                &self.header_check_unmeasured_wait_total,
            ),
            (
                "dugite_header_check_unmeasured_unfinished_total",
                "ChainSync headers not judged: their check did not come to an end, and ended the session",
                &self.header_check_unmeasured_unfinished_total,
            ),
            (
                "dugite_header_check_unmeasured_byron_total",
                "ChainSync headers not judged: Byron headers on Byron slots",
                &self.header_check_unmeasured_byron_total,
            ),
            (
                "dugite_header_check_unmeasured_older_era_total",
                "ChainSync headers whose signatures were not judged: Shelley to Alonzo",
                &self.header_check_unmeasured_older_era_total,
            ),
            (
                "dugite_header_check_confirmed_total",
                "Headers on which the full header check and the ledger agree",
                &self.header_check_confirmed_total,
            ),
            (
                "dugite_header_check_false_refusals_total",
                "Headers the full header check refused although the ledger applied their block; must stay 0",
                &self.header_check_false_refusals_total,
            ),
            (
                "dugite_header_check_missed_total",
                "Headers the full header check accepts although the ledger refuses them; must stay 0",
                &self.header_check_missed_total,
            ),
            (
                "dugite_header_check_unconfirmed_total",
                "Headers whose result was forgotten before the ledger got to their block",
                &self.header_check_unconfirmed_total,
            ),
            (
                "dugite_header_check_states_compared_total",
                "Header states of peer chains compared with the ledger state for the same block",
                &self.header_check_states_compared_total,
            ),
            (
                "dugite_header_check_states_skipped_total",
                "Header states of peer chains not compared: the ledger was more than k blocks past them",
                &self.header_check_states_skipped_total,
            ),
            (
                "dugite_header_check_state_mismatches_total",
                "Header states of peer chains that differ from the ledger state for the same block; must stay 0",
                &self.header_check_state_mismatches_total,
            ),
            (
                "dugite_header_history_lost_total",
                "How often the header states of our own last k blocks were lost: headers of forks were not judged until k more blocks were applied; must stay 0",
                &self.header_history_lost_total,
            ),
            (
                "dugite_chainsync_own_chain_stalled_total",
                "ChainSync sessions ended without blame: our own chain did not move while a header waited for it",
                &self.chainsync_own_chain_stalled_total,
            ),
            (
                "dugite_era_rule_disagreements_total",
                "Replayed blocks of our own chain that start another era than the hard-fork rule gives; must stay 0",
                &era_rule_disagreements,
            ),
            (
                "dugite_query_state_builds_total",
                "Ledger states built for local clients (LocalStateQuery)",
                &self.query_state_builds_total,
            ),
            (
                "dugite_leader_checks_total",
                "Total VRF leader checks performed",
                &self.leader_checks_total,
            ),
            (
                "dugite_leader_checks_not_elected_total",
                "Leader checks where node was not elected",
                &self.leader_checks_not_elected,
            ),
            (
                "dugite_forge_slots_missed_total",
                "Slots that went by without a leadership check while this node was forging",
                &self.forge_slots_missed_total,
            ),
            (
                "dugite_forge_failures_total",
                "Blocks that could not be made, or were made and refused or dropped by this node",
                &self.forge_failures,
            ),
            (
                "dugite_forged_blocks_refused_total",
                "Blocks of our own that our own header or ledger rules refused; must stay 0",
                &self.forged_blocks_refused,
            ),
            (
                "dugite_blocks_announced_total",
                "Blocks successfully announced to peers",
                &self.blocks_announced,
            ),
            (
                "dugite_forge_race_lost_total",
                "Forged blocks that lost a race to incoming blocks (not adopted as tip)",
                &self.forge_race_lost,
            ),
            (
                "dugite_forge_deferred_total",
                "Forged blocks held back by the Limit on Eagerness (not adopted when forged)",
                &self.forge_deferred,
            ),
            (
                "dugite_forge_announce_no_subscribers_total",
                "Forge announcements sent with zero broadcast subscribers (propagation failures)",
                &self.forge_announce_no_subscribers,
            ),
            (
                "dugite_forge_slot_battles_total",
                "Forge attempts where wall-clock slot equalled the ledger tip slot \
                 (a peer forged at our slot first); each is a competing block whose \
                 fate is decided by chain selection's VRF tiebreaker",
                &self.forge_slot_battles_total,
            ),
            (
                "dugite_n2n_connections_total",
                "Total N2N connections accepted",
                &self.n2n_connections_total,
            ),
            (
                "dugite_n2n_connections_refused_total",
                "Inbound N2N connections refused by a limit per address",
                &self.n2n_connections_refused_total,
            ),
            (
                "dugite_stranger_events_total",
                "Failures and slow reads caused by peers that this node did not choose",
                &dugite_network::accept::CAUSED_BY_STRANGERS,
            ),
            (
                "dugite_n2c_connections_total",
                "Total N2C connections accepted",
                &self.n2c_connections_total,
            ),
            (
                "dugite_apply_mode_reapply_total",
                "Blocks applied in ApplyOnly (catch-up / reapply) mode — \
                 script evaluation skipped; equivalent to Haskell reupdateChainDepState",
                &self.apply_mode_reapply_total,
            ),
            (
                "dugite_apply_mode_validate_all_total",
                "Blocks applied in ValidateAll (full validation) mode — \
                 Phase-1 + Phase-2 Plutus evaluation run; equivalent to \
                 Haskell updateChainDepState",
                &self.apply_mode_validate_all_total,
            ),
            (
                "dugite_blockfetch_busy_us_total",
                "Microseconds the single fetch slot was held by some worker; \
                 fetcher utilization = rate(busy_us)/1e6, (1-util) = idle-wait fraction",
                &self.blockfetch_busy_us_total,
            ),
            (
                "dugite_blockfetch_send_blocked_us_total",
                "Microseconds a fetch worker received nothing because the fetched_blocks \
                 channel had no room (apply backpressure) — nonzero rate = apply-bound, not network-bound",
                &self.blockfetch_send_blocked_us_total,
            ),
            (
                "dugite_blockfetch_idle_no_headers_total",
                "Fetch ticks with the slot claimable but no headers ahead to fetch \
                 (header-supply-bound idle: waiting on ChainSync, not the network)",
                &self.blockfetch_idle_no_headers_total,
            ),
            (
                "dugite_snapshot_enqueued_total",
                "Snapshot requests successfully enqueued to the background worker",
                &self.snapshot_enqueued_total,
            ),
            (
                "dugite_snapshot_skipped_busy_total",
                "Snapshot requests skipped because the background worker was busy \
                 (Haskell-aligned delay-gate semantics)",
                &self.snapshot_skipped_busy_total,
            ),
            (
                "dugite_snapshot_failed_total",
                "Snapshot writes that returned an error or panicked inside the worker",
                &self.snapshot_failed_total,
            ),
            (
                "dugite_utxo_flush_failed_total",
                "LSM (UTxO store) flush failures observed during Phase A of snapshot save",
                &self.utxo_flush_failed_total,
            ),
            // The LSM tree's own clocks (`dugite_lsm::timing`). A flush or a compaction
            // runs inside the write that sets it off: a block apply, or the save of a
            // ledger snapshot, which flushes the store first. Both hold the ledger write
            // lock. The time others wait for that lock is not measured by these.
            (
                "dugite_utxo_store_flushes_total",
                "Memtable flushes of the UTxO store's LSM tree that completed",
                &dugite_lsm::timing::PROCESS.flush.count,
            ),
            (
                "dugite_utxo_store_flush_us_total",
                "Microseconds spent in completed LSM flushes (writing the memtable as a \
                 run and making it durable; the write that set the flush off waited)",
                &dugite_lsm::timing::PROCESS.flush.total_us,
            ),
            (
                "dugite_utxo_store_compactions_total",
                "Compactions of the UTxO store's LSM tree that completed",
                &dugite_lsm::timing::PROCESS.compaction.count,
            ),
            (
                "dugite_utxo_store_write_stalls_total",
                "Writes to the UTxO store that had to flush (and compact, if that followed)",
                &dugite_lsm::timing::PROCESS.stall.count,
            ),
            (
                "dugite_utxo_store_write_stall_us_total",
                "Microseconds such writes waited: each flush together with all the \
                 compactions it set off",
                &dugite_lsm::timing::PROCESS.stall.total_us,
            ),
            (
                "dugite_utxo_store_compaction_us_total",
                "Microseconds spent in completed LSM compactions (read, merge, write, \
                 sync, delete; the write that set the compaction off waited)",
                &dugite_lsm::timing::PROCESS.compaction.total_us,
            ),
            (
                "dugite_rpc_server_failed_total",
                "Times the UTxO RPC server, or its feed of new blocks, stopped while the node ran on",
                &self.rpc_server_failed_total,
            ),
            (
                "dugite_blockfetch_rx_bytes_total",
                "Total bytes received over BlockFetch (rate = live block-download bytes/sec)",
                &self.blockfetch_rx_bytes_total,
            ),
        ];

        // Gauges (can go up and down)
        let gauges: &[(&str, &str, &AtomicU64)] = &[
            (
                "dugite_blockfetch_active_peers",
                "Peers currently streaming blocks (≈1 under single-fetcher; \
                 real concurrency once multi-peer fetch is active)",
                &self.blockfetch_active_peers,
            ),
            (
                "dugite_peers_connected",
                "Number of connected peers",
                &self.peers_connected,
            ),
            (
                "dugite_peers_outbound",
                "Outbound peer connections (initiated by us)",
                &self.peers_outbound,
            ),
            (
                "dugite_peers_inbound",
                "Inbound peer connections (initiated by remote)",
                &self.peers_inbound,
            ),
            (
                "dugite_peers_duplex",
                "Duplex (bidirectional) peer connections",
                &self.peers_duplex,
            ),
            (
                "dugite_peers_cold",
                "Number of cold (known but unconnected) peers",
                &self.peers_cold,
            ),
            (
                "dugite_peers_warm",
                "Number of warm (connected, not syncing) peers",
                &self.peers_warm,
            ),
            (
                "dugite_peers_hot",
                "Number of hot (actively syncing) peers",
                &self.peers_hot,
            ),
            (
                "dugite_conn_full_duplex",
                "Connections in full duplex state (both sides active)",
                &self.conn_full_duplex,
            ),
            (
                "dugite_conn_duplex",
                "Connections negotiated as Duplex (InitiatorAndResponder)",
                &self.conn_duplex,
            ),
            (
                "dugite_conn_unidirectional",
                "Connections negotiated as Unidirectional (InitiatorOnly)",
                &self.conn_unidirectional,
            ),
            (
                "dugite_conn_inbound",
                "Inbound connections (remote initiated)",
                &self.conn_inbound,
            ),
            (
                "dugite_conn_outbound",
                "Outbound connections (locally initiated)",
                &self.conn_outbound,
            ),
            (
                "dugite_conn_terminating",
                "Connections currently being torn down",
                &self.conn_terminating,
            ),
            (
                "dugite_sync_progress_percent",
                "Chain sync progress (0-10000, divide by 100 for %)",
                &self.sync_progress_pct,
            ),
            (
                "dugite_max_peer_tip_slot",
                "Maximum tip slot advertised by any peer via ChainSync (unvalidated, never decreases; display only)",
                &self.max_peer_tip_slot,
            ),
            (
                "dugite_slot_number",
                "Current slot number",
                &self.slot_number,
            ),
            (
                "dugite_block_number",
                "Current block number",
                &self.block_number,
            ),
            (
                "dugite_epoch_number",
                "Current epoch number",
                &self.epoch_number,
            ),
            (
                "dugite_protocol_major_version",
                "Active protocol major version (1=Byron, 2=Shelley, 3=Allegra, 4=Mary, 5/6=Alonzo, 7/8=Babbage, 9+=Conway)",
                &self.protocol_version_major,
            ),
            (
                "dugite_era",
                "Current ledger era as HFC era index from the applied block (0=Byron, 1=Shelley, 2=Allegra, 3=Mary, 4=Alonzo, 5=Babbage, 6=Conway, 7=Dijkstra). Authoritative era signal, independent of protocol_version_major.",
                &self.era,
            ),
            (
                "dugite_protocol_minor_version",
                "Active protocol minor version (bumps on intra-era parameter updates)",
                &self.protocol_version_minor,
            ),
            (
                "dugite_utxo_count",
                "Number of entries in the UTxO set",
                &self.utxo_count,
            ),
            (
                "dugite_mempool_tx_count",
                "Number of transactions in the mempool",
                &self.mempool_tx_count,
            ),
            (
                "dugite_mempool_tx_max",
                "Maximum transaction capacity of the mempool",
                &self.mempool_tx_max,
            ),
            (
                "dugite_mempool_bytes",
                "Size of mempool in bytes",
                &self.mempool_bytes,
            ),
            (
                "dugite_delegation_count",
                "Number of active stake delegations",
                &self.delegation_count,
            ),
            (
                "dugite_treasury_lovelace",
                "Total lovelace in the treasury",
                &self.treasury_lovelace,
            ),
            (
                "dugite_reserves_lovelace",
                "Total lovelace remaining in the reserves pot",
                &self.reserves_lovelace,
            ),
            (
                "dugite_drep_count",
                "Total number of registered DReps in ledger state (active + inactive). For DReps with delegated voting power use Koios drep_epoch_summary.dreps.",
                &self.drep_count,
            ),
            (
                "dugite_drep_active",
                "DReps still within their activity window (voting-eligible subset of dugite_drep_count)",
                &self.drep_active,
            ),
            (
                "dugite_drep_registrations_total",
                "Monotonic counter of RegDRep certificates observed since node start",
                &self.drep_registrations_total,
            ),
            (
                "dugite_vote_delegation_count",
                "Stake credentials currently delegated to a DRep (any variant)",
                &self.vote_delegation_count,
            ),
            (
                "dugite_proposal_count",
                "Number of active governance proposals",
                &self.proposal_count,
            ),
            (
                "dugite_pool_count",
                "Number of registered stake pools",
                &self.pool_count,
            ),
            (
                "dugite_committee_hot_count",
                "Committee members with a hot-key authorization",
                &self.committee_hot_count,
            ),
            (
                "dugite_committee_total_count",
                "Committee members with an expiration epoch (active + unauthorized cold keys)",
                &self.committee_total_count,
            ),
            (
                "dugite_committee_resigned_count",
                "Committee members that have resigned",
                &self.committee_resigned_count,
            ),
            (
                "dugite_committee_no_confidence",
                "1 when the committee is in a no-confidence (dissolved) state",
                &self.committee_no_confidence,
            ),
            (
                "dugite_committee_threshold_bps",
                "Committee quorum threshold in basis points (0-10000)",
                &self.committee_threshold_bps,
            ),
            (
                "dugite_gov_dormant_epochs",
                "Cumulative dormant-epoch counter since Conway genesis",
                &self.gov_dormant_epochs,
            ),
            (
                "dugite_constitution_present",
                "1 when a constitution is set in the governance state",
                &self.constitution_present,
            ),
            (
                "dugite_pparam_drep_deposit_lovelace",
                "Deposit required to register a DRep (drepDeposit)",
                &self.pparam_drep_deposit_lovelace,
            ),
            (
                "dugite_pparam_drep_activity_epochs",
                "DRep activity window in epochs (drepActivity)",
                &self.pparam_drep_activity_epochs,
            ),
            (
                "dugite_pparam_gov_action_deposit_lovelace",
                "Deposit required to submit a governance action (govActionDeposit)",
                &self.pparam_gov_action_deposit_lovelace,
            ),
            (
                "dugite_pparam_gov_action_lifetime_epochs",
                "Maximum governance action lifetime in epochs (govActionLifetime)",
                &self.pparam_gov_action_lifetime_epochs,
            ),
            (
                "dugite_pparam_committee_min_size",
                "Minimum constitutional committee size",
                &self.pparam_committee_min_size,
            ),
            (
                "dugite_pparam_committee_max_term_length",
                "Maximum committee term length in epochs",
                &self.pparam_committee_max_term_length,
            ),
            (
                "dugite_disk_total_bytes",
                "Total disk space in bytes on the database volume",
                &self.disk_total_bytes,
            ),
            (
                "dugite_disk_used_bytes",
                "Used disk space in bytes on the database volume",
                &self.disk_used_bytes,
            ),
            (
                "dugite_disk_available_bytes",
                "Available disk space in bytes on the database volume",
                &self.disk_available_bytes,
            ),
            (
                "dugite_n2n_connections_active",
                "Currently active N2N connections",
                &self.n2n_connections_active,
            ),
            (
                "dugite_n2n_inbound_places",
                "Connections counted against AcceptedConnectionsLimit",
                &self.n2n_inbound_places,
            ),
            (
                "dugite_n2n_inbound_places_by_address",
                "The same, as the sum over the addresses of MaxInboundPerIp",
                &self.n2n_inbound_places_by_address,
            ),
            (
                "dugite_n2n_inbound_open",
                "The same, counted from the registered connections",
                &self.n2n_inbound_open,
            ),
            (
                "dugite_n2c_connections_active",
                "Currently active N2C connections",
                &self.n2c_connections_active,
            ),
            (
                "dugite_n2c_txs_submitted_total",
                "Total transactions submitted via N2C LocalTxSubmission",
                &self.n2c_txs_submitted,
            ),
            (
                "dugite_n2c_txs_accepted_total",
                "Transactions accepted via N2C LocalTxSubmission",
                &self.n2c_txs_accepted,
            ),
            (
                "dugite_n2c_txs_rejected_total",
                "Transactions rejected via N2C LocalTxSubmission",
                &self.n2c_txs_rejected,
            ),
            (
                "dugite_tip_age_seconds",
                "Seconds since the tip slot time",
                &self.tip_age_secs,
            ),
            (
                "dugite_chainsync_idle_seconds",
                "Seconds since last ChainSync RollForward event",
                &self.chainsync_idle_secs,
            ),
            (
                "dugite_utxo_store_write_stall_max_us",
                "Longest time since start that one write to the UTxO store waited for its \
                 flush and all the compactions after it, microseconds. A replay or a \
                 bulk sync can have set it: for the value at the tip read _last_us",
                &dugite_lsm::timing::PROCESS.stall.max_us,
            ),
            (
                "dugite_utxo_store_write_stall_last_us",
                "Most recent time one write to the UTxO store waited for its flush and \
                 all the compactions after it, microseconds",
                &dugite_lsm::timing::PROCESS.stall.last_us,
            ),
            (
                "dugite_utxo_store_flush_max_us",
                "Longest completed LSM flush of the UTxO store since start, microseconds",
                &dugite_lsm::timing::PROCESS.flush.max_us,
            ),
            (
                "dugite_utxo_store_flush_last_us",
                "Most recent completed LSM flush of the UTxO store, microseconds",
                &dugite_lsm::timing::PROCESS.flush.last_us,
            ),
            (
                "dugite_utxo_store_compaction_max_us",
                "Longest completed LSM compaction of the UTxO store since start, microseconds",
                &dugite_lsm::timing::PROCESS.compaction.max_us,
            ),
            (
                "dugite_utxo_store_compaction_last_us",
                "Most recent completed LSM compaction of the UTxO store, microseconds",
                &dugite_lsm::timing::PROCESS.compaction.last_us,
            ),
            (
                "dugite_forge_check_delay_last_ms",
                "Time from the beginning of the slot to the last leadership check",
                &self.forge_check_delay.last_ms,
            ),
            (
                "dugite_forge_check_delay_max_ms",
                "Longest time from the beginning of a slot to its leadership check since the node started",
                &self.forge_check_delay.max_ms,
            ),
            (
                "dugite_query_state_build_last_ms",
                "Duration of the last build of a ledger state for local clients",
                &self.query_state_build.last_ms,
            ),
            (
                "dugite_query_state_build_max_ms",
                "Longest build of a ledger state for local clients since the node started",
                &self.query_state_build.max_ms,
            ),
            (
                "dugite_query_state_locked_last_ms",
                "Time the last build of a state for local clients held the ledger's lock",
                &self.query_state_locked.last_ms,
            ),
            (
                "dugite_query_state_locked_max_ms",
                "Longest time a build of a state for local clients held the ledger's lock",
                &self.query_state_locked.max_ms,
            ),
            (
                "dugite_ledger_replay_duration_seconds",
                "Duration of last ledger replay in seconds",
                &self.replay_duration_secs,
            ),
            (
                "dugite_network_magic",
                "Network magic number (764824073=mainnet, 2=preview, 1=preprod)",
                &self.network_magic,
            ),
            (
                "dugite_epoch_length",
                "Slots per epoch for the current epoch (era-aware: Byron vs Shelley+)",
                &self.epoch_length_slots,
            ),
            (
                "dugite_slot_in_epoch",
                "Offset of the current slot within the current epoch (era-aware)",
                &self.slot_in_epoch,
            ),
            (
                "dugite_consensus_mode",
                "Active consensus mode: 0=Praos, 1=Ouroboros Genesis",
                &self.consensus_mode_genesis,
            ),
            (
                "dugite_gsm_state",
                "Genesis State Machine state: 0=PreSyncing, 1=Syncing, 2=CaughtUp",
                &self.gsm_state,
            ),
            (
                "dugite_deferred_phase2_flushes_total",
                "Cumulative cross-block deferred Phase-2 (Plutus) window flushes",
                &self.deferred_phase2_flushes,
            ),
            (
                "dugite_deferred_phase2_blocks_total",
                "Cumulative blocks confirmed via the deferred Phase-2 pooled flush",
                &self.deferred_phase2_blocks,
            ),
            (
                "dugite_loe_tip_slot",
                "Limit on Eagerness tip slot published to chain selection",
                &self.loe_tip_slot,
            ),
            (
                "dugite_gdd_disconnects_total",
                "Cumulative Genesis Density Disconnector peer disconnects",
                &self.gdd_disconnects_total,
            ),
            (
                "dugite_csj_dynamos",
                "ChainSync Jumping peers in the dynamo role",
                &self.csj_dynamos,
            ),
            (
                "dugite_csj_objectors",
                "ChainSync Jumping peers in the objector role",
                &self.csj_objectors,
            ),
            (
                "dugite_csj_jumpers",
                "ChainSync Jumping peers in a jumper role",
                &self.csj_jumpers,
            ),
            (
                "dugite_csj_disengaged",
                "ChainSync Jumping peers disengaged (running normal ChainSync)",
                &self.csj_disengaged,
            ),
            (
                "dugite_slot_length_ms",
                "Slot duration in milliseconds from the active Shelley genesis",
                &self.slot_length_ms,
            ),
            (
                "dugite_active_slots_coeff_x1000",
                "activeSlotsCoeff (Praos f) scaled by 1000, e.g. 200 = f=0.20",
                &self.active_slots_coeff_x1000,
            ),
            (
                "dugite_is_block_producer",
                "1 when running as a block producer (forge credentials loaded), 0 for relay",
                &self.is_block_producer,
            ),
            (
                "dugite_diffusion_mode",
                "Diffusion mode: 0 = InitiatorAndResponder, 1 = InitiatorOnly",
                &self.diffusion_mode,
            ),
            (
                "dugite_peer_sharing_enabled",
                "1 when peer sharing mini-protocol is enabled, 0 when disabled",
                &self.peer_sharing_enabled,
            ),
            (
                "dugite_snapshot_worker_alive",
                "1 when the background snapshot worker task is running, 0 when exited",
                &self.snapshot_worker_alive,
            ),
        ];

        for (name, help, value) in counters {
            out.push_str(&format!(
                "# HELP {name} {help}\n# TYPE {name} counter\n{name} {}\n",
                value.load(Ordering::Relaxed)
            ));
        }

        for (name, help, value) in gauges {
            out.push_str(&format!(
                "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {}\n",
                value.load(Ordering::Relaxed)
            ));
        }

        // Mempool submitters (process-wide, kept by `admit_when_room`): those queued for their
        // turn, being judged, or parked for room, and those of them parked for room. A parked
        // submitter holds the head of the queue, so a stuck one blocks every submission
        // behind it: a gauge that stays above zero for long is the sign.
        for (name, help, value) in [
            (
                "dugite_mempool_submitters_queued",
                "Transaction submissions waiting for their turn, being judged, or parked for mempool room",
                dugite_network::submitters_queued(),
            ),
            (
                "dugite_mempool_submitters_parked",
                "Transaction submissions parked waiting for mempool room (the head of the queue; the rest wait behind it)",
                dugite_network::submitters_parked(),
            ),
        ] {
            out.push_str(&format!(
                "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}\n"
            ));
        }

        // Uptime gauge
        let uptime_secs = self.startup_instant.elapsed().as_secs();
        out.push_str(&format!(
            "# HELP dugite_uptime_seconds Time since node startup\n# TYPE dugite_uptime_seconds gauge\ndugite_uptime_seconds {uptime_secs}\n"
        ));

        // Pool ID info metric — emitted only when running as a block producer.
        //
        // Uses a Prometheus info metric pattern: a gauge permanently set to 1
        // with a `pool_id` label carrying the hex-encoded pool identifier.
        // The TUI reads `dugite_pool_id_info` and parses the label value from
        // the metrics text to display an abbreviated pool ID in the Node panel.
        if self.is_block_producer.load(Ordering::Relaxed) == 1 {
            if let Ok(guard) = self.pool_id_hex.lock() {
                if !guard.is_empty() {
                    out.push_str(&format!(
                        "# HELP dugite_pool_id_info Block producer pool identity\n\
                         # TYPE dugite_pool_id_info gauge\n\
                         dugite_pool_id_info{{pool_id=\"{}\"}} 1\n",
                        *guard
                    ));
                }
            }
        }

        // UTxO storage backend, as a Prometheus info metric: a gauge fixed at 1
        // with a `backend` label ("lsm" or "in-memory"). Always emitted (unlike
        // pool_id, which is block-producer-only) so dugite-monitor can show the
        // active backend on every node.
        if let Ok(guard) = self.utxo_backend.lock() {
            if !guard.is_empty() {
                out.push_str(&format!(
                    "# HELP dugite_utxo_backend_info Active UTxO storage backend\n\
                     # TYPE dugite_utxo_backend_info gauge\n\
                     dugite_utxo_backend_info{{backend=\"{}\"}} 1\n",
                    *guard
                ));
            }
        }

        // CPU metrics — emitted as both a gauge (current %) and a counter
        // (cumulative seconds of CPU time consumed since node start).
        //
        // `dugite_cpu_percent`: instantaneous CPU utilisation (user + kernel)
        //   relative to one logical core.  >100 is possible on multi-threaded
        //   workloads.
        // `dugite_cpu_seconds_total`: monotonically increasing counter of
        //   wall-adjusted CPU seconds consumed since node start.
        out.push_str(&format!(
            "# HELP dugite_cpu_percent Process CPU utilisation as a percentage of one core\n\
             # TYPE dugite_cpu_percent gauge\n\
             dugite_cpu_percent {cpu_pct:.3}\n"
        ));
        out.push_str(&format!(
            "# HELP dugite_cpu_seconds_total Cumulative CPU time consumed by the process in seconds\n\
             # TYPE dugite_cpu_seconds_total counter\n\
             dugite_cpu_seconds_total {cpu_secs_total:.6}\n"
        ));

        // Resident memory gauge
        let rss = get_resident_memory_bytes();
        out.push_str(&format!(
            "# HELP dugite_mem_resident_bytes Resident set size in bytes\n# TYPE dugite_mem_resident_bytes gauge\ndugite_mem_resident_bytes {rss}\n"
        ));

        // Total system physical memory gauge — used by the TUI memory bar to
        // show RSS as a percentage of total RAM rather than a raw byte value.
        let mem_total = get_total_memory_bytes();
        if mem_total > 0 {
            out.push_str(&format!(
                "# HELP dugite_mem_total_bytes Total physical memory on this host in bytes\n\
                 # TYPE dugite_mem_total_bytes gauge\n\
                 dugite_mem_total_bytes {mem_total}\n"
            ));
        }

        // Track peak RSS (monotonically increasing high-water mark).
        let _ = self.peak_mem_bytes.fetch_max(rss, Ordering::Relaxed);
        let peak = self.peak_mem_bytes.load(Ordering::Relaxed);
        out.push_str(&format!(
            "# HELP dugite_mem_peak_bytes Peak resident set size in bytes\n# TYPE dugite_mem_peak_bytes gauge\ndugite_mem_peak_bytes {peak}\n"
        ));

        // Validation error breakdown
        if let Ok(errors) = self.validation_errors.lock() {
            if !errors.is_empty() {
                out.push_str(
                    "# HELP dugite_validation_errors_total Transaction validation errors by type\n",
                );
                out.push_str("# TYPE dugite_validation_errors_total counter\n");
                let mut sorted: Vec<_> = errors.iter().collect();
                sorted.sort_by_key(|(k, _)| (*k).clone());
                for (error_type, count) in sorted {
                    out.push_str(&format!(
                        "dugite_validation_errors_total{{error=\"{error_type}\"}} {count}\n"
                    ));
                }
            }
        }

        // Protocol error breakdown
        if let Ok(errors) = self.protocol_errors.lock() {
            if !errors.is_empty() {
                out.push_str("# HELP dugite_protocol_errors_total Protocol errors by type\n");
                out.push_str("# TYPE dugite_protocol_errors_total counter\n");
                let mut sorted: Vec<_> = errors.iter().collect();
                sorted.sort_by_key(|(k, _)| (*k).clone());
                for (error_type, count) in sorted {
                    out.push_str(&format!(
                        "dugite_protocol_errors_total{{error=\"{error_type}\"}} {count}\n"
                    ));
                }
            }
        }

        // Config reload counter — labeled by result (applied/ignored/rejected).
        //
        // Emitted unconditionally (even when all counts are zero) so that
        // Prometheus alert rules can use `absent()` / `increase()` without
        // needing a "metric not found" guard.
        {
            let applied = self.config_reload_applied.load(Ordering::Relaxed);
            let ignored = self.config_reload_ignored.load(Ordering::Relaxed);
            let rejected = self.config_reload_rejected.load(Ordering::Relaxed);
            out.push_str(
                "# HELP dugite_config_reload_total Count of SIGHUP-triggered config reloads by result\n",
            );
            out.push_str("# TYPE dugite_config_reload_total counter\n");
            out.push_str(&format!(
                "dugite_config_reload_total{{result=\"applied\"}} {applied}\n"
            ));
            out.push_str(&format!(
                "dugite_config_reload_total{{result=\"ignored\"}} {ignored}\n"
            ));
            out.push_str(&format!(
                "dugite_config_reload_total{{result=\"rejected\"}} {rejected}\n"
            ));
        }

        out.push_str(
            "# HELP dugite_chainsync_sessions_ended_total ChainSync sessions with an upstream \
             peer that ended without a failure, by reason\n",
        );
        out.push_str("# TYPE dugite_chainsync_sessions_ended_total counter\n");
        for (result, reason) in ChainSyncClientResult::ALL {
            let count = self.chainsync_sessions_ended(result);
            out.push_str(&format!(
                "dugite_chainsync_sessions_ended_total{{reason=\"{reason}\"}} {count}\n"
            ));
        }

        out.push_str(
            "# HELP dugite_chainsync_headers_followed_total ChainSync headers that became part \
             of a peer's chain as we follow it, also when we have their blocks, by what the full header check found\n",
        );
        out.push_str("# TYPE dugite_chainsync_headers_followed_total counter\n");
        for (finding, check) in Finding::ALL {
            let count = self.chainsync_headers_followed(finding);
            out.push_str(&format!(
                "dugite_chainsync_headers_followed_total{{check=\"{check}\"}} {count}\n"
            ));
        }

        out.push_str(
            "# HELP dugite_chainsync_headers_refused_total ChainSync headers that were refused \
             and ended their session, by what was wrong with them\n",
        );
        out.push_str("# TYPE dugite_chainsync_headers_refused_total counter\n");
        for ((_, reason), count) in Reason::ALL.iter().zip(&self.chainsync_headers_refused) {
            let count = count.load(Ordering::Relaxed);
            out.push_str(&format!(
                "dugite_chainsync_headers_refused_total{{reason=\"{reason}\"}} {count}\n"
            ));
        }

        // Peer governor target gauges — emitted unconditionally so alert rules
        // can use `absent()` without a "metric not found" guard.
        {
            let active = self.peer_governor_target_active.load(Ordering::Relaxed);
            let established = self
                .peer_governor_target_established
                .load(Ordering::Relaxed);
            let known = self.peer_governor_target_known.load(Ordering::Relaxed);
            let root = self.peer_governor_target_root.load(Ordering::Relaxed);
            let active_big = self.peer_governor_target_active_big.load(Ordering::Relaxed);
            let established_big = self
                .peer_governor_target_established_big
                .load(Ordering::Relaxed);
            let known_big = self.peer_governor_target_known_big.load(Ordering::Relaxed);
            out.push_str(
                "# HELP dugite_peer_governor_target Peer governor target counts by name\n",
            );
            out.push_str("# TYPE dugite_peer_governor_target gauge\n");
            out.push_str(&format!(
                "dugite_peer_governor_target{{name=\"active\"}} {active}\n"
            ));
            out.push_str(&format!(
                "dugite_peer_governor_target{{name=\"established\"}} {established}\n"
            ));
            out.push_str(&format!(
                "dugite_peer_governor_target{{name=\"known\"}} {known}\n"
            ));
            out.push_str(&format!(
                "dugite_peer_governor_target{{name=\"root\"}} {root}\n"
            ));
            out.push_str(&format!(
                "dugite_peer_governor_target{{name=\"active_big\"}} {active_big}\n"
            ));
            out.push_str(&format!(
                "dugite_peer_governor_target{{name=\"established_big\"}} {established_big}\n"
            ));
            out.push_str(&format!(
                "dugite_peer_governor_target{{name=\"known_big\"}} {known_big}\n"
            ));
        }

        // Histograms
        out.push_str(&self.forge_check_delay_ms.to_prometheus(
            "dugite_forge_check_delay_ms",
            "Time from the beginning of a slot to its leadership check, in milliseconds",
        ));
        out.push_str(&self.peer_handshake_rtt_ms.to_prometheus(
            "dugite_peer_handshake_rtt_ms",
            "Peer handshake round-trip time in milliseconds",
        ));
        out.push_str(&self.peer_block_fetch_range_ms.to_prometheus(
            "dugite_peer_block_fetch_range_ms",
            "Per-range BlockFetch latency in milliseconds (one range streams up \
             to MAX_BLOCKS_PER_FETCH blocks on a single round-trip)",
        ));

        // The KES periods of the forging key. A node without one exports none of them.
        let kes = self.kes.get();
        if let Some(kes) = &kes {
            for (name, help, value) in [
                (
                    "dugite_kes_current_period",
                    "The KES period of the current slot",
                    kes.current,
                ),
                (
                    "dugite_kes_remaining_periods",
                    "KES periods until the forging key expires; 0 when it has, or is not valid yet",
                    kes.remaining,
                ),
                (
                    "dugite_opcert_start_kes_period",
                    "The KES period the operational certificate starts in",
                    kes.start,
                ),
                (
                    "dugite_opcert_expiry_kes_period",
                    "The first KES period in which the forging key can sign no more",
                    kes.expiry,
                ),
            ] {
                out.push_str(&format!(
                    "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}\n"
                ));
            }
        }

        // Current peer RTT gauges (from KeepAlive EWMA, not cumulative histogram).
        let rtt_avg = f64::from_bits(self.peer_rtt_avg_ms.load(Ordering::Relaxed));
        let rtt_min = f64::from_bits(self.peer_rtt_min_ms.load(Ordering::Relaxed));
        let rtt_max = f64::from_bits(self.peer_rtt_max_ms.load(Ordering::Relaxed));
        out.push_str(
            "# HELP dugite_peer_rtt_avg_ms Current average peer RTT in milliseconds (EWMA)\n",
        );
        out.push_str("# TYPE dugite_peer_rtt_avg_ms gauge\n");
        out.push_str(&format!("dugite_peer_rtt_avg_ms {rtt_avg:.1}\n"));
        out.push_str(
            "# HELP dugite_peer_rtt_min_ms Current minimum peer RTT in milliseconds (EWMA)\n",
        );
        out.push_str("# TYPE dugite_peer_rtt_min_ms gauge\n");
        out.push_str(&format!("dugite_peer_rtt_min_ms {rtt_min:.1}\n"));
        out.push_str(
            "# HELP dugite_peer_rtt_max_ms Current maximum peer RTT in milliseconds (EWMA)\n",
        );
        out.push_str("# TYPE dugite_peer_rtt_max_ms gauge\n");
        out.push_str(&format!("dugite_peer_rtt_max_ms {rtt_max:.1}\n"));

        // Per-band RTT gauges — counts of currently-connected peers (warm/hot
        // with a KeepAlive measurement) bucketed by EWMA RTT.  Refreshed on
        // every KeepAlive pong; peers that disconnect drop out automatically.
        let band_0_50 = self.peer_rtt_band_0_50.load(Ordering::Relaxed);
        let band_50_100 = self.peer_rtt_band_50_100.load(Ordering::Relaxed);
        let band_100_200 = self.peer_rtt_band_100_200.load(Ordering::Relaxed);
        let band_200_plus = self.peer_rtt_band_200_plus.load(Ordering::Relaxed);
        let rtt_samples = self.peer_rtt_samples.load(Ordering::Relaxed);
        out.push_str("# HELP dugite_peer_rtt_band_0_50 Connected peers with EWMA RTT < 50ms\n");
        out.push_str("# TYPE dugite_peer_rtt_band_0_50 gauge\n");
        out.push_str(&format!("dugite_peer_rtt_band_0_50 {band_0_50}\n"));
        out.push_str(
            "# HELP dugite_peer_rtt_band_50_100 Connected peers with EWMA RTT in [50,100)ms\n",
        );
        out.push_str("# TYPE dugite_peer_rtt_band_50_100 gauge\n");
        out.push_str(&format!("dugite_peer_rtt_band_50_100 {band_50_100}\n"));
        out.push_str(
            "# HELP dugite_peer_rtt_band_100_200 Connected peers with EWMA RTT in [100,200)ms\n",
        );
        out.push_str("# TYPE dugite_peer_rtt_band_100_200 gauge\n");
        out.push_str(&format!("dugite_peer_rtt_band_100_200 {band_100_200}\n"));
        out.push_str(
            "# HELP dugite_peer_rtt_band_200_plus Connected peers with EWMA RTT >= 200ms\n",
        );
        out.push_str("# TYPE dugite_peer_rtt_band_200_plus gauge\n");
        out.push_str(&format!("dugite_peer_rtt_band_200_plus {band_200_plus}\n"));
        out.push_str(
            "# HELP dugite_peer_rtt_samples Number of connected peers with at least one RTT sample\n",
        );
        out.push_str("# TYPE dugite_peer_rtt_samples gauge\n");
        out.push_str(&format!("dugite_peer_rtt_samples {rtt_samples}\n"));

        // cardano-node compatibility aliases.
        //
        // When --compat-metrics is set, emit a second set of metric lines using
        // the `cardano_node_metrics_*` naming convention.  This allows operators
        // to reuse existing cardano-node Grafana dashboards without modification.
        //
        // Naming rules follow the cardano-node EKG metric export convention:
        //   - Integer gauges use the `_int` suffix.
        //   - The density metric is a real-valued fraction in [0, 1].
        //   - forge metrics use the full EKG path as the metric name.
        //
        // NOTE: We emit only GAUGE lines (no # TYPE or # HELP declarations) for
        // the compat names because Prometheus rejects duplicate TYPE declarations
        // when the same name appears twice, and the compat names are aliases, not
        // independent metrics.  Prometheus will infer the type as "untyped" for
        // lines without a TYPE header, which is harmless for dashboard queries.
        if self.compat_metrics.load(Ordering::Relaxed) {
            // slotNum_int — current slot number
            out.push_str(&format!(
                "cardano_node_metrics_slotNum_int {}\n",
                self.slot_number.load(Ordering::Relaxed)
            ));

            // blockNum_int — current block number
            out.push_str(&format!(
                "cardano_node_metrics_blockNum_int {}\n",
                self.block_number.load(Ordering::Relaxed)
            ));

            // epoch_int — current epoch number
            out.push_str(&format!(
                "cardano_node_metrics_epoch_int {}\n",
                self.epoch_number.load(Ordering::Relaxed)
            ));

            // connectedPeers_int — total connected peers
            out.push_str(&format!(
                "cardano_node_metrics_connectedPeers_int {}\n",
                self.peers_connected.load(Ordering::Relaxed)
            ));

            // utxoSize_int — UTxO set size
            out.push_str(&format!(
                "cardano_node_metrics_utxoSize_int {}\n",
                self.utxo_count.load(Ordering::Relaxed)
            ));

            // txsInMempool_int — mempool transaction count
            out.push_str(&format!(
                "cardano_node_metrics_txsInMempool_int {}\n",
                self.mempool_tx_count.load(Ordering::Relaxed)
            ));

            // mempoolBytes_int — mempool size in bytes
            out.push_str(&format!(
                "cardano_node_metrics_mempoolBytes_int {}\n",
                self.mempool_bytes.load(Ordering::Relaxed)
            ));

            // Forge_forge_adopted_int — blocks forged and adopted
            out.push_str(&format!(
                "cardano_node_metrics_Forge_forge_adopted_int {}\n",
                self.blocks_forged.load(Ordering::Relaxed)
            ));

            // The forge state info of cardano-node (ouroboros-consensus 5.5.0.0,
            // `Tracing/KESInfo.hs` L202-211, four `IntM`), on a block producer only. For a
            // key that cannot sign, cardano-node gives 0 for the current period and for the
            // periods left (`Tracing/Consensus.hs` L1646-1662).
            if let Some(kes) = &kes {
                let current = if kes.usable() { kes.current } else { 0 };
                for (name, value) in [
                    ("operationalCertificateStartKESPeriod", kes.start),
                    ("operationalCertificateExpiryKESPeriod", kes.expiry),
                    ("currentKESPeriod", current),
                    ("remainingKESPeriods", kes.remaining),
                ] {
                    out.push_str(&format!("cardano_node_metrics_{name}_int {value}\n"));
                }
            }

            // density_real — chain density as a fraction in [0, 1].
            //
            // dugite stores sync progress as (percentage * 100), i.e. 0–10000
            // for 0%–100%.  Divide by 10000 to produce the [0, 1] density
            // fraction that cardano-node's EKG dashboard panel expects.
            let density = self.sync_progress_pct.load(Ordering::Relaxed) as f64 / 10000.0;
            out.push_str(&format!("cardano_node_metrics_density_real {density:.6}\n"));
        }

        out
    }
}

impl Default for NodeMetrics {
    fn default() -> Self {
        Self::new()
    }
}

/// Bind a TCP listener for the metrics HTTP server. `host` is an address or a
/// name, see [`dugite_node::config::resolve_metrics_host`].
///
/// Retries up to `MAX_RETRIES` times (1-second delay between attempts) to
/// tolerate brief port-in-use windows when the node is restarted quickly
/// after a crash (`TIME_WAIT` / previous instance still shutting down).
///
/// Returns the bound listener on success, or the last bind error on failure.
/// Non-retryable errors (permission denied, etc.) are returned immediately.
///
/// This function is separate from `start_metrics_server` so callers that need
/// to fail fast on bind failure (e.g. `--require-metrics`) can call it
/// synchronously before spawning the server loop.
pub async fn bind_metrics_listener(host: &str, port: u16) -> Result<TcpListener, std::io::Error> {
    // An IPv6 address goes into a URL with brackets.
    let addr = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };

    const MAX_RETRIES: u32 = 5;
    const RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(1);

    let mut last_err = None;
    for attempt in 1..=MAX_RETRIES {
        match TcpListener::bind((host, port)).await {
            Ok(l) => {
                info!(
                    url = format_args!("http://{addr}/metrics"),
                    "Metrics server started"
                );
                return Ok(l);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                if attempt < MAX_RETRIES {
                    tracing::warn!(
                        port,
                        attempt,
                        max = MAX_RETRIES,
                        "Metrics port in use, retrying in 1s"
                    );
                    tokio::time::sleep(RETRY_DELAY).await;
                }
                last_err = Some(e);
            }
            Err(e) => {
                // Non-retryable error (permission denied, etc.)
                error!("Failed to start metrics server on {addr}: {e}");
                return Err(e);
            }
        }
    }

    let e = last_err.unwrap();
    error!("Failed to start metrics server on {addr} after {MAX_RETRIES} attempts: {e}");
    Err(e)
}

// The limits of the metrics server. The port is on by default and reachable from
// other hosts, and every connection takes a file descriptor from the node.
// cardano-node's server has the same two connection limits (trace-dispatcher
// 2.13.4 `Prometheus/NetworkRun.hs` L41-50), but refuses the connection that is
// over them. Here the oldest one makes room and none is refused: a Kubernetes
// probe comes through this port, from an address it can share with other traffic,
// and a few clients must not be able to shut it out, or the kubelet restarts a
// healthy node.

/// Connections open at a time.
pub(crate) const MAX_CONNECTIONS: usize = 16;
/// Of these, from one address: so one host does not push out the others.
const MAX_CONNECTIONS_PER_ADDRESS: usize = 5;
/// The time a client has to send its request.
const REQUEST_TIME: Duration = Duration::from_secs(5);
/// The time a client has to take the response.
const RESPONSE_TIME: Duration = Duration::from_secs(10);
/// A connection younger than this, or whose request was complete less than this
/// ago, is not closed for a new one while there is an older one. A probe sends its
/// request right after it connects, but the server may accept several more
/// connections before it reads the request. It is short because it helps only while
/// some connection is older: against fewer than [`MAX_CONNECTIONS`] new ones in
/// this time.
const GRACE: Duration = Duration::from_millis(10);
/// The size of a request, up to the empty line. Prometheus sends a few hundred
/// bytes; a proxy in between can add some.
const MAX_REQUEST_SIZE: usize = 8 * 1024;

/// The open connections, the oldest first.
#[derive(Default)]
struct Connections(parking_lot::Mutex<Vec<Connection>>);

struct Connection {
    id: u64,
    /// The [`limit_key`] of its address.
    address: IpAddr,
    /// Its request is complete.
    answered: bool,
    /// When it was accepted, or when its request was complete.
    since: Instant,
    task: Option<JoinHandle<()>>,
}

impl Connections {
    /// Make sure there is a place for a connection from `address`. Returns the
    /// connection that has to be closed for it, already taken off the list: the
    /// oldest that has not sent its request, or else the oldest, and one within its
    /// [`GRACE`] only if all are. It is one from `address` if that has all it may
    /// have.
    fn make_room(&self, address: IpAddr) -> Option<Connection> {
        let mut open = self.0.lock();
        let from_address = open.iter().filter(|c| c.address == address).count();
        let own = from_address >= MAX_CONNECTIONS_PER_ADDRESS;
        if !own && open.len() < MAX_CONNECTIONS {
            return None;
        }
        // The first of those with the same key is the oldest.
        let (index, _) = open
            .iter()
            .enumerate()
            .filter(|(_, c)| !own || c.address == address)
            .min_by_key(|(_, c)| (c.since.elapsed() < GRACE, c.answered))?;
        Some(open.remove(index))
    }

    /// Note that the request of a connection is complete. `false` if the
    /// connection has just been taken off the list.
    fn begin_response(&self, id: u64) -> bool {
        let mut open = self.0.lock();
        let connection = open.iter_mut().find(|c| c.id == id);
        connection.is_some_and(|c| {
            c.answered = true;
            c.since = Instant::now();
            true
        })
    }
}

/// Takes the connection off the list when its task ends.
struct Place {
    connections: Arc<Connections>,
    id: u64,
}

impl Drop for Place {
    fn drop(&mut self) {
        self.connections.0.lock().retain(|c| c.id != self.id);
    }
}

/// Run the metrics HTTP server accept loop on an already-bound listener.
///
/// Responds to each request with Prometheus-format metrics, health endpoints,
/// etc.  Exits when `shutdown_rx` fires.
///
/// The number of open connections is limited, see [`Connections::make_room`]. A
/// failed `accept` does not end the loop.
pub async fn run_metrics_server(
    listener: TcpListener,
    metrics: Arc<NodeMetrics>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    let respond = move |request: &str| route_request(request, &metrics);
    let stop = async move {
        let _ = shutdown_rx.changed().await;
    };
    serve(listener, respond, stop).await;
    info!("Metrics server shutting down");
}

/// Answer each request on `listener` with what `respond` returns for it, within
/// the limits of the metrics server, until `stop` completes. Gives the listener
/// back, with connections still being answered in tasks of their own.
pub(crate) async fn serve(
    listener: TcpListener,
    respond: impl Fn(&str) -> String + Send + Sync + 'static,
    stop: impl Future<Output = ()>,
) -> TcpListener {
    let connections = Arc::new(Connections::default());
    accept_loop(listener, respond, stop, connections, |peer| peer.ip()).await
}

/// `address_of` gives the address a peer counts as. A test can let connections
/// from one host count as several.
async fn accept_loop(
    listener: TcpListener,
    respond: impl Fn(&str) -> String + Send + Sync + 'static,
    stop: impl Future<Output = ()>,
    connections: Arc<Connections>,
    mut address_of: impl FnMut(SocketAddr) -> IpAddr,
) -> TcpListener {
    let respond = Arc::new(respond);
    let mut stop = std::pin::pin!(stop);
    let mut at_limit = LogLimit::default();
    let mut failures = AcceptFailures::new("metrics");
    let mut next_id = 0;

    loop {
        tokio::select! {
            accept_result = failures.pause_before(listener.accept()) => {
                let (stream, peer) = match accept_result {
                    Ok(conn) => conn,
                    Err(e) => {
                        failures.note(&e);
                        continue;
                    }
                };

                let address = limit_key(address_of(peer));
                if let Some(oldest) = connections.make_room(address) {
                    if let Some(left_out) = at_limit.due() {
                        warn!(
                            %peer,
                            left_out,
                            max = MAX_CONNECTIONS,
                            max_per_address = MAX_CONNECTIONS_PER_ADDRESS,
                            "Too many metrics connections: closing the oldest"
                        );
                    }
                    if let Some(task) = oldest.task {
                        // Its descriptor is free once the task has ended.
                        task.abort();
                        let _ = task.await;
                    }
                }

                next_id += 1;
                let id = next_id;
                connections.0.lock().push(Connection {
                    id,
                    address,
                    answered: false,
                    since: Instant::now(),
                    task: None,
                });
                let place = Place {
                    connections: connections.clone(),
                    id,
                };
                // Spawn a task per connection so one slow scraper cannot block others.
                let respond = respond.clone();
                let task = tokio::spawn(async move {
                    // The place is given back after the connection is closed.
                    let place = place;
                    let begin = || place.connections.begin_response(place.id);
                    handle_metrics_connection(stream, &*respond, begin).await;
                });
                // Not on the list any more if the task has already ended.
                if let Some(c) = connections.0.lock().iter_mut().find(|c| c.id == id) {
                    c.task = Some(task);
                }
            }
            () = &mut stop => return listener,
        }
    }
}

/// Start an HTTP metrics server on the given address and port.
///
/// Convenience wrapper that binds (with retries) then runs the accept loop.
/// Returns an error if the bind phase fails.
///
/// For callers that need to fail fast before spawning (e.g. `--require-metrics`),
/// use [`bind_metrics_listener`] + [`run_metrics_server`] directly.
pub async fn start_metrics_server(
    host: &str,
    port: u16,
    metrics: Arc<NodeMetrics>,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<(), std::io::Error> {
    let listener = bind_metrics_listener(host, port).await?;
    run_metrics_server(listener, metrics, shutdown_rx).await;
    Ok(())
}

/// Read a request up to the empty line that ends its headers, or up to where the
/// client stopped sending. `Err` if it is larger than [`MAX_REQUEST_SIZE`].
async fn read_request(stream: &mut (impl AsyncRead + Unpin)) -> std::io::Result<Vec<u8>> {
    let mut request = Vec::with_capacity(1024);
    let mut stream = stream.take(MAX_REQUEST_SIZE as u64);
    loop {
        // The end can be split over two reads: look at the last bytes again.
        let seen = request.len().saturating_sub(3);
        let read = stream.read_buf(&mut request).await?;
        let new = &request[seen..];
        if new.windows(4).any(|w| w == b"\r\n\r\n") || new.windows(2).any(|w| w == b"\n\n") {
            return Ok(request);
        }
        if request.len() >= MAX_REQUEST_SIZE {
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        if read == 0 {
            return Ok(request);
        }
    }
}

/// Handle a single HTTP request on the metrics server.
///
/// Reads the request, generates the response, and writes it back, each within
/// its time limit, and closes the connection. `begin_response` is called when the
/// request is complete, and says whether to answer it. Called from a spawned task
/// so that one slow or abandoned connection cannot block the accept loop from
/// serving subsequent scrapers.
async fn handle_metrics_connection(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    respond: impl FnOnce(&str) -> String,
    begin_response: impl FnOnce() -> bool,
) {
    let request = tokio::time::timeout(REQUEST_TIME, read_request(&mut stream)).await;
    let response = match request {
        Ok(Ok(request)) if !request.is_empty() => {
            respond(std::str::from_utf8(&request).unwrap_or(""))
        }
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::FileTooLarge => {
            "HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\n\
             Connection: close\r\n\r\n"
                .to_string()
        }
        // Nothing was sent, or not in time.
        _ => return,
    };
    if !begin_response() {
        return;
    }
    let _ = tokio::time::timeout(RESPONSE_TIME, stream.write_all(response.as_bytes())).await;
}

/// The KES periods of a block producer's key, as cardano-node's forge state info gives
/// them (ouroboros-consensus 5.5.0.0, `Tracing/KESInfo.hs` L202-211).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KesPeriods {
    /// The KES period of the slot they were taken in.
    pub current: u64,
    /// The period the operational certificate starts in.
    pub start: u64,
    /// `start` plus the evolutions a key has: from this period on the key signs nothing.
    pub expiry: u64,
    /// `expiry - current`, and 0 where the key cannot sign: from `expiry` on, and before
    /// `start` (cardano-node gives 0 for both, `Tracing/Consensus.hs` L1646-1662).
    pub remaining: u64,
}

impl KesPeriods {
    /// `None` for a network without KES periods (`slotsPerKESPeriod` 0).
    pub fn at(
        slot: u64,
        slots_per_kes_period: u64,
        start: u64,
        max_evolutions: u64,
    ) -> Option<Self> {
        let current = slot.checked_div(slots_per_kes_period)?;
        let expiry = start.saturating_add(max_evolutions);
        let remaining = if current < start {
            0
        } else {
            expiry.saturating_sub(current)
        };
        Some(Self {
            current,
            start,
            expiry,
            remaining,
        })
    }

    /// The key signs in the current period (`InKESRange`, `Protocol/Ledger/HotKey.hs`
    /// L108-118: `start <= current < expiry`).
    pub fn usable(&self) -> bool {
        self.start <= self.current && self.current < self.expiry
    }
}

/// [`KesPeriods`] for the metrics endpoint. Empty until a leadership check sets it, and on
/// a node that has no forging key.
#[derive(Debug, Default)]
pub struct KesGauges {
    periods: std::sync::Mutex<Option<KesPeriods>>,
}

impl KesGauges {
    pub fn set(&self, periods: Option<KesPeriods>) {
        *self.periods.lock().unwrap_or_else(|e| e.into_inner()) = periods;
    }

    pub fn get(&self) -> Option<KesPeriods> {
        *self.periods.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Build an HTTP response string for a given raw request line.
///
/// Extracted so unit tests can exercise the routing logic without binding
/// a TCP socket.
pub fn route_request(request: &str, metrics: &NodeMetrics) -> String {
    if request.starts_with("GET /live") {
        // Kubernetes liveness probe: 200 if event loop is making progress
        // (recent block applied OR within warm-up grace), 503 if wedged.
        let threshold = metrics.liveness_threshold_secs.load(Ordering::Relaxed);
        if metrics.is_alive() {
            let body = format!(r#"{{"alive":true,"threshold_secs":{threshold}}}"#);
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
        } else {
            let last_block_ts = metrics.last_block_received_iso();
            let last_block_json = match &last_block_ts {
                Some(ts) => format!("\"{}\"", ts),
                None => "null".to_string(),
            };
            let body = format!(
                r#"{{"alive":false,"threshold_secs":{threshold},"last_block_received_at":{last_block_json}}}"#
            );
            format!(
                "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
        }
    } else if request.starts_with("GET /ekg") {
        // cardano-node EKG (System.Remote.Monitoring) compatibility endpoint.
        // Returns the nested-object JSON layout that legacy gLiveView / CNTools
        // dashboards expect when polling port 12788.
        let body = metrics.to_ekg_json();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    } else if request.starts_with("GET /ready") {
        // Kubernetes readiness probe: 200 if synced, 503 if not
        if metrics.is_ready() {
            let body = r#"{"ready":true}"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
        } else {
            let sync_pct = metrics.sync_progress_pct.load(Ordering::Relaxed) as f64 / 100.0;
            let body = format!("{{\"ready\":false,\"sync_progress\":{sync_pct:.2}}}");
            format!(
                "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
        }
    } else if request.starts_with("GET /health") {
        let status = metrics.health_status();
        let uptime = metrics.uptime_seconds();
        let slot = metrics.slot_number.load(Ordering::Relaxed);
        let block = metrics.block_number.load(Ordering::Relaxed);
        let epoch = metrics.epoch_number.load(Ordering::Relaxed);
        let sync_pct = metrics.sync_progress_pct.load(Ordering::Relaxed) as f64 / 100.0;
        let peers = metrics.peers_connected.load(Ordering::Relaxed);
        let last_block_ts = metrics.last_block_received_iso();
        let last_block_json = match &last_block_ts {
            Some(ts) => format!("\"{}\"", ts),
            None => "null".to_string(),
        };
        let body = format!(
            "{{\"status\":\"{status}\",\"uptime_seconds\":{uptime},\"slot_number\":{slot},\"block_number\":{block},\"epoch_number\":{epoch},\"sync_progress\":{sync_pct:.2},\"peers_connected\":{peers},\"last_block_received_at\":{last_block_json}}}"
        );
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    } else {
        let body = metrics.to_prometheus();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    }
}

#[cfg(all(test, unix))]
#[path = "metrics_server_tests.rs"]
mod server_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression test for the preprod 2026-05-11 100%-sync display bug.
    /// Block-apply paths used to call `set_sync_progress(100.0)`
    /// unconditionally, making dugite-monitor display 100% while the node
    /// was at <20% of the chain.  The fix routes all block-apply paths
    /// through `refresh_sync_progress` → `compute_sync_progress`.
    #[test]
    fn test_compute_sync_progress_time_based() {
        // Genesis at t=0; "now" at 273_000_000 s (~the chain's wall-clock age).
        let genesis = 0i64;
        let now = 273_000_000_000i64; // ms
                                      // Tip at ~48.8M s into the chain (a Byron slot's wall-clock time):
                                      // 48.8M / 273M ≈ 17.9% — NOT the ~1.3% a raw Byron slot ratio gives.
        let tip = 48_800_000_000i64; // ms
        let pct = compute_sync_progress(tip, genesis, now);
        assert!(
            (17.0..19.0).contains(&pct),
            "expected ~17.9% by wall-clock time, got {pct}"
        );
    }

    #[test]
    fn test_compute_sync_progress_at_tip_and_genesis() {
        let genesis = 1_000i64;
        let now = 273_000_000_000i64;
        // Tip time == now → 100% (we are at the chain tip).
        assert_eq!(compute_sync_progress(now, genesis, now), 100.0);
        // Tip == genesis (no progress yet) → ~0% (the +1/+600 guards leave a
        // negligible residue that renders as "0.00"; cardano-cli's `percentage`
        // behaves identically — it is not exactly 0).
        assert!(compute_sync_progress(genesis, genesis, now) < 0.01);
        // Tip ahead of now (clock skew / just forged) is clamped to 100%.
        assert_eq!(compute_sync_progress(now + 5_000, genesis, now), 100.0);
    }

    #[test]
    fn test_compute_sync_progress_600s_tolerance_snaps_to_100() {
        // Mirrors cardano-cli: when `now - tip <= 600 s` the formula reports
        // exactly 100.00, so an at-tip node (latest block ~20 s old) reads 100%.
        let genesis = 0i64;
        let now = 100_000_000_000i64; // 100M s, expressed in ms
                                      // 300 s behind → inside the 600 s tolerance → 100%.
        assert_eq!(compute_sync_progress(now - 300_000, genesis, now), 100.0);
        // Exactly 600 s behind → boundary → still 100%.
        assert_eq!(compute_sync_progress(now - 600_000, genesis, now), 100.0);
        // 900 s behind → outside the tolerance → strictly below 100%.
        assert!(compute_sync_progress(now - 900_000, genesis, now) < 100.0);
    }

    #[test]
    fn test_record_advertised_peer_tip_is_monotonic() {
        let metrics = NodeMetrics::new();
        assert_eq!(metrics.max_advertised_peer_tip_untrusted(), 0);
        metrics.record_advertised_peer_tip(1_000);
        assert_eq!(metrics.max_advertised_peer_tip_untrusted(), 1_000);
        // Later peer reports a smaller tip → ignored (monotonic).
        metrics.record_advertised_peer_tip(500);
        assert_eq!(metrics.max_advertised_peer_tip_untrusted(), 1_000);
        // Larger tip wins.
        metrics.record_advertised_peer_tip(2_500);
        assert_eq!(metrics.max_advertised_peer_tip_untrusted(), 2_500);
    }

    #[test]
    fn test_metrics() {
        let metrics = NodeMetrics::new();
        assert_eq!(metrics.blocks_applied.load(Ordering::Relaxed), 0);

        metrics.add_blocks_applied(2);
        assert_eq!(metrics.blocks_applied.load(Ordering::Relaxed), 2);

        metrics.set_slot(12345);
        assert_eq!(metrics.slot_number.load(Ordering::Relaxed), 12345);
    }

    #[test]
    fn test_prometheus_output() {
        let metrics = NodeMetrics::new();
        metrics.set_slot(99999);
        metrics.set_epoch(42);
        metrics.add_blocks_applied(100);

        let output = metrics.to_prometheus();
        assert!(output.contains("dugite_slot_number 99999"));
        assert!(output.contains("dugite_epoch_number 42"));
        assert!(output.contains("dugite_blocks_applied_total 100"));
        assert!(output.contains("# HELP"));
        // Verify correct metric types
        assert!(output.contains("# TYPE dugite_blocks_applied_total counter"));
        assert!(output.contains("# TYPE dugite_slot_number gauge"));
        assert!(output.contains("# TYPE dugite_chainsync_rollback_messages_total counter"));
        assert!(output.contains("# TYPE dugite_ledger_reorg_total counter"));
        assert!(output.contains("# TYPE dugite_peers_connected gauge"));
    }

    // --- Liveness probe tests ---

    #[test]
    fn test_is_alive_warmup_grace_when_no_block_received() {
        // Fresh node, no block yet → alive (within warm-up grace window).
        let metrics = NodeMetrics::new();
        metrics
            .liveness_threshold_secs
            .store(600, Ordering::Relaxed);
        assert!(metrics.is_alive());
    }

    #[test]
    fn test_is_alive_disabled_with_zero_threshold() {
        let metrics = NodeMetrics::new();
        metrics.liveness_threshold_secs.store(0, Ordering::Relaxed);
        // Even with a very stale "last block" timestamp, threshold=0 → always alive.
        metrics.last_block_received_at.store(1, Ordering::Relaxed);
        assert!(metrics.is_alive());
    }

    #[test]
    fn test_is_alive_recent_block() {
        let metrics = NodeMetrics::new();
        metrics
            .liveness_threshold_secs
            .store(600, Ordering::Relaxed);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        metrics
            .last_block_received_at
            .store(now_ms, Ordering::Relaxed);
        assert!(metrics.is_alive());
    }

    #[test]
    fn test_is_alive_stale_block_after_threshold() {
        let metrics = NodeMetrics::new();
        metrics.liveness_threshold_secs.store(60, Ordering::Relaxed);
        // Pretend last block arrived 10 minutes ago.
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let ten_min_ago = now_ms.saturating_sub(600_000);
        metrics
            .last_block_received_at
            .store(ten_min_ago, Ordering::Relaxed);
        assert!(!metrics.is_alive());
    }

    #[test]
    fn test_live_route_returns_200_when_alive() {
        let metrics = NodeMetrics::new();
        metrics
            .liveness_threshold_secs
            .store(600, Ordering::Relaxed);
        let resp = route_request("GET /live HTTP/1.1\r\n\r\n", &metrics);
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "got: {resp}");
        assert!(resp.contains("\"alive\":true"));
        assert!(resp.contains("\"threshold_secs\":600"));
    }

    #[test]
    fn test_live_route_returns_503_when_stale() {
        let metrics = NodeMetrics::new();
        metrics.liveness_threshold_secs.store(60, Ordering::Relaxed);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        metrics
            .last_block_received_at
            .store(now_ms.saturating_sub(600_000), Ordering::Relaxed);
        let resp = route_request("GET /live HTTP/1.1\r\n\r\n", &metrics);
        assert!(
            resp.starts_with("HTTP/1.1 503 Service Unavailable"),
            "got: {resp}"
        );
        assert!(resp.contains("\"alive\":false"));
    }

    // --- EKG endpoint tests ---

    #[test]
    fn test_ekg_route_returns_expected_keys() {
        let metrics = NodeMetrics::new();
        metrics.set_slot(12345);
        metrics.set_block_number(678);
        metrics.set_epoch(9);
        metrics.mempool_tx_count.store(7, Ordering::Relaxed);
        metrics.blocks_forged.store(3, Ordering::Relaxed);
        metrics.utxo_count.store(42, Ordering::Relaxed);
        metrics.peers_connected.store(5, Ordering::Relaxed);

        let resp = route_request("GET /ekg HTTP/1.1\r\n\r\n", &metrics);
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert!(resp.contains("application/json"));
        // EKG namespace + key metrics from issue #322
        assert!(resp.contains("\"cardano\""), "missing cardano root");
        assert!(resp.contains("\"slotNum_int\""), "missing slot");
        assert!(resp.contains("\"blockNum_int\""), "missing blockNum");
        assert!(
            resp.contains("\"blocksForgedNum_int\""),
            "missing blocksForgedNum"
        );
        assert!(
            resp.contains("\"txsInMempool_int\""),
            "missing txsInMempool"
        );
        assert!(resp.contains("\"density_real\""), "missing density");
        assert!(resp.contains("\"epoch_int\""), "missing epoch");
        // EKG counter/gauge wrapping
        assert!(
            resp.contains("\"type\":\"g\"") && resp.contains("\"type\":\"c\""),
            "missing EKG type/val wrapping"
        );
        // Values surface (gauge)
        assert!(resp.contains("\"val\":12345"));
        assert!(resp.contains("\"val\":7"));
    }

    #[test]
    fn test_ekg_json_parses_as_valid_json() {
        let metrics = NodeMetrics::new();
        metrics.set_slot(1);
        let body = metrics.to_ekg_json();
        let v: serde_json::Value =
            serde_json::from_str(&body).expect("EKG output must be valid JSON");
        // Navigate to the canonical EKG path used by gLiveView dashboards.
        let slot = &v["cardano"]["node"]["metrics"]["slotNum_int"]["val"];
        assert_eq!(slot.as_u64(), Some(1));
    }

    /// The LSM tree's flush and compaction clocks are on the page, with the value the
    /// tree's module holds and under the names the monitoring page documents.
    #[test]
    fn test_the_utxo_store_timings_are_exported() {
        let docs = include_str!("../../../docs/src/running/monitoring.md");
        let output = NodeMetrics::new().to_prometheus();
        for (name, kind) in [
            ("dugite_utxo_store_flushes_total", "counter"),
            ("dugite_utxo_store_flush_us_total", "counter"),
            ("dugite_utxo_store_compactions_total", "counter"),
            ("dugite_utxo_store_compaction_us_total", "counter"),
            ("dugite_utxo_store_write_stalls_total", "counter"),
            ("dugite_utxo_store_write_stall_us_total", "counter"),
            ("dugite_utxo_store_write_stall_max_us", "gauge"),
            ("dugite_utxo_store_write_stall_last_us", "gauge"),
            ("dugite_utxo_store_flush_max_us", "gauge"),
            ("dugite_utxo_store_flush_last_us", "gauge"),
            ("dugite_utxo_store_compaction_max_us", "gauge"),
            ("dugite_utxo_store_compaction_last_us", "gauge"),
        ] {
            assert!(
                output.contains(&format!("# TYPE {name} {kind}")),
                "{name} is not exported as a {kind}"
            );
            assert!(
                docs.contains(&format!("`{name}`")),
                "{name} is not documented"
            );
        }
        // The page shows what the tree's module counted. Other tests of this process
        // may flush a tree meanwhile, so the count can only have grown.
        let shown = |output: &str| -> u64 {
            output
                .lines()
                .find_map(|line| line.strip_prefix("dugite_utxo_store_flushes_total "))
                .expect("a value line")
                .trim()
                .parse()
                .expect("a number")
        };
        let before = shown(&output);
        dugite_lsm::timing::PROCESS
            .flush
            .record(std::time::Duration::from_micros(7));
        assert!(shown(&NodeMetrics::new().to_prometheus()) > before);
    }

    #[test]
    fn test_compat_metrics_disabled_by_default() {
        // With the default NodeMetrics no compat aliases should appear.
        let metrics = NodeMetrics::new();
        metrics.set_slot(42);
        let output = metrics.to_prometheus();
        assert!(
            !output.contains("cardano_node_metrics_"),
            "compat aliases must not appear when compat_metrics is false"
        );
    }

    #[test]
    fn test_compat_metrics_enabled() {
        let metrics = NodeMetrics::new();
        metrics.set_compat_metrics(true);

        // Set known values so we can assert exact alias output.
        metrics.set_slot(100_000);
        metrics.set_block_number(50_000);
        metrics.set_epoch(410);
        metrics.peers_connected.store(8, Ordering::Relaxed);
        metrics.set_utxo_count(23_000_000);
        metrics.set_mempool_count(7);
        metrics.mempool_bytes.store(14_336, Ordering::Relaxed);
        metrics.blocks_forged.store(3, Ordering::Relaxed);
        // 50% sync stored as 5000 (pct * 100)
        metrics.sync_progress_pct.store(5000, Ordering::Relaxed);

        let output = metrics.to_prometheus();

        // Each alias must be present with the correct value.
        assert!(
            output.contains("cardano_node_metrics_slotNum_int 100000"),
            "slotNum_int alias missing or wrong"
        );
        assert!(
            output.contains("cardano_node_metrics_blockNum_int 50000"),
            "blockNum_int alias missing or wrong"
        );
        assert!(
            output.contains("cardano_node_metrics_epoch_int 410"),
            "epoch_int alias missing or wrong"
        );
        assert!(
            output.contains("cardano_node_metrics_connectedPeers_int 8"),
            "connectedPeers_int alias missing or wrong"
        );
        assert!(
            output.contains("cardano_node_metrics_utxoSize_int 23000000"),
            "utxoSize_int alias missing or wrong"
        );
        assert!(
            output.contains("cardano_node_metrics_txsInMempool_int 7"),
            "txsInMempool_int alias missing or wrong"
        );
        assert!(
            output.contains("cardano_node_metrics_mempoolBytes_int 14336"),
            "mempoolBytes_int alias missing or wrong"
        );
        assert!(
            output.contains("cardano_node_metrics_Forge_forge_adopted_int 3"),
            "Forge_forge_adopted_int alias missing or wrong"
        );
        // 5000 / 10000 = 0.5 density
        assert!(
            output.contains("cardano_node_metrics_density_real 0.500000"),
            "density_real alias missing or wrong"
        );

        // Native dugite metrics must still be present alongside compat aliases.
        assert!(
            output.contains("dugite_slot_number 100000"),
            "native dugite_slot_number must still be present"
        );
    }

    /// A relay has no forging key: it exports no KES period under either name. A producer
    /// exports the four, and under `--compat-metrics` cardano-node's names for them too.
    #[test]
    fn test_kes_periods_are_exported_for_a_producer_only() {
        let docs = include_str!("../../../docs/src/running/monitoring.md");
        let metrics = NodeMetrics::new();
        metrics.set_compat_metrics(true);
        let relay = metrics.to_prometheus();
        assert!(
            !relay.contains("dugite_kes_"),
            "a relay shows no KES period"
        );
        assert!(
            !relay.contains("_kes_period"),
            "a relay shows no KES period"
        );
        assert!(!relay.contains("KESPeriod"), "a relay shows no KES period");
        assert!(relay.contains("# TYPE dugite_forged_blocks_refused_total counter"));
        assert!(relay.contains("dugite_forged_blocks_refused_total 0\n"));
        assert!(docs.contains("`dugite_forged_blocks_refused_total`"));

        // Period 450 of a certificate that starts in 400, with 62 evolutions.
        let kes = KesPeriods::at(450 * 129_600 + 7, 129_600, 400, 62).expect("periods");
        metrics.kes.set(Some(kes));
        let producer = metrics.to_prometheus();
        for (name, value) in [
            ("dugite_kes_current_period", 450),
            ("dugite_kes_remaining_periods", 12),
            ("dugite_opcert_start_kes_period", 400),
            ("dugite_opcert_expiry_kes_period", 462),
        ] {
            assert!(
                producer.contains(&format!("# TYPE {name} gauge\n{name} {value}\n")),
                "{name} is not exported as a gauge of {value}"
            );
            assert!(
                docs.contains(&format!("`{name}`")),
                "{name} is not documented"
            );
        }
        for line in [
            "cardano_node_metrics_operationalCertificateStartKESPeriod_int 400\n",
            "cardano_node_metrics_operationalCertificateExpiryKESPeriod_int 462\n",
            "cardano_node_metrics_currentKESPeriod_int 450\n",
            "cardano_node_metrics_remainingKESPeriods_int 12\n",
        ] {
            assert!(producer.contains(line), "missing: {line}");
        }

        // An expired key: cardano-node gives 0 for the current period and the periods left.
        metrics
            .kes
            .set(KesPeriods::at(462 * 129_600, 129_600, 400, 62));
        let expired = metrics.to_prometheus();
        assert!(expired.contains("dugite_kes_current_period 462\n"));
        assert!(expired.contains("dugite_kes_remaining_periods 0\n"));
        assert!(expired.contains("cardano_node_metrics_currentKESPeriod_int 0\n"));
        assert!(expired.contains("cardano_node_metrics_remainingKESPeriods_int 0\n"));
        assert!(expired
            .contains("cardano_node_metrics_operationalCertificateExpiryKESPeriod_int 462\n"));

        // Without the flag only dugite's own names, and without a key none again.
        metrics.set_compat_metrics(false);
        let native = metrics.to_prometheus();
        assert!(native.contains("dugite_kes_current_period 462\n"));
        assert!(!native.contains("KESPeriod"));
        metrics.kes.set(None);
        assert!(!metrics.to_prometheus().contains("_kes_"));
    }

    #[test]
    fn test_compat_metrics_can_be_toggled() {
        // Verify that set_compat_metrics can be called multiple times and takes effect.
        let metrics = NodeMetrics::new();
        metrics.set_slot(1);

        // Off initially
        let out1 = metrics.to_prometheus();
        assert!(!out1.contains("cardano_node_metrics_"));

        // Enable
        metrics.set_compat_metrics(true);
        let out2 = metrics.to_prometheus();
        assert!(out2.contains("cardano_node_metrics_slotNum_int 1"));

        // Disable again
        metrics.set_compat_metrics(false);
        let out3 = metrics.to_prometheus();
        assert!(!out3.contains("cardano_node_metrics_"));
    }

    #[test]
    fn test_compat_density_real_zero_and_full() {
        let metrics = NodeMetrics::new();
        metrics.set_compat_metrics(true);

        // 0% sync
        metrics.sync_progress_pct.store(0, Ordering::Relaxed);
        let out = metrics.to_prometheus();
        assert!(
            out.contains("cardano_node_metrics_density_real 0.000000"),
            "density_real must be 0.0 at 0% sync"
        );

        // 100% sync stored as 10000
        metrics.sync_progress_pct.store(10000, Ordering::Relaxed);
        let out = metrics.to_prometheus();
        assert!(
            out.contains("cardano_node_metrics_density_real 1.000000"),
            "density_real must be 1.0 at 100% sync"
        );
    }

    #[test]
    fn test_histogram_observe() {
        let h = Histogram::new();
        h.observe(5.0); // → bucket le=5
        h.observe(50.0); // → bucket le=50
        h.observe(500.0); // → bucket le=500

        assert_eq!(h.count.load(Ordering::Relaxed), 3);
        let sum = f64::from_bits(h.sum_bits.load(Ordering::Relaxed));
        assert!((sum - 555.0).abs() < 0.01);

        // Each observation lands in exactly one bucket
        assert_eq!(h.buckets[1].load(Ordering::Relaxed), 1); // le=5.0
        assert_eq!(h.buckets[4].load(Ordering::Relaxed), 1); // le=50.0
        assert_eq!(h.buckets[7].load(Ordering::Relaxed), 1); // le=500.0

        // Verify cumulative output via prometheus format
        let output = h.to_prometheus("test", "test");
        assert!(output.contains("test_bucket{le=\"5\"} 1"));
        assert!(output.contains("test_bucket{le=\"50\"} 2")); // cumulative: 5 + 50
        assert!(output.contains("test_bucket{le=\"500\"} 3")); // cumulative: all three
        assert!(output.contains("test_bucket{le=\"+Inf\"} 3"));
    }

    #[test]
    fn test_histogram_prometheus_format() {
        let h = Histogram::new();
        h.observe(10.0);
        h.observe(100.0);

        let output = h.to_prometheus("test_latency", "Test latency");
        assert!(output.contains("# TYPE test_latency histogram"));
        assert!(output.contains("test_latency_bucket{le=\"10\"} 1"));
        assert!(output.contains("test_latency_bucket{le=\"100\"} 2"));
        assert!(output.contains("test_latency_bucket{le=\"+Inf\"} 2"));
        assert!(output.contains("test_latency_sum 110"));
        assert!(output.contains("test_latency_count 2"));
    }

    #[test]
    fn test_prometheus_output_includes_histograms() {
        let metrics = NodeMetrics::new();
        metrics.record_handshake_rtt(50.0);
        metrics.record_block_fetch_range_latency(25.0);

        let output = metrics.to_prometheus();
        assert!(output.contains("dugite_peer_handshake_rtt_ms_bucket"));
        assert!(output.contains("dugite_peer_block_fetch_range_ms_bucket"));
        assert!(output.contains("dugite_uptime_seconds"));
    }

    #[test]
    fn test_handshake_rtt_records_to_histogram() {
        let metrics = NodeMetrics::new();
        metrics.record_handshake_rtt(42.0);
        metrics.record_handshake_rtt(150.0);
        let output = metrics.to_prometheus();
        assert!(output.contains("dugite_peer_handshake_rtt_ms_count 2"));
        // 42ms lands in le=50 bucket, 150ms lands in le=250 bucket
        assert!(output.contains("peer_handshake_rtt_ms_bucket{le=\"50\"} 1"));
        assert!(output.contains("peer_handshake_rtt_ms_bucket{le=\"250\"} 2"));
    }

    #[test]
    fn test_block_fetch_latency_records_to_histogram() {
        let metrics = NodeMetrics::new();
        metrics.record_block_fetch_range_latency(25.0);
        metrics.record_block_fetch_range_latency(300.0);
        let output = metrics.to_prometheus();
        assert!(output.contains("dugite_peer_block_fetch_range_ms_count 2"));
        assert!(output.contains("peer_block_fetch_range_ms_bucket{le=\"25\"} 1"));
        assert!(output.contains("peer_block_fetch_range_ms_bucket{le=\"500\"} 2"));
    }

    #[test]
    fn test_blockfetch_rx_bytes_and_active_peers_exposed() {
        let metrics = NodeMetrics::new();
        metrics.inc_blockfetch_rx_bytes(4096);
        metrics.inc_blockfetch_active_peers();
        metrics.inc_blockfetch_active_peers();
        metrics.dec_blockfetch_active_peers();
        let output = metrics.to_prometheus();
        assert!(output.contains("dugite_blockfetch_rx_bytes_total 4096"));
        assert!(output.contains("dugite_blockfetch_active_peers 1"));
        // Saturating decrement never wraps below zero.
        metrics.dec_blockfetch_active_peers();
        metrics.dec_blockfetch_active_peers();
        assert!(metrics
            .to_prometheus()
            .contains("dugite_blockfetch_active_peers 0"));
    }

    #[test]
    fn test_prometheus_output_includes_cpu_metrics() {
        // Verify that the two CPU-related metrics are always present in the
        // Prometheus output, even when the measured value is zero (which is the
        // case on platforms without a sampling implementation or immediately
        // after node start before any meaningful CPU has been consumed).
        let metrics = NodeMetrics::new();
        let output = metrics.to_prometheus();

        // Both metrics must be present with correct types.
        assert!(
            output.contains("# TYPE dugite_cpu_percent gauge"),
            "dugite_cpu_percent gauge TYPE declaration missing"
        );
        assert!(
            output.contains("# TYPE dugite_cpu_seconds_total counter"),
            "dugite_cpu_seconds_total counter TYPE declaration missing"
        );
        // The gauge line must exist (value may be 0.000 on first call).
        assert!(
            output.contains("dugite_cpu_percent "),
            "dugite_cpu_percent value line missing"
        );
        assert!(
            output.contains("dugite_cpu_seconds_total "),
            "dugite_cpu_seconds_total value line missing"
        );
        // The resident-memory metric should still be present alongside CPU.
        assert!(output.contains("dugite_mem_resident_bytes "));
    }

    #[test]
    fn test_utxo_backend_info_metric() {
        // Unset: the info metric must be absent (no empty-label line).
        let metrics = NodeMetrics::new();
        assert!(
            !metrics.to_prometheus().contains("dugite_utxo_backend_info"),
            "backend info metric must not be emitted before it is set"
        );

        // LSM backend.
        metrics.set_utxo_backend("lsm");
        let out = metrics.to_prometheus();
        assert!(out.contains("# TYPE dugite_utxo_backend_info gauge"));
        assert!(
            out.contains("dugite_utxo_backend_info{backend=\"lsm\"} 1"),
            "expected lsm backend info line, got:\n{out}"
        );

        // In-memory backend (set-once semantics: last write wins).
        metrics.set_utxo_backend("in-memory");
        let out = metrics.to_prometheus();
        assert!(
            out.contains("dugite_utxo_backend_info{backend=\"in-memory\"} 1"),
            "expected in-memory backend info line, got:\n{out}"
        );
        assert!(
            !out.contains("backend=\"lsm\""),
            "stale lsm label must be replaced"
        );
    }

    #[test]
    fn test_cpu_tracker_cumulative_seconds_non_negative() {
        // After two sample() calls the cumulative CPU seconds must be >= 0.
        let mut tracker = CpuTracker::new();
        let _pct1 = tracker.sample();
        let _pct2 = tracker.sample();
        assert!(
            tracker.cumulative_cpu_secs >= 0.0,
            "cumulative CPU seconds must be non-negative, got {}",
            tracker.cumulative_cpu_secs
        );
    }

    #[test]
    fn test_health_status_healthy() {
        let metrics = NodeMetrics::new();
        // 99.9% = 9990 (stored as pct * 100)
        metrics.sync_progress_pct.store(9990, Ordering::Relaxed);
        assert_eq!(metrics.health_status(), "healthy");

        // Above threshold is also healthy
        metrics.sync_progress_pct.store(10000, Ordering::Relaxed);
        assert_eq!(metrics.health_status(), "healthy");
    }

    #[test]
    fn test_health_status_syncing() {
        let metrics = NodeMetrics::new();
        // 50% sync, recently received a block
        metrics.sync_progress_pct.store(5000, Ordering::Relaxed);
        metrics.record_block_received();
        assert_eq!(metrics.health_status(), "syncing");
    }

    #[test]
    fn test_health_status_stalled() {
        let metrics = NodeMetrics::new();
        // Below 99% and last block was > 5 minutes ago
        metrics.sync_progress_pct.store(5000, Ordering::Relaxed);
        let five_min_ago_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            - (STALLED_THRESHOLD_SECS + 10) * 1000;
        metrics
            .last_block_received_at
            .store(five_min_ago_ms, Ordering::Relaxed);
        assert_eq!(metrics.health_status(), "stalled");
    }

    #[test]
    fn test_health_status_not_stalled_when_synced() {
        let metrics = NodeMetrics::new();
        // Even if last block was long ago, if we're synced we're healthy
        metrics.sync_progress_pct.store(9990, Ordering::Relaxed);
        let old_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            - 600_000; // 10 minutes ago
        metrics
            .last_block_received_at
            .store(old_ms, Ordering::Relaxed);
        assert_eq!(metrics.health_status(), "healthy");
    }

    #[test]
    fn test_readiness_check() {
        let metrics = NodeMetrics::new();

        // Not ready at 0%
        assert!(!metrics.is_ready());

        // Not ready at 99%
        metrics.sync_progress_pct.store(9900, Ordering::Relaxed);
        assert!(!metrics.is_ready());

        // Ready at 99.9%
        metrics.sync_progress_pct.store(9990, Ordering::Relaxed);
        assert!(metrics.is_ready());

        // Ready at 100%
        metrics.sync_progress_pct.store(10000, Ordering::Relaxed);
        assert!(metrics.is_ready());
    }

    #[test]
    fn test_last_block_received_iso() {
        let metrics = NodeMetrics::new();

        // No block received yet
        assert!(metrics.last_block_received_iso().is_none());

        // Record a block
        metrics.record_block_received();
        let iso = metrics.last_block_received_iso();
        assert!(iso.is_some());
        let ts = iso.unwrap();
        // Should be a valid ISO 8601 string containing 'T' and 'Z'
        assert!(ts.contains('T'));
        assert!(ts.contains('Z'));
    }

    #[test]
    fn test_record_block_received_updates_timestamp() {
        let metrics = NodeMetrics::new();
        assert_eq!(metrics.last_block_received_at.load(Ordering::Relaxed), 0);
        let now_ms = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
        };
        // The timestamp is the clock read during the call: bracketed by a read
        // before and after it, however long the call takes.
        let before = now_ms();
        metrics.record_block_received();
        let after = now_ms();
        let ts = metrics.last_block_received_at.load(Ordering::Relaxed);
        assert!(ts > 0);
        assert!(
            (before..=after).contains(&ts),
            "the timestamp {ts} is not the time of the call ({before}..={after})"
        );
    }

    #[test]
    fn test_peer_rtt_gauges_update_and_emit() {
        let metrics = NodeMetrics::new();

        // No latencies — gauges should be zero.
        metrics.update_peer_rtt_gauges(&[]);
        let output = metrics.to_prometheus();
        assert!(output.contains("dugite_peer_rtt_avg_ms 0.0"));
        assert!(output.contains("dugite_peer_rtt_min_ms 0.0"));
        assert!(output.contains("dugite_peer_rtt_max_ms 0.0"));
        assert!(output.contains("dugite_peer_rtt_band_0_50 0\n"));
        assert!(output.contains("dugite_peer_rtt_band_50_100 0\n"));
        assert!(output.contains("dugite_peer_rtt_band_100_200 0\n"));
        assert!(output.contains("dugite_peer_rtt_band_200_plus 0\n"));
        assert!(output.contains("dugite_peer_rtt_samples 0\n"));

        // Two peers with different latencies.
        metrics.update_peer_rtt_gauges(&[40.0, 120.0]);
        let output = metrics.to_prometheus();
        // avg = (40 + 120) / 2 = 80
        assert!(output.contains("dugite_peer_rtt_avg_ms 80.0"));
        assert!(output.contains("dugite_peer_rtt_min_ms 40.0"));
        assert!(output.contains("dugite_peer_rtt_max_ms 120.0"));
        // 40ms → band_0_50; 120ms → band_100_200
        assert!(output.contains("dugite_peer_rtt_band_0_50 1\n"));
        assert!(output.contains("dugite_peer_rtt_band_50_100 0\n"));
        assert!(output.contains("dugite_peer_rtt_band_100_200 1\n"));
        assert!(output.contains("dugite_peer_rtt_band_200_plus 0\n"));
        assert!(output.contains("dugite_peer_rtt_samples 2\n"));

        // Verify bands shrink when peers disconnect (no carry-over).
        metrics.update_peer_rtt_gauges(&[40.0]);
        let output = metrics.to_prometheus();
        assert!(output.contains("dugite_peer_rtt_band_0_50 1\n"));
        assert!(output.contains("dugite_peer_rtt_band_100_200 0\n"));
        assert!(output.contains("dugite_peer_rtt_samples 1\n"));

        // Boundary: exactly 50ms goes into [50,100), exactly 200ms into [200,inf).
        metrics.update_peer_rtt_gauges(&[49.999, 50.0, 99.999, 100.0, 199.999, 200.0]);
        let output = metrics.to_prometheus();
        assert!(output.contains("dugite_peer_rtt_band_0_50 1\n"));
        assert!(output.contains("dugite_peer_rtt_band_50_100 2\n"));
        assert!(output.contains("dugite_peer_rtt_band_100_200 2\n"));
        assert!(output.contains("dugite_peer_rtt_band_200_plus 1\n"));
        assert!(output.contains("dugite_peer_rtt_samples 6\n"));
    }

    // D3/D4: governance gauges must reflect the snapshot immediately —
    // no 5-second delay.  set_governance_snapshot is called unconditionally
    // per block; this test confirms the stored values are visible right away.
    #[test]
    fn test_governance_snapshot_immediate() {
        let metrics = NodeMetrics::new();

        // Verify initial state is zero.
        assert_eq!(metrics.proposal_count.load(Ordering::Relaxed), 0);
        assert_eq!(metrics.drep_count.load(Ordering::Relaxed), 0);
        assert_eq!(metrics.drep_active.load(Ordering::Relaxed), 0);

        // Simulate the snapshot arriving from a block that added proposals and
        // DRep registrations.
        let snap = GovernanceSnapshot {
            delegation_count: 1000,
            treasury_lovelace: 500_000_000,
            reserves_lovelace: 200_000_000,
            pool_count: 3000,
            drep_total: 8920,
            drep_active: 7500,
            drep_registrations_total: 9100,
            vote_delegation_count: 450_000,
            proposal_count: 22,
            committee_hot_count: 7,
            committee_total_count: 8,
            committee_resigned_count: 0,
            committee_no_confidence: false,
            committee_threshold_bps: 6700,
            gov_dormant_epochs: 0,
            constitution_present: true,
            pparam_drep_deposit_lovelace: 500_000_000,
            pparam_drep_activity_epochs: 20,
            pparam_gov_action_deposit_lovelace: 100_000_000_000,
            pparam_gov_action_lifetime_epochs: 6,
            pparam_committee_min_size: 7,
            pparam_committee_max_term_length: 146,
        };
        metrics.set_governance_snapshot(&snap);

        // Gauges must be visible immediately — no delay gate.
        assert_eq!(metrics.proposal_count.load(Ordering::Relaxed), 22);
        assert_eq!(metrics.drep_count.load(Ordering::Relaxed), 8920);
        assert_eq!(metrics.drep_active.load(Ordering::Relaxed), 7500);

        // Prometheus text output must carry the updated values.
        let output = metrics.to_prometheus();
        assert!(output.contains("dugite_proposal_count 22\n"));
        assert!(output.contains("dugite_drep_count 8920\n"));
        assert!(output.contains("dugite_drep_active 7500\n"));
    }

    // Regression: the per-block metric refresh (`post_block_apply_updates`)
    // must keep the pots gauges live at tip, not only during bulk-sync
    // catch-up.  Before the fix, the at-tip apply path called
    // `publish_ledger_view` (which does NOT touch the pots atomics) so
    // `dugite_treasury_lovelace` / `dugite_reserves_lovelace` froze at the
    // last catch-up value and never reflected an epoch-boundary reserves→
    // treasury transfer — making the gauges read one epoch stale at tip and
    // nearly triggering a false reward-divergence investigation on preview
    // epoch 1332→1333.  `set_pots` is the O(1) seam the per-block path uses.
    #[test]
    fn test_set_pots_updates_gauges() {
        let metrics = NodeMetrics::new();
        assert_eq!(metrics.treasury_lovelace.load(Ordering::Relaxed), 0);
        assert_eq!(metrics.reserves_lovelace.load(Ordering::Relaxed), 0);

        // Preview epoch-1333 pots (byte-exact vs Koios) — the values the
        // gauge must show once the boundary block is applied at tip.
        metrics.set_pots(6_820_324_388_335_672, 7_916_699_786_696_095);

        assert_eq!(
            metrics.treasury_lovelace.load(Ordering::Relaxed),
            6_820_324_388_335_672
        );
        assert_eq!(
            metrics.reserves_lovelace.load(Ordering::Relaxed),
            7_916_699_786_696_095
        );

        let output = metrics.to_prometheus();
        assert!(output.contains("dugite_treasury_lovelace 6820324388335672\n"));
        assert!(output.contains("dugite_reserves_lovelace 7916699786696095\n"));
    }

    // D5: dugite_drep_count HELP text must document the active+inactive
    // semantics and point to Koios for DReps-with-delegated-stake.
    #[test]
    fn test_drep_count_help_text() {
        let metrics = NodeMetrics::new();
        let output = metrics.to_prometheus();
        assert!(
            output.contains("active + inactive"),
            "HELP text must mention 'active + inactive' — got: {}",
            output
                .lines()
                .find(|l| l.contains("dugite_drep_count"))
                .unwrap_or("<not found>")
        );
        assert!(
            output.contains("Koios drep_epoch_summary"),
            "HELP text must reference Koios drep_epoch_summary"
        );
    }

    // ── Metrics server bind + serve tests ───────────────────────────────────

    /// Verify that `bind_metrics_listener` binds successfully on a
    /// kernel-assigned port (port 0) and that the listener's local address
    /// is a valid socket with a non-zero port.
    ///
    /// Uses port 0 so the OS picks any free ephemeral port — no hardcoded
    /// port number means this test is safe to run in any CI environment.
    #[tokio::test]
    async fn test_bind_metrics_listener_custom_port_zero() {
        let listener = bind_metrics_listener("127.0.0.1", 0)
            .await
            .expect("bind_metrics_listener(0) must succeed");
        let local_addr = listener
            .local_addr()
            .expect("listener must have a local address");
        assert!(
            local_addr.port() > 0,
            "OS-assigned port must be non-zero, got {local_addr}"
        );
    }

    /// Full round-trip: bind on an OS-assigned port, start the metrics server
    /// in a background task, issue an HTTP GET /metrics request, assert a 200
    /// with the correct Prometheus payload, then shut down cleanly.
    ///
    /// This test validates the entire custom-port path end-to-end: bind →
    /// accept loop → response routing.
    #[tokio::test]
    async fn test_metrics_server_responds_on_custom_port() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        let metrics = Arc::new(NodeMetrics::new());
        metrics.set_slot(42_000);

        // Bind on an OS-assigned port so this test never collides with a node.
        let listener = bind_metrics_listener("127.0.0.1", 0)
            .await
            .expect("bind must succeed");
        let bound_port = listener.local_addr().expect("local_addr").port();

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let metrics_clone = metrics.clone();
        let server_handle = tokio::spawn(async move {
            run_metrics_server(listener, metrics_clone, shutdown_rx).await;
        });

        // Give the accept loop a moment to start.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        // Issue a minimal HTTP GET request and read the full response.
        let mut stream = TcpStream::connect(format!("127.0.0.1:{bound_port}"))
            .await
            .expect("connect must succeed");
        stream
            .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("write must succeed");

        let mut response = Vec::new();
        let _ = stream.read_to_end(&mut response).await;
        let response_str = String::from_utf8_lossy(&response);

        assert!(
            response_str.starts_with("HTTP/1.1 200 OK"),
            "expected 200 OK, got: {}",
            &response_str[..response_str.len().min(100)]
        );
        assert!(
            response_str.contains("dugite_slot_number 42000"),
            "expected slot metric in response"
        );
        assert!(
            response_str.contains("text/plain"),
            "expected Prometheus content-type"
        );

        // Shut down the server task cleanly.
        shutdown_tx.send(true).ok();
        let _ = server_handle.await;
    }

    // ── Port-collision guard ────────────────────────────────────────────────
    //
    // Verify that all dugite_* metric names are present in the Prometheus
    // output, confirming that the namespace does not accidentally use the
    // cardano_node_* prefix (which would collide with cardano-node when
    // compat-metrics is not enabled).  Also documents the port convention:
    //   Dugite relay   → 12796  (config/{preview,preprod,mainnet}/config.json)
    //   Dugite BP      → 12797  (config/bp-pair/dugite-bp.config.json)
    //   cardano-node   → 12798  (Haskell default; never used by dugite)

    #[test]
    fn test_prometheus_output_uses_dugite_namespace() {
        // The default metrics output must use dugite_* names, not cardano_*.
        // When --compat-metrics is NOT set, zero cardano_node_metrics_* lines
        // should appear.  This ensures that co-located cardano-node (12798)
        // and dugite-node (12796/12797) have distinct metric namespaces and
        // curl http://127.0.0.1:12796/metrics never returns cn metrics.
        let metrics = NodeMetrics::new();
        metrics.set_slot(999);
        metrics
            .blocks_forged
            .store(3, std::sync::atomic::Ordering::Relaxed);

        let output = metrics.to_prometheus();

        // Must have dugite_* names.
        assert!(
            output.contains("dugite_slot_number 999"),
            "dugite_slot_number must be present in default output"
        );
        assert!(
            output.contains("dugite_blocks_forged_total 3"),
            "dugite_blocks_forged_total must be present"
        );

        // Must NOT have cardano_node_metrics_* lines when compat_metrics is off.
        assert!(
            !metrics
                .compat_metrics
                .load(std::sync::atomic::Ordering::Relaxed),
            "compat_metrics must be false by default"
        );
        assert!(
            !output.contains("cardano_node_metrics_"),
            "cardano_node_metrics_* lines must not appear unless --compat-metrics is set"
        );
    }
}
