//! Epoch transition handling: snapshot policy, ledger snapshot save/load/prune,
//! and the Shelley transition epoch lookup used to correctly compute slot numbers
//! on networks that started with a Byron era.

use std::path::PathBuf;
use tracing::{debug, error, warn};

use super::Node;

// ─── Shelley transition epoch ────────────────────────────────────────────────

/// Return the number of Byron epochs before the Shelley hard fork for known
/// Cardano networks, identified by network magic. `None` for any other network.
///
/// Based on CNCLI's `guess_shelley_transition_epoch`.
pub fn shelley_transition_epoch_for_magic(network_magic: u64) -> Option<u64> {
    match network_magic {
        764824073 => Some(208), // mainnet
        1 => Some(4),           // preprod
        2 => Some(0),           // preview (no Byron era)
        4 => Some(0),           // sanchonet
        141 => Some(2),         // guild
        _ => None,
    }
}

/// The epoch in which the Shelley era starts: the configured
/// `TestShelleyHardForkAtEpoch`, else the known one of the network.
///
/// cardano-node 11.2.4 (`Cardano/Node/Protocol/Cardano.hs`) takes the setting, too, and
/// without it `CardanoTriggerHardForkAtDefaultVersion`: the chain starts in Byron and leaves
/// it when a Byron update adopts protocol version 2. The Byron update state is not read
/// here, so on a network that is not known the epoch is not known without the setting.
/// That is an error, and never "no Byron era": every epoch number and slot time would be
/// wrong on a network that has one.
pub fn first_shelley_epoch(
    network_magic: u64,
    triggers: &std::collections::BTreeMap<dugite_primitives::era::Era, u64>,
) -> anyhow::Result<u64> {
    triggers
        .get(&dugite_primitives::era::Era::Shelley)
        .copied()
        .or_else(|| shelley_transition_epoch_for_magic(network_magic))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "The epoch in which the Shelley era starts is not known for the network with \
                 magic {network_magic}. Set \"TestShelleyHardForkAtEpoch\" in the node \
                 configuration: to 0 if the network has no Byron era, otherwise to the epoch \
                 in which it left Byron. Without the setting cardano-node starts such a \
                 network in Byron and finds that epoch in the chain, which this node cannot. \
                 (A configuration with a \"Configuration\" section has it under \"Testing\" \
                 in it.)"
            )
        })
}

/// Refuse an epoch of the Shelley hard fork whose Byron era does not fit in the slot and
/// time arithmetic. The epoch comes from the configuration, so it can be any number.
/// `byron_epoch_length` is 0 without a Byron genesis: then mainnet's counts.
pub fn check_byron_span(
    first_shelley_epoch: u64,
    byron_epoch_length: u64,
    byron_slot_duration_ms: u64,
) -> anyhow::Result<()> {
    let epoch_length = match byron_epoch_length {
        0 => 21_600,
        length => length,
    };
    first_shelley_epoch
        .checked_mul(epoch_length)
        .and_then(|slots| slots.checked_mul(byron_slot_duration_ms.max(1)))
        .filter(|ms| i64::try_from(*ms).is_ok())
        .map(|_| ())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "\"TestShelleyHardForkAtEpoch\" is {first_shelley_epoch} in the node \
                 configuration, which is too large: with Byron epochs of {epoch_length} slots \
                 the start of the Shelley era cannot be represented. Set it to the epoch in \
                 which the network left Byron, or to 0 if it has no Byron era."
            )
        })
}

// ─── Per-network HFC era transition table ────────────────────────────────────

/// Placeholder transition epoch for the preview Dijkstra HFI (PV 12).
///
/// As of 2026-05-12 the preview Dijkstra HardForkInitiation governance action
/// has not been ratified; latest preview block is PV 11 / Conway at epoch 1295
/// (Koios `epoch_block_protocols`). We forward-declare the Dijkstra entry at a
/// clearly-sentinel future epoch so that ledger snapshots already in the
/// Dijkstra era (e.g. a future Mithril snapshot, or a dugite-forged
/// Dijkstra-era snapshot) replay a Conway→Dijkstra transition during HFC
/// era-history reconstruction. `record_era_transition` is also called for
/// real on a per-block basis (`mod.rs` block-apply path) and self-corrects
/// the in-memory state machine on the first observed Dijkstra-era block.
///
/// Chosen value: `9_999_999`. Far beyond any realistic preview epoch
/// (preview epoch_length ≈ 86400 slots ≈ 1 day, so 9.99M epochs ≈ 27,000
/// years), but small enough that `epochs_in_era * epoch_size` cannot overflow
/// `u64` inside `EraHistory::compute_end_bound`. Patch this constant to the
/// observed activation epoch once the HFI ratifies on preview.
pub const PREVIEW_DIJKSTRA_EPOCH_PLACEHOLDER: u64 = 9_999_999;

/// Per-network table of post-Shelley era transitions, in HFC order.
///
/// Each entry is `(target_era, transition_epoch)`: the epoch in which the era's
/// FIRST block lives. The caller replays only those entries whose target era is
/// `<= snapshot_era`, reconstructing the HFC era history when cold-starting from
/// a ledger snapshot. Every entry must lie at or after the Byron to Shelley
/// transition epoch ([`shelley_transition_epoch_for_magic`]); an era cannot start
/// before the one it follows.
///
/// Source of truth (#1238): Koios `era_summaries` (the epoch of the first block
/// of each protocol-version major), cross-checked against the network's genesis
/// timestamps (boundary time = `systemStart` + elapsed slots, equal to the first
/// block time within one slot-leader gap). Haskell's HFC `Summary` has one entry
/// per era and the era's start epoch is the epoch of the fork's enactment, which
/// is the epoch of its first block.
///
/// - Mainnet (764824073): Shelley 208, Allegra 236, Mary 251, Alonzo 290,
///   Babbage 365 (Vasil), Conway 507 (Chang). Pre-Babbage eras used to be folded
///   into the Shelley entry; Haskell reports each as its own `EraSummary`.
/// - Preprod (1): Shelley 4, Allegra 5, Mary 6, Alonzo 7, Babbage 12, Conway 163.
/// - Preview (2): no Byron; Allegra/Mary/Alonzo at epoch 0, Babbage 3, Conway
///   646, Dijkstra at `PREVIEW_DIJKSTRA_EPOCH_PLACEHOLDER` (HFI pending). #465.
/// - Any other network: instant transitions through Conway at the Shelley start. For a
///   network that is not known that is epoch 0 here, and `record_clamped` moves it to the
///   start the history has.
pub fn era_transitions_for_magic(network_magic: u64) -> Vec<(dugite_primitives::era::Era, u64)> {
    use dugite_primitives::era::Era;
    match network_magic {
        764824073 => vec![
            (Era::Allegra, 236),
            (Era::Mary, 251),
            (Era::Alonzo, 290),
            (Era::Babbage, 365),
            (Era::Conway, 507),
            // Dijkstra on mainnet: not yet proposed.
        ],
        1 => vec![
            // Preprod
            (Era::Allegra, 5),
            (Era::Mary, 6),
            (Era::Alonzo, 7),
            (Era::Babbage, 12),
            (Era::Conway, 163),
            // Dijkstra on preprod: not yet proposed.
        ],
        2 => vec![
            // Preview
            (Era::Allegra, 0),
            (Era::Mary, 0),
            (Era::Alonzo, 0),
            (Era::Babbage, 3),
            (Era::Conway, 646),
            (Era::Dijkstra, PREVIEW_DIJKSTRA_EPOCH_PLACEHOLDER),
        ],
        _ => {
            // Generic testnet: instant transitions through Conway, at the epoch
            // the Shelley era itself starts (not before it).
            let start = shelley_transition_epoch_for_magic(network_magic).unwrap_or(0);
            vec![
                (Era::Allegra, start),
                (Era::Mary, start),
                (Era::Alonzo, start),
                (Era::Babbage, start),
                (Era::Conway, start),
            ]
        }
    }
}

/// Every era, in HFC order.
const ERAS_IN_ORDER: [dugite_primitives::era::Era; 8] = {
    use dugite_primitives::era::Era;
    [
        Era::Byron,
        Era::Shelley,
        Era::Allegra,
        Era::Mary,
        Era::Alonzo,
        Era::Babbage,
        Era::Conway,
        Era::Dijkstra,
    ]
};

/// Record `era` at `epoch` (clamped to the current era's start: an era cannot
/// start before the one it follows). An invalid transition is logged, never
/// applied.
fn record_clamped(
    eh: &mut dugite_consensus::era_history::EraHistory,
    era: dugite_primitives::era::Era,
    epoch: u64,
) {
    let epoch = epoch.max(eh.current_era_start_epoch());
    if let Err(e) = eh.record_era_transition(era, epoch) {
        tracing::error!(%era, epoch, "era history: refusing an invalid era transition: {e}");
    }
}

/// Record every era after the history's current one up to `target`, from the
/// per-network table, at an epoch no later than `cap` (the epoch of the
/// transition that follows, when known). An era the table does not know starts
/// at `fallback_epoch`.
fn fill_eras_up_to(
    eh: &mut dugite_consensus::era_history::EraHistory,
    network_magic: u64,
    target: dugite_primitives::era::Era,
    cap: Option<u64>,
    fallback_epoch: u64,
) {
    let table = era_transitions_for_magic(network_magic);
    for era in ERAS_IN_ORDER {
        if era > target || era <= eh.current_era() {
            continue;
        }
        let mut epoch = table
            .iter()
            .find(|(e, _)| *e == era)
            .map_or(fallback_epoch, |(_, epoch)| *epoch);
        if let Some(cap) = cap {
            epoch = epoch.min(cap);
        }
        record_clamped(eh, era, epoch);
    }
}

/// Whether [`reconcile_era_history`] has anything to do: the ledger has applied
/// blocks and is in a later era than the history knows.
pub fn era_history_is_behind(
    eh: &dugite_consensus::era_history::EraHistory,
    ls: &dugite_ledger::state::LedgerState,
) -> bool {
    ls.tip.point != dugite_primitives::block::Point::Origin && ls.era > eh.current_era()
}

/// The era before `era` in HFC order.
fn era_before(era: dugite_primitives::era::Era) -> Option<dugite_primitives::era::Era> {
    let i = ERAS_IN_ORDER.iter().position(|e| *e == era)?;
    i.checked_sub(1).map(|j| ERAS_IN_ORDER[j])
}

/// Bring `eh` up to a ledger in `ledger_era` at `ledger_epoch` whose crossed
/// eras started at `era_starts` (ascending; see `LedgerState::era_starts`).
///
/// Used by BOTH the start-up seeding and the per-apply reconcile, so the two can
/// never disagree (#1323):
/// 1. each persisted start is recorded at its own epoch, after the eras before
///    it, which come from the per-network table and are never later than it;
/// 2. any era still missing up to the ledger's era comes from the table, or
///    starts at `ledger_epoch` when the table does not know it.
///
/// Persisted epochs win over the table: they are what the chain did. Idempotent.
fn bring_history_to_ledger(
    eh: &mut dugite_consensus::era_history::EraHistory,
    network_magic: u64,
    era_starts: &[(
        dugite_primitives::era::Era,
        dugite_primitives::time::EpochNo,
    )],
    ledger_era: dugite_primitives::era::Era,
    ledger_epoch: u64,
) {
    for (era, epoch) in era_starts {
        if *era <= eh.current_era() {
            continue;
        }
        if *era > ledger_era {
            // Starts above the ledger's own era are stale (a rollback regressed
            // the era); the ledger prunes them, never trust them here.
            break;
        }
        if let Some(before) = era_before(*era) {
            fill_eras_up_to(eh, network_magic, before, Some(epoch.0), ledger_epoch);
        }
        record_clamped(eh, *era, epoch.0);
    }
    fill_eras_up_to(eh, network_magic, ledger_era, None, ledger_epoch);
}

/// Bring the HFC era history up to the ledger (#1238).
///
/// The history must name every era the ledger has crossed. Recording only the
/// single `pending_era_transition` of a live apply left it short wherever more
/// than one transition lands between two looks (a startup replay, a rollback
/// re-apply), and wherever the ledger's era moves with NO transition: a genesis
/// ledger carries the `Conway` placeholder era, so a devnet that starts in
/// Conway, or preview, whose first block is Alonzo, never saw Allegra, Mary or
/// Alonzo recorded. See [`bring_history_to_ledger`].
///
/// A ledger with no tip has no era of its own and changes nothing. Idempotent,
/// and cheap when there is nothing to do, so it runs after every apply.
pub fn reconcile_era_history(
    eh: &mut dugite_consensus::era_history::EraHistory,
    network_magic: u64,
    ls: &mut dugite_ledger::state::LedgerState,
) {
    ls.pending_era_transition = None;
    if ls.tip.point == dugite_primitives::block::Point::Origin {
        return;
    }
    bring_history_to_ledger(eh, network_magic, &ls.era_starts, ls.era, ls.epoch.0);
}

/// The HFC era history a node starts with.
///
/// `snapshot_has_tip` says whether the ledger the node starts from has applied
/// any block (a loaded snapshot, a Mithril import). A genesis ledger has not:
/// its `era` is the `Conway` placeholder, and replaying the per-network table up
/// to that placeholder claimed every transition had happened before a single
/// block was applied (#1238). On preprod that table put the transitions before
/// the Shelley start and tripped a debug assertion at startup; on every network
/// it left the history wrong until the real transitions overwrote it. A fresh
/// chain starts as Byron then Shelley, and each later era is recorded when the
/// first block of it applies.
///
/// A loaded ledger carries the epoch each era it crossed into started in
/// (`era_starts`, #1323): those are used as they are, and only eras it never
/// crossed into (the one the chain began in, and its predecessors) come from the
/// per-network table.
///
/// `shelley_start` is the epoch the Shelley era starts in ([`first_shelley_epoch`]).
#[allow(clippy::too_many_arguments)]
pub fn initial_era_history(
    network_magic: u64,
    shelley_start: u64,
    byron_params: dugite_consensus::era_history::EraParams,
    shelley_params: dugite_consensus::era_history::EraParams,
    snapshot_era: dugite_primitives::era::Era,
    snapshot_has_tip: bool,
    era_starts: &[(
        dugite_primitives::era::Era,
        dugite_primitives::time::EpochNo,
    )],
    ledger_epoch: u64,
) -> dugite_consensus::era_history::EraHistory {
    let mut eh = dugite_consensus::era_history::EraHistory::from_genesis(
        byron_params,
        shelley_params,
        shelley_start,
    );
    if !snapshot_has_tip {
        return eh;
    }
    // Issue #465: preview's Dijkstra entry lives in the table so a Dijkstra-era
    // snapshot recovers `current_era() == Dijkstra` before the first Dijkstra
    // block applies.
    bring_history_to_ledger(
        &mut eh,
        network_magic,
        era_starts,
        snapshot_era,
        ledger_epoch,
    );
    eh
}

// ─── Snapshot policy ─────────────────────────────────────────────────────────

/// Snapshot policy matching Haskell cardano-node's `SnapshotPolicy`.
///
/// What is left of it is the retention count and counters nothing asks. The limit on
/// snapshots during a bulk sync is not here: it is `SnapshotMinIntervalBulkSync`, read by
/// the storage background task.
pub struct SnapshotPolicy {
    /// Time between snapshots during normal operation (k * 2 seconds)
    #[allow(dead_code)] // orphaned when the unwired `process_forward_blocks` was deleted
    pub normal_interval: std::time::Duration,
    /// Newest snapshots always kept (`--snapshot-max-retained`). A minimum:
    /// the pruner also keeps the snapshot a restart would start from and every
    /// snapshot newer than it; see `start_point::prune_snapshots`.
    pub max_snapshots: usize,
    /// Last snapshot time
    pub last_snapshot_time: std::time::Instant,
    /// Blocks since last snapshot
    pub blocks_since_snapshot: u64,
}

impl SnapshotPolicy {
    /// Create a new snapshot policy with defaults matching Haskell cardano-node.
    #[allow(dead_code)] // referenced by epoch.rs unit tests
    pub fn new(security_param_k: u64) -> Self {
        SnapshotPolicy {
            normal_interval: std::time::Duration::from_secs(security_param_k * 2),
            max_snapshots: 2,
            last_snapshot_time: std::time::Instant::now(),
            blocks_since_snapshot: 0,
        }
    }

    /// Create with custom parameters (from CLI flags).
    pub fn with_params(security_param_k: u64, max_snapshots: usize) -> Self {
        SnapshotPolicy {
            normal_interval: std::time::Duration::from_secs(security_param_k * 2),
            max_snapshots,
            last_snapshot_time: std::time::Instant::now(),
            blocks_since_snapshot: 0,
        }
    }

    /// Record that blocks have been applied.
    #[allow(dead_code)] // orphaned when the unwired `process_forward_blocks` was deleted
    pub fn record_blocks(&mut self, count: u64) {
        self.blocks_since_snapshot += count;
    }

    /// Check if a snapshot should be taken during normal (at-tip) operation.
    #[allow(dead_code)] // orphaned when the unwired `process_forward_blocks` was deleted
    pub fn should_snapshot_normal(&self) -> bool {
        self.last_snapshot_time.elapsed() >= self.normal_interval
    }

    /// Mark that a snapshot was taken.
    #[allow(dead_code)] // orphaned when the unwired `process_forward_blocks` was deleted
    pub fn snapshot_taken(&mut self) {
        self.last_snapshot_time = std::time::Instant::now();
        self.blocks_since_snapshot = 0;
    }
}

// ─── Snapshot helpers ────────────────────────────────────────────────────────

/// Map the storage-layer UTxO backend onto the snapshot backend tag written
/// into each snapshot's `.meta.json` sidecar (mirrors Haskell's
/// `SnapshotBackend` / `UTxOHD{Mem,LSM}Snapshot`).
pub(crate) fn snapshot_backend_of(
    backend: dugite_storage::UtxoBackend,
) -> dugite_ledger::SnapshotBackend {
    match backend {
        dugite_storage::UtxoBackend::Lsm => dugite_ledger::SnapshotBackend::DugiteLsm,
        dugite_storage::UtxoBackend::InMemory => dugite_ledger::SnapshotBackend::DugiteMem,
    }
}

/// Derive the snapshot backend tag from a live ledger state's *actual* UTxO
/// store attachment (LSM store attached ⇒ `dugite-lsm`, else `dugite-mem`).
/// This reflects the true runtime backend rather than the configured one and
/// matches the rule `LedgerState::save_snapshot` applies internally.
pub(crate) fn snapshot_backend_for_ledger(
    ls: &dugite_ledger::LedgerState,
) -> dugite_ledger::SnapshotBackend {
    if ls.utxo.utxo_set.has_store() {
        dugite_ledger::SnapshotBackend::DugiteLsm
    } else {
        dugite_ledger::SnapshotBackend::DugiteMem
    }
}

/// Update `latest_path` to reference the same inode as `epoch_path` via a
/// hardlink (issue #648).
///
/// Replaces the previous `fs::copy(epoch, latest)` which wrote the same
/// ~100 MB – 1 GB of ledger state to disk twice per snapshot AND held the
/// global `RwLock<LedgerState>` write lock for the duration of the copy.
///
/// Atomicity / crash-safety:
/// - `remove_file` + `hard_link` is not a single syscall, but the only
///   reader of `latest.bin` is the startup path (`load_snapshot`), and the
///   only writer is the (serialised) snapshot task — no concurrent-reader
///   window exists.
/// - If the process crashes between the two calls, `latest.bin` may be
///   missing on restart. `find_best_snapshot_for_rollback` then enumerates
///   `ledger-snapshot-epoch*.bin` and uses the most recent canonical one —
///   the existing fallback path.
/// - On a fresh database where `latest.bin` doesn't yet exist, the
///   `remove_file` returns `NotFound` and we ignore it.
///
/// Filesystem requirement: `hard_link` requires both paths on the same
/// filesystem; trivially satisfied because both live under `database_path`.
pub(crate) fn link_latest_snapshot(
    epoch_path: &std::path::Path,
    latest_path: &std::path::Path,
) -> std::io::Result<()> {
    // Its sidecar goes before it, or a crash, or a snapshot without a sidecar, would
    // leave the new link beside the old one's.
    dugite_ledger::SnapshotMeta::remove(latest_path)?;
    // Remove any existing latest.bin first; `hard_link` fails if the target
    // exists. NotFound is benign (first snapshot on a fresh database).
    match std::fs::remove_file(latest_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::fs::hard_link(epoch_path, latest_path)?;

    // Mirror the `.meta.json` sidecar onto the latest hardlink so the startup
    // load guard reads the backend tag from `ledger-snapshot.bin.meta.json`.
    // Best-effort: a missing source sidecar (pre-meta snapshot) is benign —
    // load falls through to backend inference.
    let epoch_meta = dugite_ledger::SnapshotMeta::sidecar_path(epoch_path);
    if epoch_meta.exists() {
        std::fs::hard_link(
            &epoch_meta,
            dugite_ledger::SnapshotMeta::sidecar_path(latest_path),
        )?;
    }
    Ok(())
}

/// Write a ledger snapshot now, under the name the start-point choice reads,
/// with the UTxO store snapshot that pairs with it saved FIRST (see
/// [`dugite_ledger::LedgerState::save_utxo_snapshot`]), and point
/// `ledger-snapshot.bin` at it. Synchronous: for the replay paths, which
/// hold the ledger and have no snapshot worker. Nothing is pruned.
///
/// When the store snapshot fails, nothing is written, and a failure of the
/// store has stopped the node (see [`Node::halt_on_store_failure`]). A store
/// that is not paired is refused without stopping it.
pub(crate) fn save_snapshot_files(
    ls: &mut dugite_ledger::LedgerState,
    database_path: &std::path::Path,
) -> Result<PathBuf, String> {
    ls.save_utxo_snapshot().map_err(|e| e.to_string())?;
    let slot = ls.tip.point.slot().map(|s| s.0).unwrap_or(0);
    let path = super::start_point::ledger_snapshot_path(database_path, ls.epoch.0, slot);
    ls.save_snapshot(&path)
        .map_err(|e| format!("write ledger snapshot {}: {e}", path.display()))?;
    if let Err(e) = link_latest_snapshot(
        &path,
        &database_path.join(super::start_point::LATEST_SNAPSHOT),
    ) {
        error!("Failed to hardlink latest ledger snapshot: {e}");
    }
    Ok(path)
}

// ─── Node impl: snapshot persistence ─────────────────────────────────────────

impl Node {
    /// Save a ledger state snapshot to the database directory.
    ///
    /// When the UTxO store is backed by LSM (cardano-lsm), this also flushes
    /// the memtable to SST files on disk via `save_utxo_snapshot()`.
    /// cardano-lsm has no WAL — without this flush, all UTxO data is lost
    /// on restart.
    pub async fn save_ledger_snapshot(&self) {
        // A halted ledger is on a tip the chain has left; see `halt_ledger`.
        if self.ledger_halted().is_some() {
            return;
        }
        // Phase A — under the `LedgerState` write lock (issue #649). Keep
        // this short: LSM flush + opcert/diff bookkeeping + cheap clone of
        // the bincode wire view (Arc::clone for the big shared maps).
        // Once the `LedgerStateSnapshot` is constructed it captures a
        // point-in-time consistent view; the lock can be dropped and the
        // CPU + disk-bound write moves to a `spawn_blocking` worker.
        let (snapshot, epoch, slot, utxo_count, backend) = {
            let mut ls = self.ledger_state.write().await;
            let epoch = ls.epoch.0;

            // The opcert counters in `ls.consensus` are the chain-dependent
            // state, written by the ledger apply for every block and rolled
            // back with the ledger; they are persisted as they are. They were
            // once overwritten here from the consensus engine's map, which
            // misses forged and bridged blocks and keeps counters of
            // abandoned forks.

            // Do NOT clear DiffSeq here. `diff_seq` is the k-bounded UTxO
            // rollback window (bounded via `push_bounded(security_param)` in
            // `apply.rs`); the `LedgerSeq` is retained across snapshots too.
            // Clearing only the DiffSeq on every snapshot desynced the two, so
            // any rollback taken right after a periodic snapshot (empty
            // DiffSeq) was forced off `rollback_via_seq`'s fast path onto the
            // snapshot-reload slow path — which stalled a live BP on a routine
            // 1-block fork switch, diverging from the canonical chain. Haskell's
            // LedgerDB V2 snapshots a *local copy* and never touches the
            // in-memory rollback structure; that structure is pruned solely by
            // immutable-tip advancement (`flush_up_to`), never by snapshot
            // writes. Diffs are `#[serde(skip)]` (nothing to persist) and
            // `push_bounded` already caps live memory at k entries.

            // Flush UTxO store to disk FIRST (cardano-lsm has no WAL).
            // MUST stay under the lock: `LsmTree::save_snapshot` takes
            // `&mut self` and concurrent flush is not supported.
            // #767: the LSM flush (memtable→SST + possible compaction) is a
            // multi-second SYNCHRONOUS call held under `ledger_state.write()`.
            // Without `block_in_place` it pins this tokio worker for the whole
            // flush, so the runtime cannot fan out the network/timer tasks onto
            // relief workers — the 5s peer-deactivate timeout then fires and
            // mass-demotes/cancels every hot BlockFetch peer, stalling the apply
            // pipeline (live-apply wedge). Mirror the #653 pattern at
            // apply_block_with_delta.
            if let Err(e) = tokio::task::block_in_place(|| ls.save_utxo_snapshot()) {
                error!("No ledger snapshot saved: {e}");
                self.metrics.inc_utxo_flush_failed();
                return;
            }
            // Half of the save is done: the time limit of the shutdown, the only
            // caller, starts again here.
            self.metrics.record_progress();

            let slot = ls.tip.point.slot().map(|s| s.0).unwrap_or(0);
            let utxo_count = ls.utxo.utxo_set.len();
            // Derive the backend tag from the *actual* runtime store attachment
            // (LSM store attached ⇒ `dugite-lsm`, else `dugite-mem`) — the same
            // rule `LedgerState::save_snapshot` uses internally.
            let backend = snapshot_backend_for_ledger(&ls);
            // Cheap snapshot view: Arc::clone for the big shared maps
            // (delegations, pool_params, reward_accounts, governance,
            // epoch_blocks_by_pool); HashMap::clone for the bounded ones.
            // For the LSM backend `utxo_set` is empty in the snapshot —
            // UTxOs are persisted via the LSM SST flush above.
            let snapshot = dugite_ledger::LedgerStateSnapshot::from(&*ls);
            (snapshot, epoch, slot, utxo_count, backend)
            // ── LOCK RELEASED HERE ──
        };

        let database_path = self.database_path.clone();
        let max_snapshots = self.snapshot_policy.max_snapshots;
        // The start point a restart would use: it and every newer snapshot
        // are kept (see `start_point::prune_snapshots`).
        let keep = self.snapshots_to_keep().await;
        let epoch_path = super::start_point::ledger_snapshot_path(&database_path, epoch, slot);
        let latest_path = database_path.join(super::start_point::LATEST_SNAPSHOT);

        // Phase B — off the tokio worker pool. Bincode walk + hashing +
        // buffered disk write + atomic rename + latest.bin hardlink +
        // prune. None of this needs the ledger lock; running it on a
        // tokio worker would otherwise pin one core for the duration
        // (multi-second on preview/preprod-scale state) and stall every
        // co-scheduled task.
        let join_result = tokio::task::spawn_blocking(move || -> Result<u64, String> {
            let bytes = dugite_ledger::LedgerState::write_snapshot_view_to_path(
                &snapshot,
                &epoch_path,
                backend,
            )
            .map_err(|e| format!("write snapshot: {e}"))?;
            if let Err(e) = link_latest_snapshot(&epoch_path, &latest_path) {
                // Non-fatal: epoch-N snapshot is on disk; startup will
                // enumerate it via `find_best_snapshot_for_rollback` if
                // `latest.bin` is missing.
                error!("Failed to hardlink latest ledger snapshot: {e}");
            }
            super::start_point::prune_snapshots(&database_path, keep.as_ref(), max_snapshots);
            Ok(bytes)
        })
        .await;

        match join_result {
            Ok(Ok(bytes)) => {
                tracing::info!(
                    "Snapshot     saved (epoch={}, {} UTxOs, {:.1} MB)",
                    epoch,
                    utxo_count,
                    bytes as f64 / 1_048_576.0,
                );
            }
            Ok(Err(e)) => error!("Failed to save ledger snapshot: {e}"),
            Err(join_err) => error!("Snapshot task panicked: {join_err}"),
        }
    }

    /// Non-blocking snapshot trigger (issue #695).
    ///
    /// Replaces every at-tip `save_ledger_snapshot().await` call site
    /// on the apply hot path. Phase A (LSM flush + Arc::clone view
    /// build) still holds the ledger write lock briefly — duration
    /// unchanged from `save_ledger_snapshot`'s prep block. Phase B
    /// (bincode walk + atomic rename + prune) is handed off to the
    /// background snapshot worker via a bounded mpsc channel and the
    /// apply path returns immediately.
    ///
    /// ## Returned [`super::snapshot_worker::SnapshotEnqueue`]
    ///
    /// - `Enqueued` — successfully sent to the worker. Caller should
    ///   record the snapshot as taken on its scheduler.
    /// - `Skipped` — worker was busy (channel full) or pre-flight
    ///   capacity check failed. Caller must NOT record the snapshot
    ///   as taken; the scheduler retries on the next block.
    /// - `Closed` — worker shutdown has begun, or the UTxO store failed,
    ///   which stops the node; do not retry.
    pub async fn try_snapshot_async(&self) -> super::snapshot_worker::SnapshotEnqueue {
        use super::snapshot_worker::{has_capacity, SnapshotEnqueue, SnapshotRequest};

        let Some(tx) = self.snapshot_tx.as_ref() else {
            return SnapshotEnqueue::Closed;
        };
        if self.ledger_halted().is_some() {
            return SnapshotEnqueue::Closed;
        }
        // Pre-flight check: avoid the multi-hundred-ms HashMap clones
        // in Phase A when the worker is busy. Without this guard a
        // wedged disk would force every apply path to clone + discard.
        if !has_capacity(tx) {
            self.metrics.inc_snapshot_skipped_busy();
            debug!("snapshot worker busy — skipping (pre-lock)");
            return SnapshotEnqueue::Skipped;
        }

        // The start point a restart would use, decided from the ChainDB
        // BEFORE the ledger write lock (chain_db is always acquired before
        // ledger_state on the apply path). The worker keeps it and every
        // newer snapshot (see `start_point::prune_snapshots`).
        let keep = self.snapshots_to_keep().await;

        // Phase A — under the ledger write lock. LSM flush (sub-second
        // on preview, ~1–2 s on mainnet under churn) + Arc::clone
        // view build (two big stake-credential HashMaps ≈ 350 ms on
        // mainnet, everything else Arc::clone).
        let req = {
            let mut ls = self.ledger_state.write().await;
            // (`ls.consensus.opcert_counters` is persisted as it is: see
            // `save_ledger_snapshot`.)
            // Intentionally NOT clearing `ls.utxo.diff_seq` — it is the
            // k-bounded rollback window and must survive snapshot writes (see
            // `save_ledger_snapshot` for the full rationale). Clearing it here
            // stalled a live BP on a post-snapshot fork-switch rollback.
            // #767: the LSM flush (memtable→SST + possible compaction) is a
            // multi-second SYNCHRONOUS call held under `ledger_state.write()`.
            // Without `block_in_place` it pins this tokio worker for the whole
            // flush, so the runtime cannot fan out the network/timer tasks onto
            // relief workers — the 5s peer-deactivate timeout then fires and
            // mass-demotes/cancels every hot BlockFetch peer, stalling the apply
            // pipeline (live-apply wedge). Mirror the #653 pattern at
            // apply_block_with_delta.
            if let Err(e) = tokio::task::block_in_place(|| ls.save_utxo_snapshot()) {
                // No ledger snapshot without the store snapshot it pairs
                // with. A failure of the store has already halted the node.
                error!("No ledger snapshot saved: {e}");
                self.metrics.inc_utxo_flush_failed();
                return SnapshotEnqueue::Closed;
            }
            SnapshotRequest {
                view: dugite_ledger::LedgerStateSnapshot::from(&*ls),
                epoch: ls.epoch.0,
                slot: ls.tip.point.slot().map(|s| s.0).unwrap_or(0),
                utxo_count: ls.utxo.utxo_set.len(),
                backend: snapshot_backend_for_ledger(&ls),
                keep,
            }
            // ── LOCK RELEASED HERE ──
        };

        match tx.try_send(req) {
            Ok(()) => {
                self.metrics.inc_snapshot_enqueued();
                debug!("snapshot enqueued to worker");
                SnapshotEnqueue::Enqueued
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                // TOCTOU race vs pre-flight; benign — bounded to one
                // view-build worth of work.
                self.metrics.inc_snapshot_skipped_busy();
                debug!("snapshot worker busy — skipping (post-lock)");
                SnapshotEnqueue::Skipped
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                warn!("snapshot worker channel closed — node shutting down");
                SnapshotEnqueue::Closed
            }
        }
    }

    /// The ledger snapshots the pruner must keep. See [`super::start_point`].
    pub(crate) async fn snapshots_to_keep(&self) -> Option<super::start_point::Keep> {
        let db = self.chain_db.read().await;
        super::start_point::current_keep(
            &self.database_path,
            &db,
            self.consensus.security_param,
            self.database_path.join("utxo-store").exists(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_shelley_transition_mainnet() {
        assert_eq!(shelley_transition_epoch_for_magic(764824073), Some(208));
    }

    #[test]
    fn test_shelley_transition_preprod() {
        assert_eq!(shelley_transition_epoch_for_magic(1), Some(4));
    }

    #[test]
    fn test_shelley_transition_preview_no_byron() {
        assert_eq!(shelley_transition_epoch_for_magic(2), Some(0));
    }

    #[test]
    fn test_shelley_transition_sanchonet_no_byron() {
        assert_eq!(shelley_transition_epoch_for_magic(4), Some(0));
    }

    #[test]
    fn an_unknown_network_has_no_shelley_epoch_of_its_own() {
        assert_eq!(shelley_transition_epoch_for_magic(999999), None);
    }

    /// The setting goes before the network, and an unknown network needs it.
    #[test]
    fn the_first_shelley_epoch_is_the_configured_one() {
        use dugite_primitives::era::Era;
        use std::collections::BTreeMap;
        let none = BTreeMap::new();
        let at = |epoch| BTreeMap::from([(Era::Shelley, epoch)]);
        assert_eq!(first_shelley_epoch(1, &none).unwrap(), 4);
        assert_eq!(first_shelley_epoch(1, &at(0)).unwrap(), 0);
        assert_eq!(first_shelley_epoch(999_999, &at(0)).unwrap(), 0);
        assert_eq!(first_shelley_epoch(999_999, &at(2)).unwrap(), 2);
        // Another era's epoch does not tell it.
        for triggers in [none, BTreeMap::from([(Era::Conway, 0)])] {
            let error = first_shelley_epoch(999_999, &triggers)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("magic 999999") && error.contains("TestShelleyHardForkAtEpoch"),
                "{error}"
            );
        }
    }

    /// An epoch whose Byron era does not fit is an error, and one that passes does not
    /// overflow in the era history.
    #[test]
    fn a_shelley_epoch_that_is_too_large_is_an_error() {
        use dugite_consensus::era_history::{EraHistory, EraParams};
        for (epoch, length, slot_ms) in [(208, 21_600, 20_000), (0, 0, 20_000), (208, 0, 20_000)] {
            check_byron_span(epoch, length, slot_ms).unwrap();
        }
        let largest = i64::MAX as u64 / 20_000 / 4_320;
        check_byron_span(largest, 4_320, 20_000).unwrap();
        let params = |epoch_size, slot_length_ms| EraParams {
            epoch_size,
            slot_length_ms,
            safe_zone: 864,
            genesis_window: 864,
        };
        let history =
            EraHistory::from_genesis(params(4_320, 20_000), params(86_400, 1_000), largest);
        assert_eq!(history.entries()[1].start.slot, largest * 4_320);
        for (epoch, length) in [
            (largest + 1, 4_320),
            (u64::MAX, 4_320),
            (u64::MAX, 0),
            // Wraps to 0 slots without the check.
            (1 << 63, 4_320),
        ] {
            let error = check_byron_span(epoch, length, 20_000)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!("\"TestShelleyHardForkAtEpoch\" is {epoch}")),
                "{error}"
            );
        }
    }

    // ── era_transitions_for_magic — #465 regression coverage ──────────────────

    /// Preview (magic 2) must include a Dijkstra entry so that ledger snapshots
    /// taken in the Dijkstra era reconstruct the HFC era history correctly on
    /// cold-start. Issue #465.
    #[test]
    fn test_era_transitions_preview_includes_dijkstra() {
        use dugite_primitives::era::Era;
        let table = era_transitions_for_magic(2);
        let eras: Vec<Era> = table.iter().map(|(e, _)| *e).collect();
        assert!(
            eras.contains(&Era::Dijkstra),
            "preview era table must include Dijkstra (#465): {:?}",
            eras
        );
    }

    /// Preview Babbage/Conway epochs match the Koios-observed boundaries
    /// (Babbage at epoch 3 — Vasil HF on preview; Conway at epoch 646 — Chang
    /// HF on preview, cross-checked via Koios `epoch_block_protocols`).
    #[test]
    fn test_era_transitions_preview_bound_epochs_match_koios() {
        use dugite_primitives::era::Era;
        let table = era_transitions_for_magic(2);
        let babbage = table
            .iter()
            .find(|(e, _)| *e == Era::Babbage)
            .expect("Babbage entry present");
        let conway = table
            .iter()
            .find(|(e, _)| *e == Era::Conway)
            .expect("Conway entry present");
        assert_eq!(
            babbage.1, 3,
            "preview Babbage starts at epoch 3 (Vasil HF on preview)"
        );
        assert_eq!(
            conway.1, 646,
            "preview Conway starts at epoch 646 (Chang HF on preview)"
        );
    }

    /// HFC ordering: each transition's target era must be strictly greater
    /// than the previous one. Regression for #465 (Dijkstra placement after
    /// Conway).
    #[test]
    fn test_era_transitions_preview_hfc_ordered() {
        let table = era_transitions_for_magic(2);
        for w in table.windows(2) {
            assert!(
                w[0].0 < w[1].0,
                "HFC era table must be strictly ascending: {:?} → {:?}",
                w[0],
                w[1]
            );
        }
    }

    /// Replaying the preview table against a Dijkstra-era snapshot must leave
    /// `EraHistory::current_era() == Dijkstra` immediately, before any block
    /// applies. This is the issue-#465 acceptance check.
    #[test]
    fn test_dijkstra_preview_snapshot_recovers_current_era() {
        use dugite_consensus::era_history::{EraHistory, EraParams};
        use dugite_primitives::era::Era;

        let params = EraParams {
            epoch_size: 86400,
            slot_length_ms: 1000,
            safe_zone: 129600,
            genesis_window: 25_920,
        };
        let mut eh = EraHistory::from_genesis(params.clone(), params, 0);

        let snapshot_era = Era::Dijkstra;
        for (era, epoch) in era_transitions_for_magic(2) {
            if snapshot_era >= era && eh.current_era() < era {
                eh.record_era_transition(era, epoch)
                    .expect("valid transition");
            }
        }

        assert_eq!(
            eh.current_era(),
            Era::Dijkstra,
            "snapshot_era=Dijkstra must produce EraHistory::current_era()=Dijkstra"
        );
        // Byron + Shelley + Allegra + Mary + Alonzo + Babbage + Conway + Dijkstra = 8
        assert_eq!(eh.len(), 8, "all eras through Dijkstra must be present");
    }

    /// Sanity: a Conway-era snapshot on preview must NOT pull in Dijkstra,
    /// even though Dijkstra is in the table.
    #[test]
    fn test_conway_preview_snapshot_does_not_record_dijkstra() {
        use dugite_consensus::era_history::{EraHistory, EraParams};
        use dugite_primitives::era::Era;

        let params = EraParams {
            epoch_size: 86400,
            slot_length_ms: 1000,
            safe_zone: 129600,
            genesis_window: 25_920,
        };
        let mut eh = EraHistory::from_genesis(params.clone(), params, 0);

        let snapshot_era = Era::Conway;
        for (era, epoch) in era_transitions_for_magic(2) {
            if snapshot_era >= era && eh.current_era() < era {
                eh.record_era_transition(era, epoch)
                    .expect("valid transition");
            }
        }

        assert_eq!(eh.current_era(), Era::Conway);
        assert!(
            !eh.entries().iter().any(|e| e.era == Era::Dijkstra),
            "Conway-era snapshot must not record a Dijkstra transition"
        );
    }

    // ── #1238: the era history against the real chains ──────────────────────

    use dugite_consensus::era_history::EraParams;
    use dugite_primitives::era::Era;

    /// One network's real shape and the era boundaries Koios `era_summaries`
    /// reports (epoch and first-block time of the first block of each era's
    /// first protocol-version major; fetched 2026-11-30).
    struct Chain {
        magic: u64,
        system_start: u64,
        byron_epoch_slots: u64,
        byron_slot_ms: u64,
        shelley_epoch_slots: u64,
        k: u64,
        /// Byron to Shelley epoch.
        shelley_epoch: u64,
        /// `(era, epoch, Koios first_block_time)`, Shelley onwards. `None` when
        /// Koios has no row (the era is instant at the Shelley start).
        eras: &'static [(Era, u64, Option<u64>)],
    }

    const PREPROD: Chain = Chain {
        magic: 1,
        system_start: 1_654_041_600,
        byron_epoch_slots: 21_600,
        byron_slot_ms: 20_000,
        shelley_epoch_slots: 432_000,
        k: 2160,
        shelley_epoch: 4,
        eras: &[
            (Era::Shelley, 4, Some(1_655_769_600)),
            (Era::Allegra, 5, Some(1_656_201_600)),
            (Era::Mary, 6, Some(1_656_633_610)),
            (Era::Alonzo, 7, Some(1_657_065_622)),
            (Era::Babbage, 12, Some(1_659_225_624)),
            (Era::Conway, 163, Some(1_724_457_613)),
        ],
    };

    const MAINNET: Chain = Chain {
        magic: 764_824_073,
        system_start: 1_506_203_091,
        byron_epoch_slots: 21_600,
        byron_slot_ms: 20_000,
        shelley_epoch_slots: 432_000,
        k: 2160,
        shelley_epoch: 208,
        eras: &[
            (Era::Shelley, 208, Some(1_596_059_091)),
            (Era::Allegra, 236, Some(1_608_155_091)),
            (Era::Mary, 251, Some(1_614_635_091)),
            (Era::Alonzo, 290, Some(1_631_483_266)),
            (Era::Babbage, 365, Some(1_663_883_187)),
            (Era::Conway, 507, Some(1_725_227_146)),
        ],
    };

    const PREVIEW: Chain = Chain {
        magic: 2,
        system_start: 1_666_656_000,
        byron_epoch_slots: 4320,
        byron_slot_ms: 1000,
        shelley_epoch_slots: 86_400,
        k: 432,
        shelley_epoch: 0,
        eras: &[
            (Era::Shelley, 0, None),
            (Era::Allegra, 0, None),
            (Era::Mary, 0, None),
            (Era::Alonzo, 0, Some(1_666_656_000)),
            (Era::Babbage, 3, Some(1_666_915_215)),
            (Era::Conway, 646, Some(1_722_470_440)),
        ],
    };

    fn params(c: &Chain) -> (EraParams, EraParams) {
        let sw = dugite_consensus::stability_window_slots(c.k, (1, 20));
        (
            EraParams {
                epoch_size: c.byron_epoch_slots,
                slot_length_ms: c.byron_slot_ms,
                safe_zone: c.k * 2,
                genesis_window: c.k * 2,
            },
            EraParams {
                epoch_size: c.shelley_epoch_slots,
                slot_length_ms: 1000,
                safe_zone: sw,
                genesis_window: sw,
            },
        )
    }

    /// Check one network's history, built the way `Node::new` builds it from a
    /// ledger in `snapshot_era`, against every real boundary: epoch, slot and
    /// time of each era's start.
    fn assert_history_matches_chain(c: &Chain, snapshot_era: Era) {
        let (byron, shelley) = params(c);
        let eh = initial_era_history(
            c.magic,
            c.shelley_epoch,
            byron,
            shelley,
            snapshot_era,
            true,
            &[],
            0,
        );
        let byron_slots = c.shelley_epoch * c.byron_epoch_slots;
        let mut seen = vec![Era::Byron];
        for (era, epoch, first_block_time) in c.eras {
            if *era > snapshot_era {
                continue;
            }
            seen.push(*era);
            let entry = eh
                .entries()
                .iter()
                .find(|e| e.era == *era)
                .unwrap_or_else(|| panic!("magic {}: {era:?} missing from the history", c.magic));
            assert_eq!(entry.start.epoch, *epoch, "magic {} {era:?} epoch", c.magic);
            let slot = byron_slots + (epoch - c.shelley_epoch) * c.shelley_epoch_slots;
            assert_eq!(entry.start.slot, slot, "magic {} {era:?} slot", c.magic);
            let secs = byron_slots * c.byron_slot_ms / 1000
                + (epoch - c.shelley_epoch) * c.shelley_epoch_slots;
            assert_eq!(
                entry.start.time_pico,
                secs as u128 * 1_000_000_000_000,
                "magic {} {era:?} time",
                c.magic
            );
            if let Some(first) = first_block_time {
                // The first block of an era is at or just after its boundary (slot
                // leadership at f = 0.05 leaves gaps of minutes).
                let boundary = c.system_start + secs;
                assert!(
                    *first >= boundary && *first - boundary < 600,
                    "magic {} {era:?}: Koios first block {first} vs boundary {boundary}",
                    c.magic
                );
            }
        }
        let eras: Vec<Era> = eh.entries().iter().map(|e| e.era).collect();
        assert_eq!(eras, seen, "magic {}: one entry per era", c.magic);
        // Every era is closed by the next one at the next one's start.
        for w in eh.entries().windows(2) {
            assert_eq!(w[0].end.as_ref(), Some(&w[1].start));
        }
    }

    /// Preprod, mainnet and preview histories match the real boundaries at every
    /// snapshot era. Before #1238 the preprod table put Allegra, Mary and Alonzo
    /// at epoch 0 (before the Shelley start at epoch 4: a debug assertion
    /// panic in `EraHistory::record_era_transition`), Babbage at 4 (real: 12)
    /// and Conway at 186 (real: 163), and mainnet's Conway at 517 (real: 507).
    #[test]
    fn era_history_matches_the_real_era_boundaries() {
        for chain in [&PREPROD, &MAINNET, &PREVIEW] {
            for era in [
                Era::Shelley,
                Era::Allegra,
                Era::Mary,
                Era::Alonzo,
                Era::Babbage,
                Era::Conway,
            ] {
                assert_history_matches_chain(chain, era);
            }
        }
    }

    /// The table itself, entry by entry, against the Koios epochs.
    #[test]
    fn era_transition_tables_equal_the_koios_epochs() {
        for chain in [&PREPROD, &MAINNET, &PREVIEW] {
            let table = era_transitions_for_magic(chain.magic);
            for (era, epoch, _) in chain.eras.iter().filter(|(e, _, _)| *e > Era::Shelley) {
                assert!(
                    table.contains(&(*era, *epoch)),
                    "magic {}: table {table:?} lacks ({era:?}, {epoch})",
                    chain.magic
                );
            }
        }
    }

    /// Every table entry lies at or after the Shelley start and is ascending, for
    /// every network magic including unknown ones (a generic network with a Byron
    /// prefix, like guild, used to put every era before the Shelley start).
    #[test]
    fn era_transition_tables_never_start_an_era_before_shelley() {
        for magic in [764_824_073, 1, 2, 4, 141, 42, 999_999] {
            let start = shelley_transition_epoch_for_magic(magic).unwrap_or(0);
            let table = era_transitions_for_magic(magic);
            let mut prev = (Era::Shelley, start);
            for (era, epoch) in table {
                assert!(
                    epoch >= start,
                    "magic {magic}: {era:?} at {epoch} < {start}"
                );
                assert!(era > prev.0 && epoch >= prev.1, "magic {magic}: order");
                prev = (era, epoch);
            }
        }
    }

    /// A fresh chain (a genesis ledger, whose era is the `Conway` placeholder)
    /// starts as Byron then Shelley on every network: the transitions are
    /// recorded as blocks apply, never assumed.
    #[test]
    fn a_genesis_ledger_seeds_no_era_transitions() {
        for chain in [&PREPROD, &MAINNET, &PREVIEW] {
            let (byron, shelley) = params(chain);
            let eh = initial_era_history(
                chain.magic,
                chain.shelley_epoch,
                byron,
                shelley,
                Era::Conway,
                false,
                &[],
                0,
            );
            assert_eq!(eh.current_era(), Era::Shelley, "magic {}", chain.magic);
            assert_eq!(eh.len(), 2);
        }
    }

    /// Every network magic seeds without panicking, for every snapshot era (this
    /// test runs with debug assertions on, like the startup the issue reports).
    #[test]
    fn seeding_never_panics_for_any_network_or_snapshot_era() {
        for magic in [764_824_073, 1, 2, 4, 141, 42] {
            for era in [
                Era::Shelley,
                Era::Allegra,
                Era::Mary,
                Era::Alonzo,
                Era::Babbage,
                Era::Conway,
                Era::Dijkstra,
            ] {
                let (byron, shelley) = params(&PREPROD);
                for tip in [false, true] {
                    let _ = initial_era_history(
                        magic,
                        shelley_transition_epoch_for_magic(magic).unwrap_or(0),
                        byron.clone(),
                        shelley.clone(),
                        era,
                        tip,
                        &[],
                        0,
                    );
                }
            }
        }
    }

    // ── Issue #648: link_latest_snapshot tests ────────────────────────────

    /// `link_latest_snapshot` must point `latest_path` at the exact same
    /// inode as `epoch_path` — no double-write, identical bytes.
    #[test]
    fn test_link_latest_snapshot_creates_hardlink() {
        let tmp = tempfile::tempdir().unwrap();
        let epoch_path = tmp.path().join("ledger-snapshot-epoch5-slot12345.bin");
        let latest_path = tmp.path().join("ledger-snapshot.bin");
        std::fs::write(&epoch_path, b"some serialised ledger bytes").unwrap();

        link_latest_snapshot(&epoch_path, &latest_path)
            .expect("hardlink should succeed on a clean target");

        // Same content.
        assert_eq!(
            std::fs::read(&epoch_path).unwrap(),
            std::fs::read(&latest_path).unwrap(),
            "latest must read back the same bytes as epoch"
        );

        // Same inode (Unix); on Windows the equivalent assertion is that
        // hard_link succeeded, which already throws above.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let a = std::fs::metadata(&epoch_path).unwrap();
            let b = std::fs::metadata(&latest_path).unwrap();
            assert_eq!(a.ino(), b.ino(), "epoch and latest must share an inode");
            assert_eq!(a.dev(), b.dev(), "epoch and latest must share a device");
        }
    }

    /// `link_latest_snapshot` must atomically replace any existing
    /// `latest_path`. After a second snapshot, `latest_path` references
    /// the NEW epoch file; the OLD epoch file remains independently
    /// readable via its own filename.
    #[test]
    fn test_link_latest_snapshot_replaces_existing_latest() {
        let tmp = tempfile::tempdir().unwrap();
        let epoch_a = tmp.path().join("ledger-snapshot-epoch5-slot100.bin");
        let epoch_b = tmp.path().join("ledger-snapshot-epoch6-slot200.bin");
        let latest_path = tmp.path().join("ledger-snapshot.bin");

        // First snapshot.
        std::fs::write(&epoch_a, b"snapshot at epoch 5").unwrap();
        link_latest_snapshot(&epoch_a, &latest_path).unwrap();
        assert_eq!(std::fs::read(&latest_path).unwrap(), b"snapshot at epoch 5");

        // Second snapshot — latest must now point at epoch_b, not epoch_a.
        std::fs::write(&epoch_b, b"snapshot at epoch 6 (different bytes)").unwrap();
        link_latest_snapshot(&epoch_b, &latest_path)
            .expect("hardlink should succeed even when target exists");
        assert_eq!(
            std::fs::read(&latest_path).unwrap(),
            b"snapshot at epoch 6 (different bytes)",
            "latest must reflect the new epoch file after re-link"
        );

        // Old epoch file still readable independently — its inode survives
        // because hardlinks are independent name->inode references.
        assert_eq!(
            std::fs::read(&epoch_a).unwrap(),
            b"snapshot at epoch 5",
            "old epoch file must still exist (rollback path)"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let latest = std::fs::metadata(&latest_path).unwrap();
            let b_meta = std::fs::metadata(&epoch_b).unwrap();
            let a_meta = std::fs::metadata(&epoch_a).unwrap();
            assert_eq!(latest.ino(), b_meta.ino(), "latest now shares b's inode");
            assert_ne!(
                latest.ino(),
                a_meta.ino(),
                "latest must NOT still share a's inode"
            );
        }
    }

    /// If the epoch file does not exist, `link_latest_snapshot` returns an
    /// `Err` so callers can surface a structured error rather than silently
    /// leaving `latest` stale.
    #[test]
    fn test_link_latest_snapshot_missing_source_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let epoch_path = tmp.path().join("does-not-exist.bin");
        let latest_path = tmp.path().join("ledger-snapshot.bin");
        let err = link_latest_snapshot(&epoch_path, &latest_path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    /// The link to a snapshot without a sidecar is not left beside the sidecar of the
    /// snapshot it linked to before.
    #[test]
    fn the_latest_link_does_not_keep_the_sidecar_of_another_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let latest = tmp.path().join("ledger-snapshot.bin");
        let sidecar = dugite_ledger::SnapshotMeta::sidecar_path;
        write_ledger_files(tmp.path(), &[(5, 100), (6, 200)]);
        link_latest_snapshot(&ledger_file(tmp.path(), 5, 100), &latest).unwrap();
        assert!(sidecar(&latest).exists(), "control");
        let second = ledger_file(tmp.path(), 6, 200);
        std::fs::remove_file(sidecar(&second)).unwrap();
        link_latest_snapshot(&second, &latest).unwrap();
        assert!(latest.exists() && !sidecar(&latest).exists());
    }

    // ── Pruning: the start point and everything newer are kept ───────────

    /// Prune with a start point at `floor` and nothing to keep below it.
    fn prune_snapshots(dir: &std::path::Path, floor: Option<u64>, keep_newest: usize) {
        let keep = floor.map(|floor| super::super::start_point::Keep {
            floor,
            older: vec![],
        });
        super::super::start_point::prune_snapshots(dir, keep.as_ref(), keep_newest);
    }

    fn ledger_file(dir: &std::path::Path, epoch: u64, slot: u64) -> std::path::PathBuf {
        dir.join(format!("ledger-snapshot-epoch{epoch}-slot{slot}.bin"))
    }

    fn write_ledger_files(dir: &std::path::Path, files: &[(u64, u64)]) {
        for &(epoch, slot) in files {
            let path = ledger_file(dir, epoch, slot);
            std::fs::write(&path, b"x").unwrap();
            std::fs::write(dugite_ledger::SnapshotMeta::sidecar_path(&path), b"{}").unwrap();
        }
    }

    fn store_snapshot(dir: &std::path::Path, name: &str, slot: u64) {
        let mut store = dugite_ledger::UtxoStore::open(dir.join("utxo-store")).unwrap();
        let tip = dugite_primitives::block::Point::Specific(
            dugite_primitives::time::SlotNo(slot),
            dugite_primitives::hash::Hash32::from_bytes([slot as u8; 32]),
        );
        store
            .save_snapshot_labeled(name, &dugite_ledger::state::utxo_snapshot_label(&tip))
            .unwrap();
    }

    fn store_snapshots(dir: &std::path::Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir.join("utxo-store").join("snapshots"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        v.sort();
        v
    }

    /// Everything below the floor goes, by tip slot (the names' lexical
    /// order slot10 < slot100 < slot1000 < slot9 is not the slot order);
    /// the floor and everything newer stay, whatever their number.
    #[test]
    fn test_prune_removes_only_what_is_below_the_floor() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_ledger_files(dir, &[(7, 9), (7, 10), (7, 100), (7, 1000), (8, 2000)]);
        std::fs::write(dir.join("ledger-snapshot-epoch0.bin"), b"legacy").unwrap();
        std::fs::write(dir.join("ledger-snapshot.bin"), b"latest").unwrap();
        std::fs::write(dir.join("ledger-snapshot.tmp"), b"junk").unwrap();
        prune_snapshots(dir, Some(100), 0);
        for (slot, kept) in [(9u64, false), (10, false), (100, true), (1000, true)] {
            let path = ledger_file(dir, 7, slot);
            assert_eq!(path.exists(), kept, "slot {slot}");
            assert_eq!(
                dugite_ledger::SnapshotMeta::sidecar_path(&path).exists(),
                kept,
                "slot {slot} sidecar"
            );
        }
        assert!(ledger_file(dir, 8, 2000).exists());
        assert!(
            !dir.join("ledger-snapshot-epoch0.bin").exists(),
            "a legacy name"
        );
        assert!(
            dir.join("ledger-snapshot.bin").exists(),
            "the latest link stays"
        );
        assert!(
            dir.join("ledger-snapshot.tmp").exists(),
            "unrelated files stay"
        );
    }

    /// The start point is never removed, however old: the retention count
    /// only adds to what is kept.
    #[test]
    fn test_prune_never_removes_the_start_point() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_ledger_files(dir, &[(1, 100), (2, 200), (3, 300), (4, 400), (5, 500)]);
        prune_snapshots(dir, Some(100), 1);
        for slot in [100u64, 200, 300, 400, 500] {
            assert!(ledger_file(dir, slot / 100, slot).exists(), "slot {slot}");
        }
        // The retention count keeps the newest beyond what the floor keeps.
        prune_snapshots(dir, Some(500), 2);
        for (slot, kept) in [
            (100u64, false),
            (200, false),
            (300, false),
            (400, true),
            (500, true),
        ] {
            assert_eq!(
                ledger_file(dir, slot / 100, slot).exists(),
                kept,
                "slot {slot}"
            );
        }
    }

    /// Without a start point nothing is removed: every snapshot may yet
    /// become one.
    #[test]
    fn test_prune_without_a_floor_removes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_ledger_files(dir, &[(1, 100), (2, 200), (3, 300)]);
        store_snapshot(dir, "slot-100", 100);
        prune_snapshots(dir, None, 0);
        for slot in [100u64, 200, 300] {
            assert!(ledger_file(dir, slot / 100, slot).exists());
        }
        assert_eq!(store_snapshots(dir), vec!["slot-100"]);
        prune_snapshots(&dir.join("nope"), Some(5), 0); // a missing dir is a no-op
    }

    /// The UTxO store snapshots go with their ledger files; the fixed-name
    /// ones of an earlier build and abandoned staging directories below the
    /// floor go too.
    #[test]
    fn test_prune_removes_the_store_snapshots_below_the_floor() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_ledger_files(dir, &[(1, 10), (1, 20), (1, 30), (1, 40)]);
        for slot in [10u64, 20, 30, 40, 50] {
            store_snapshot(dir, &format!("slot-{slot}"), slot);
        }
        store_snapshot(dir, "ledger", 5);
        store_snapshot(dir, "ledger-prev", 4);
        let snaps = dir.join("utxo-store").join("snapshots");
        std::fs::create_dir_all(snaps.join("slot-15.staging")).unwrap();
        std::fs::create_dir_all(snaps.join("slot-45.staging")).unwrap();
        // A snapshot that was replaced, by a save that stopped before it was
        // deleted: it holds the run files of its state on disk.
        std::fs::create_dir_all(snaps.join("slot-15.replaced.staging")).unwrap();
        std::fs::create_dir_all(snaps.join("ledger.replaced.staging")).unwrap();
        std::fs::create_dir_all(snaps.join("slot-45.replaced.staging")).unwrap();
        prune_snapshots(dir, Some(30), 1);
        assert_eq!(
            store_snapshots(dir),
            vec![
                "slot-30",
                "slot-40",
                "slot-45.replaced.staging",
                "slot-45.staging",
                "slot-50"
            ],
        );
        assert!(!ledger_file(dir, 1, 20).exists());
        assert!(ledger_file(dir, 1, 30).exists());
    }

    /// A prune that stopped after removing a ledger file and before its
    /// store snapshot leaves that store snapshot behind: the next pass
    /// removes it, and a store snapshot at or above the floor whose ledger
    /// file was never written (a save that stopped there) is kept until the
    /// floor passes it.
    #[test]
    fn test_prune_finishes_an_interrupted_prune() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_ledger_files(dir, &[(1, 30), (1, 40)]);
        for slot in [20u64, 30, 40, 50] {
            store_snapshot(dir, &format!("slot-{slot}"), slot);
        }
        // The same for a sidecar whose ledger file is gone, with a legacy name too.
        // Those of the files that stay, and of the latest link, stay.
        let sidecar = dugite_ledger::SnapshotMeta::sidecar_path;
        let latest = sidecar(&dir.join("ledger-snapshot.bin"));
        let orphans = [
            sidecar(&ledger_file(dir, 1, 20)),
            sidecar(&ledger_file(dir, 1, 60)),
            sidecar(&dir.join("ledger-snapshot-epoch0.bin")),
        ];
        for path in orphans.iter().chain([&latest]) {
            std::fs::write(path, b"{}").unwrap();
        }
        prune_snapshots(dir, Some(30), 1);
        for path in &orphans {
            assert!(!path.exists(), "{}", path.display());
        }
        for path in [
            latest,
            sidecar(&ledger_file(dir, 1, 30)),
            sidecar(&ledger_file(dir, 1, 40)),
        ] {
            assert!(path.exists(), "{}", path.display());
        }
        assert_eq!(store_snapshots(dir), vec!["slot-30", "slot-40", "slot-50"]);
        assert!(ledger_file(dir, 1, 30).exists());
        assert!(ledger_file(dir, 1, 40).exists());
        prune_snapshots(dir, Some(60), 1);
        assert_eq!(store_snapshots(dir), vec!["slot-40"], "kept as the newest");
        assert!(!ledger_file(dir, 1, 30).exists());
        assert!(ledger_file(dir, 1, 40).exists());
    }

    #[test]
    fn test_snapshot_policy_defaults() {
        let policy = SnapshotPolicy::new(2160);
        assert_eq!(policy.normal_interval, std::time::Duration::from_secs(4320));
        assert_eq!(policy.max_snapshots, 2);
        assert_eq!(policy.blocks_since_snapshot, 0);
    }

    #[test]
    fn test_snapshot_policy_custom_params() {
        let policy = SnapshotPolicy::with_params(432, 5);
        assert_eq!(policy.normal_interval, std::time::Duration::from_secs(864));
        assert_eq!(policy.max_snapshots, 5);
    }

    #[test]
    fn test_snapshot_policy_record_blocks() {
        let mut policy = SnapshotPolicy::new(432);
        assert_eq!(policy.blocks_since_snapshot, 0);
        policy.record_blocks(100);
        assert_eq!(policy.blocks_since_snapshot, 100);
        policy.record_blocks(50);
        assert_eq!(policy.blocks_since_snapshot, 150);
    }

    #[test]
    fn test_snapshot_taken_resets_counters() {
        let mut policy = SnapshotPolicy::new(432);
        policy.record_blocks(100_000);
        assert_eq!(policy.blocks_since_snapshot, 100_000);
        policy.snapshot_taken();
        assert_eq!(policy.blocks_since_snapshot, 0);
    }

    #[test]
    fn test_snapshot_normal_not_ready_immediately() {
        let policy = SnapshotPolicy::new(2160);
        // Just created — normal interval (4320s) hasn't elapsed
        assert!(!policy.should_snapshot_normal());
    }
}
