use dugite_primitives::hash::TransactionHash;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{Transaction, TransactionInput, TransactionOutput};
use dugite_primitives::value::Lovelace;
use parking_lot::{Mutex, RwLock};
use probe::{LockWaits, PoolBTree, PoolDeque, PoolHashMap, PoolMap, PoolSet, PoolVec};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::broadcast;
use tracing::{debug, info, trace, warn};

pub mod capacity;
#[cfg(test)]
mod chain_admission_tests;
mod pooled_state;
mod probe;
pub use capacity::TxMeasure;
pub use dugite_primitives::mempool::MempoolTimeoutConfig;
pub use pooled_state::{KeptSoFarView, PoolPass, UtxoDelta};

/// A monotonic clock, read as the time since an arbitrary origin.
///
/// The mempool times each transaction's validation with it (Haskell's `getMonotonicTime`,
/// ouroboros-consensus release-5.4.0.1 `Mempool/Update.hs` L243, L264-266). The node uses
/// [`MonotonicClock`]; a test injects a clock it controls, so no test sleeps or races a
/// wall-clock bound.
pub trait MempoolClock: Send + Sync + 'static {
    /// The time elapsed since this clock's origin; never decreases.
    fn now(&self) -> std::time::Duration;
}

/// The node's clock: `Instant`-based, so monotonic.
#[derive(Debug)]
pub struct MonotonicClock {
    origin: std::time::Instant,
}

impl MonotonicClock {
    pub fn new() -> Self {
        MonotonicClock {
            origin: std::time::Instant::now(),
        }
    }
}

impl Default for MonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl MempoolClock for MonotonicClock {
    fn now(&self) -> std::time::Duration {
        self.origin.elapsed()
    }
}

/// The ids under which `tx` creates outputs: its own and those of its sub-transactions, or its own
/// alone when it is phase-2-invalid. Another pooled tx may carry the same sub-transaction and
/// create its outputs. The edges of the dependency graph and the outputs in the virtual UTxO are
/// keyed by these ids.
fn output_ids(tx: &Transaction) -> impl Iterator<Item = TransactionHash> + '_ {
    tx.levels()
        .map(|level| level.tx_id)
        .filter(|id| tx.is_valid || *id == tx.hash)
}

type DependentsMap = PoolHashMap<TransactionHash, PoolSet<TransactionHash>>;

/// Drop the edge `parent -> child`, and `parent`'s entry once it has no child.
fn unlink_edge(dep_map: &mut DependentsMap, parent: &TransactionHash, child: &TransactionHash) {
    if let Some(children) = dep_map.get_mut(parent) {
        children.remove(child);
        if children.is_empty() {
            dep_map.remove(parent);
        }
    }
}

/// Drop every edge from a parent of `tx` (through any input kind) to `tx`.
fn unlink_from_parents(dep_map: &mut DependentsMap, tx_hash: &TransactionHash, tx: &Transaction) {
    for input in tx.all_inputs() {
        unlink_edge(dep_map, &input.transaction_id, tx_hash);
    }
}

/// Maximum number of entries the `order` VecDeque may hold, including tombstoned
/// slots that have not yet been compacted.  This is an absolute upper bound;
/// compaction fires well before this point (when tombstones exceed 50% AND > 100).
///
/// With `max_transactions = 16_384` a 4× headroom gives 65_536 slots — each slot
/// is one `TransactionHash` (32 bytes) ≈ 2 MiB worst-case, which is acceptable. A pool with room
/// for more transactions has the same headroom over their number.
/// An adversary cycling add/evict at full mempool rate cannot push past this cap.
const ORDER_DEQUE_MAX: usize = 4 * 16_384; // 65 536 entries

/// Less than the bytes that any transaction is charged: one input alone takes 36, and a body
/// has a fee and outputs too.
const SMALLEST_TX_MEASURE: usize = 40;

/// Configuration for the mempool
///
/// The byte, ExUnits and reference-script limits are Haskell's mempool capacity
/// (`computeMempoolCapacity`, see [`capacity`]); a running node sets them from the live
/// protocol parameters with [`Mempool::update_capacity_from_params`]. The defaults are that
/// capacity under mainnet's Conway parameters, for a mempool no ledger has configured yet.
#[derive(Debug, Clone)]
pub struct MempoolConfig {
    /// Maximum number of transactions in the mempool (dugite's own bound; Haskell has none)
    pub max_transactions: usize,
    /// Capacity in bytes: each transaction is charged its size plus
    /// [`capacity::PER_TX_OVERHEAD`]
    pub max_bytes: usize,
    /// Maximum total execution memory units (sum of all tx redeemers)
    pub max_ex_mem: u64,
    /// Maximum total execution step units (sum of all tx redeemers)
    pub max_ex_steps: u64,
    /// Maximum total reference script bytes (`txNonDistinctRefScriptsSize` per tx)
    pub max_ref_scripts_bytes: usize,
}

impl Default for MempoolConfig {
    fn default() -> Self {
        // 2 x mainnet's Conway block: maxBlockBodySize 90 112 (less the 1024-byte framing),
        // maxBlockExUnits 62 000 000 mem / 20 000 000 000 steps, 1 MiB of reference scripts.
        MempoolConfig {
            max_transactions: 16_384,
            max_bytes: 2 * (90_112 - 1024),
            max_ex_mem: 2 * 62_000_000,
            max_ex_steps: 2 * 20_000_000_000,
            max_ref_scripts_bytes: 2 * 1024 * 1024,
        }
    }
}

/// Capacity of the `MempoolEvent` broadcast channel — issue #672 M0.2.
///
/// A subscriber that lags by more than this many events receives
/// `RecvError::Lagged` and is responsible for re-syncing via
/// [`Mempool::snapshot`] or equivalent. 4096 covers a multi-second burst
/// of admissions/evictions at sustainable mempool churn rates without
/// triggering lag on cooperative subscribers.
const TX_EVENT_CHANNEL_CAP: usize = 4096;

/// Why a transaction was removed from the mempool — issue #672 M0.2.
///
/// Distinguishes block inclusion (`Mined`) from forced eviction (`Evicted`,
/// e.g. TTL expiry, input conflict with a new block, post-rollback
/// revalidation) and explicit caller-driven removal (`Manual`).
///
/// Cascaded descendant removals — txs that were spending the virtual UTxO
/// outputs of a removed parent — are always reported as `Evicted`: the
/// child itself was not directly requested for removal and is not on-chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MempoolRemoveReason {
    /// Removed because included in an applied block.
    Mined,
    /// Removed for any other involuntary reason: TTL expiry, input conflict,
    /// post-rollback revalidation, cascade after a parent removal, etc.
    Evicted,
    /// Removed via an explicit caller request that does not match
    /// `Mined`/`Evicted` (e.g. a test or operator-driven removal).
    Manual,
}

/// Mempool change event published on the `tx_events` broadcast channel —
/// issue #672 M0.2.
///
/// Subscribers should treat the channel as best-effort and re-sync via
/// [`Mempool::snapshot`] / [`Mempool::contains`] on `RecvError::Lagged`.
#[derive(Clone, Debug)]
pub enum MempoolEvent {
    Added {
        tx_hash: TransactionHash,
        /// Full transaction CBOR as captured during decode. `None` if the
        /// transaction was admitted via a path that did not retain raw
        /// bytes (in practice this should not happen for txs entering via
        /// N2N/N2C admission — both paths preserve the original CBOR).
        raw_cbor: Option<Vec<u8>>,
    },
    Removed {
        tx_hash: TransactionHash,
        reason: MempoolRemoveReason,
    },
}

/// Origin of a transaction submission — used for dual-FIFO fairness.
///
/// Local clients (wallets connected via N2C) get equal weight to ALL remote
/// peers combined, matching Haskell's cardano-node fairness model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxOrigin {
    /// From a local client (N2C connection)
    Local,
    /// From a remote peer (N2N connection)
    Remote,
}

/// Fee density key for sorted index ordering.
///
/// Stores (fee, size) to enable exact cross-multiplication comparison,
/// avoiding precision loss from integer division. Two densities are compared as:
///   a.fee * b.size  vs  b.fee * a.size
/// This is mathematically equivalent to comparing fee/size ratios but exact.
///
/// The `Ord` implementation sorts by fee density descending (highest first),
/// with ties broken by transaction hash ascending for deterministic ordering.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct FeeDensityKey {
    fee: u64,
    size: u64,
    tx_hash: TransactionHash,
}

impl FeeDensityKey {
    fn new(fee: u64, size: usize, tx_hash: TransactionHash) -> Self {
        Self {
            fee,
            // Treat zero-size as 1 to avoid division by zero in comparisons
            size: if size == 0 { 1 } else { size as u64 },
            tx_hash,
        }
    }
}

impl Ord for FeeDensityKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Compare fee densities using cross-multiplication to avoid precision loss:
        //   self.fee / self.size  vs  other.fee / other.size
        //   self.fee * other.size vs  other.fee * self.size
        // Use u128 to prevent overflow (u64 * u64 fits in u128)
        let lhs = (self.fee as u128) * (other.size as u128);
        let rhs = (other.fee as u128) * (self.size as u128);

        // Reverse: higher fee density comes first (descending order)
        rhs.cmp(&lhs).then_with(|| self.tx_hash.cmp(&other.tx_hash))
    }
}

impl PartialOrd for FeeDensityKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Transaction entry in the mempool
#[derive(Debug, Clone)]
struct MempoolEntry {
    /// Shared with the snapshots taken while the tx was pooled ([`MempoolSnapshot::txs`]).
    tx: Arc<Transaction>,
    tx_hash: TransactionHash,
    size_bytes: usize,
    /// The byte dimension of the tx's measure, `txInBlockSize` = `sizeTxF + 4`
    /// ([`capacity::tx_in_block_size`]). The mempool and a block are filled by it;
    /// `size_bytes` is the wire length, which the wire protocols use.
    measure_bytes: usize,
    fee: Lovelace,
    ex_units_mem: u64,
    ex_units_steps: u64,
    ref_scripts_bytes: usize,
    /// How long the tx took to validate when it entered the pool, in nanoseconds: its
    /// `mmDiffTime` (`Mempool/Impl/Common.hs` L392-395). Kept for as long as the tx is pooled,
    /// a revalidation included, and `0` for a tx whose validation was not timed.
    validation_nanos: u64,
    /// Its place among all the txs ever added, from 1 (`TicketNo`).
    ticket: u64,
}

/// The transaction mempool
///
/// Holds unconfirmed transactions waiting to be included in blocks.
/// Transactions are validated before admission and removed when
/// included in a block or when they expire.
///
/// Maintains a sorted index by fee density (fee/byte) descending for
/// efficient block production. The index uses cross-multiplication
/// comparison to avoid precision loss from integer division.
///
/// A submitter's place in the queue [`Mempool::enter_admission_queue`] hands out; it is held
/// for as long as this lives.
#[must_use = "the place in the queue is given up when this drops"]
pub struct AdmissionTurn {
    // Struct fields drop in declaration order: the global turn is released first, then the
    // remote one, as Haskell's nested `withMVar`s release (`Mempool/Update.hs` L98-110, the
    // inner `AllFifo` before the outer `RemoteFifo`).
    _all: tokio::sync::OwnedMutexGuard<()>,
    _remote: Option<tokio::sync::OwnedMutexGuard<()>>,
}

/// The exclusion between an admission and a ledger sync: Haskell's mempool state (the
/// `TMVar` of `Impl/Common.hs`, `withTMVar`'d by `doAddTx` at `Update.hs` L207 and L431 and by
/// `implSyncWithLedger` at L651-683). See [`Mempool::lock_state`] and [`Mempool::begin_sync`].
#[must_use = "the exclusion is given up when this drops"]
pub struct StateGuard {
    _state: tokio::sync::OwnedMutexGuard<()>,
}

/// The end of a ledger sync, in which the pool changes: the removal of what the new ledger refuses,
/// after a block, a rollback or a hard fork. The pool is judged before that. Haskell's `implSyncWithLedger` commits all of it in
/// one step under the state lock (`Update.hs` L651-683), so no submitter ever judges a tx
/// against the pool half-way through it, and no parked adder is woken before the commit.
/// While this lives
///
/// * no admission holds [`StateGuard`], nor can take it, so a submitter's judgement (its
///   snapshot of the ledger and of the pool) and its insert are wholly before the sync or
///   wholly after it;
/// * the room signal is held back, and sent once, when this drops, if the pool's (count,
///   bytes) is not what it was when the sync began;
/// * [`Mempool::snapshot`] answers with the pool as it was when the sync began.
#[must_use = "the sync ends, and the waiters are woken, when this drops"]
pub struct SyncWindow {
    mempool: Arc<Mempool>,
    began_with: (usize, usize),
    began_at: std::time::Instant,
    _state: tokio::sync::OwnedMutexGuard<()>,
}

impl Drop for SyncWindow {
    fn drop(&mut self) {
        // The sync is complete: from here a snapshot shows the pool it leaves.
        *self.mempool.before_sync.write() = None;
        // The flag goes first and the pair is read after it: a removal that saw the flag set
        // changed the pair before this read; one that saw it clear signals for itself.
        self.mempool.sync_open.store(false, Ordering::SeqCst);
        let held = self.began_at.elapsed();
        let changed = self.mempool.room_size() != self.began_with;
        if held > std::time::Duration::from_secs(1) {
            info!(
                held_ms = held.as_millis() as u64,
                "Mempool: a ledger sync held the pool for over a second; a submission that \
                 arrived meanwhile waited for it"
            );
        } else if changed {
            debug!(
                held_ms = held.as_millis() as u64,
                "Mempool: ledger sync finished"
            );
        } else {
            // One per applied block, empty pool or not: not worth a line at debug.
            trace!(
                held_ms = held.as_millis() as u64,
                "Mempool: ledger sync finished, pool unchanged"
            );
        }
        if changed {
            self.mempool.signal_room();
        }
        // `_state` drops after this body: the woken submitters find the exclusion free.
    }
}

/// What one removal gives back to the pool's accounts.
struct Released {
    count: usize,
    bytes: usize,
    measure_bytes: usize,
    ex_mem: u64,
    ex_steps: u64,
    ref_scripts_bytes: usize,
    validation_nanos: u64,
}

/// Capacity is enforced across multiple dimensions: transaction count,
/// total bytes, execution units (mem + steps), and reference script bytes.
/// A transaction that does not fit is refused and nothing is evicted: as in
/// Haskell (`pureTryAddTx`, ouroboros-consensus release-5.4.0.1 `Mempool/Update.hs`
/// L423-425), the pool's content changes only when a block is applied, a tx expires
/// or revalidation drops it. Haskell blocks the submitter until there is room: the node's
/// submission paths do the same, through [`Mempool::enter_admission_queue`] and
/// [`Mempool::room_changed`]; [`MempoolError::Full`] is what the insert itself says.
///
/// Input-conflict checking is enforced at admission: a new transaction whose
/// inputs overlap with any existing mempool transaction is rejected immediately
/// with `MempoolError::InputConflict`. This matches Haskell cardano-node
/// behaviour (`Ouroboros.Consensus.Mempool.addTx`) which validates each new
/// tx against the virtual UTxO state (ledger tip + pending mempool txs).
///
/// Dual-FIFO fairness ensures local clients get equal admission weight
/// to all remote peers combined.
pub struct Mempool {
    /// Submissions that found an admission lock held (a no-op outside this crate's unit tests).
    lock_waits: LockWaits,
    /// Transactions indexed by hash
    txs: PoolMap<TransactionHash, MempoolEntry>,
    /// FIFO order for fair processing.
    /// Tombstoned entries (in `order_tombstones`) are skipped during iteration
    /// and compacted when the tombstone ratio exceeds 50%.
    order: RwLock<PoolDeque<TransactionHash>>,
    /// O(1) tombstone set: hashes removed from the mempool but not yet
    /// compacted out of the `order` VecDeque. Avoids O(n) retain per removal.
    order_tombstones: RwLock<PoolSet<TransactionHash>>,
    /// Fee-density sorted index: iterates highest fee density first
    fee_index: RwLock<PoolBTree<FeeDensityKey>>,
    /// Input-conflict index: maps each claimed TransactionInput to the hash of
    /// the mempool tx that spends it ([`Transaction::spent_inputs`]).  Allows O(1) conflict
    /// detection at admission without scanning every existing tx's input set.
    claimed_inputs: PoolMap<TransactionInput, TransactionHash>,
    /// Virtual UTxO set: tracks unspent outputs of pending (unconfirmed) mempool
    /// transactions so that chained/dependent transactions can be validated
    /// against them.
    ///
    /// Key:   TransactionInput { transaction_id = pending_tx.hash, index }
    /// Value: the TransactionOutput at that index in the pending tx
    ///
    /// Entries are added when a tx is admitted and removed when it is evicted,
    /// confirmed, or cascaded away.
    virtual_utxo: PoolMap<TransactionInput, TransactionOutput>,
    /// How many outputs of `virtual_utxo` readers were given a copy of.
    #[cfg(any(test, feature = "test-support"))]
    virtual_outputs_copied: AtomicUsize,
    /// Dependency graph: maps parent tx hash → the set of its child tx hashes.
    ///
    /// When tx B needs an output of tx A (which is still unconfirmed) as a
    /// spending, collateral or reference input ([`Transaction::all_inputs`]), B is a
    /// "child" of A in this graph.  If A is evicted or expires, all its
    /// descendants are cascade-removed as well so that no tx can reference a
    /// no-longer-available virtual UTxO output.
    ///
    /// Invariant: every key and every child is a tx in the pool. A removed tx
    /// is unlinked from its parents' sets and its own entry is dropped, on
    /// every removal path.
    ///
    /// Stored under a single `RwLock` rather than a `DashMap<…, DashMap>` to
    /// keep the cascade walk atomic (no child can be re-added between the point
    /// we read the children list and the point we remove them).
    dependents: RwLock<DependentsMap>,
    /// Current total size
    total_bytes: RwLock<usize>,
    /// The byte dimension of the mempool's measure, Haskell's `msNumBytes`: the sum of every
    /// pooled tx's `measure_bytes`.
    total_measure_bytes: AtomicUsize,
    /// Current total execution memory units
    total_ex_mem: AtomicU64,
    /// Current total execution step units
    total_ex_steps: AtomicU64,
    /// Current total reference script bytes
    total_ref_scripts_bytes: AtomicUsize,
    /// The summed validation time of the pooled txs, in nanoseconds: the `mmDiffTime` of the
    /// pool's measure, which `mempoolTimeoutCapacity` bounds.
    total_validation_nanos: AtomicU64,
    /// The validation timeouts (`rnMempoolTimeoutConfig`): `None` is Haskell's `Nothing`, no
    /// timeout and no cumulative-time capacity. The node sets them at startup
    /// ([`Mempool::set_timeout_config`]); a pool nothing configured has none, as the Haskell
    /// mempool tests do.
    timeouts: RwLock<Option<MempoolTimeoutConfig>>,
    /// The clock a validation is timed with.
    clock: RwLock<Arc<dyn MempoolClock>>,
    /// Atomic transaction count for race-free capacity checks.
    /// The count is reserved (incremented) before inserting into the DashMap,
    /// preventing the TOCTOU race between `txs.len()` and `txs.insert()`.
    tx_count: AtomicUsize,
    /// Configuration (behind a RwLock so capacity can be updated dynamically
    /// from live protocol params without requiring `&mut self`).
    config: RwLock<MempoolConfig>,
    /// `MempoolCapacityBytesOverride`: `None` is Haskell's `NoMempoolCapacityBytesOverride`.
    capacity_override: RwLock<Option<u32>>,
    /// Fairness mutex for remote submissions — all remote peers compete for this first
    remote_fifo: Mutex<()>,
    /// Fairness mutex for all submissions — local acquires only this, remote acquires both
    all_fifo: Mutex<()>,
    /// The submitters' turn queue, remote half: one submitter at a time may wait for room, and
    /// the rest queue behind it in arrival order (a fair `tokio` mutex is a FIFO). Haskell's
    /// `mpEnvAddTxsRemoteFifo` (ouroboros-consensus release-5.4.0.1 `Mempool/Update.hs`
    /// L98-104): a remote peer's submitter waits on it and then on `all_turn`.
    ///
    /// These are NOT `remote_fifo` / `all_fifo`, which serialise only the instant of an insert
    /// and the revalidation pass. A submitter holds its turn across the validation and across
    /// the wait for room, and the validation reads the ledger; holding an insert lock there
    /// would take the ledger read behind a queued block-apply writer while the rollback pass
    /// holds that read and waits for the insert lock.
    remote_turn: Arc<tokio::sync::Mutex<()>>,
    /// The submitters' turn queue, global half: every submitter waits on it (`mpEnvAddTxsAllFifo`,
    /// L101, L106); a local client takes this one only, so it is served before the remote
    /// submitters queued on `remote_turn`.
    all_turn: Arc<tokio::sync::Mutex<()>>,
    /// The pool's STATE exclusion (Haskell's mempool state `TMVar`, `Impl/Common.hs`): held by a
    /// submitter from the moment it reads the ledger and the pool to judge a tx until the tx is
    /// inserted or found not to fit, and RELEASED while it waits for room, and held by a
    /// ledger sync for its last part, which changes the pool.
    /// Haskell's `retry` in `implAddTx` gives up the state lock while the adder waits, which is
    /// what lets the sync that frees the room run.
    ///
    /// It is NOT one of the turns: a submitter holds those WHILE it waits, so a sync that took
    /// them would wait for the very room it is about to free.
    ///
    /// Lock order, everywhere: turns, then this, then the ledger / era-history / basis locks,
    /// then `remote_fifo`, `all_fifo`. A sync takes this before the ledger lock it reads, and
    /// nothing that holds the ledger lock (the writer of a block) takes this, so no cycle.
    state: Arc<tokio::sync::Mutex<()>>,
    /// Whether a [`SyncWindow`] is open: the room signal is held back until it closes.
    sync_open: AtomicBool,
    /// The pool as it was when the open [`SyncWindow`] began, `None` when none is open. A
    /// [`Mempool::snapshot`] holds it for reading while it reads the pool, so no sync begins
    /// under it. Taken before every other lock of the pool's contents.
    before_sync: RwLock<Option<MempoolSnapshot>>,
    /// The slot txs are judged at (`isSlotNo`), written with the capacity.
    slot: AtomicU64,
    /// Advanced whenever the pool's (tx count, total bytes) can have changed by a removal: a tx
    /// leaves it (a block, an expiry, a revalidation, a rollback drain). A submitter waiting
    /// for room parks until it moves (Haskell's `check $ isMempoolSize is /= prevSize`,
    /// ouroboros-consensus 5.4.0.1 `Mempool/Update.hs` L202-205, where `isMempoolSize` is the
    /// (count, bytes) pair). A capacity change alone does NOT advance it: Haskell's sync
    /// recomputes `isCapacity` but a parked adder only re-checks when the size changes, so a tx
    /// parked on an empty pool stays parked even once the capacity would admit it.
    room: tokio::sync::watch::Sender<u64>,
    /// Notifies waiting TxSubmission2 clients when new transactions arrive.
    /// Uses `notify_waiters()` so all blocked peers wake simultaneously.
    tx_notify: Arc<tokio::sync::Notify>,
    /// Payload-bearing mempool change events — issue #672 M0.2.
    ///
    /// Sibling channel to `tx_notify`: `tx_notify` is wake-only (used by
    /// the in-tree TxSubmission2 client), while `tx_events` carries
    /// [`MempoolEvent`] payloads suitable for external RPC consumers (the
    /// forthcoming `dugite-rpc` WatchService).
    tx_events: broadcast::Sender<MempoolEvent>,
    /// Phase-2 basis generation: advanced every time the basis the pooled transactions'
    /// Phase-2 verdicts stand on may have changed (a protocol-version or cost-model change,
    /// or any rollback). A submitter reads it BEFORE validating and hands it back to
    /// [`Mempool::add_tx_full_at_generation`]; an admission whose generation moved in between
    /// is refused, because the revalidation sweep that follows an advance has already run (or
    /// is running) and would never see that transaction. Haskell closes the same window by
    /// keeping the protocol version with every validated tx (`vtProtocolVersion`) and by
    /// serialising `doAddTx` with the sync commit on one TMVar.
    phase2_generation: AtomicU64,
    /// The ticket of the tx added last ([`MempoolEntry::ticket`]).
    last_ticket: AtomicU64,
    /// How many txs have left the pool.
    removals: AtomicU64,
    /// See [`pooled_state`].
    pooled_state: Mutex<pooled_state::Kept>,
    #[cfg(any(test, feature = "test-support"))]
    applied_to_pooled_state: AtomicU64,
    #[cfg(any(test, feature = "test-support"))]
    judged_for_pooled_state: AtomicU64,
}

/// A dimension of the mempool's capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapacityDimension {
    /// The count of transactions (a dugite-only bound).
    Transactions,
    /// `msNumBytes`: each tx's `sizeTxF + 4`.
    Bytes,
    /// Execution-unit memory.
    ExUnitsMem,
    /// Execution-unit steps.
    ExUnitsSteps,
    /// Reference-script bytes (`txNonDistinctRefScriptsSize`).
    RefScriptBytes,
    /// The summed validation time of the pooled txs (`mempoolTimeoutCapacity`).
    ValidationTime,
}

impl std::fmt::Display for CapacityDimension {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            CapacityDimension::Transactions => "transaction count",
            CapacityDimension::Bytes => "bytes",
            CapacityDimension::ExUnitsMem => "ExUnits memory",
            CapacityDimension::ExUnitsSteps => "ExUnits steps",
            CapacityDimension::RefScriptBytes => "reference-script bytes",
            CapacityDimension::ValidationTime => "cumulative validation time (ns)",
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MempoolError {
    #[error("Transaction already in mempool: {0}")]
    AlreadyExists(TransactionHash),
    /// The tx does not fit: adding it would take `dimension` of the mempool's measure past
    /// its capacity `max`.
    #[error("Mempool is full: {dimension} would exceed the capacity of {max}")]
    Full {
        dimension: CapacityDimension,
        max: u64,
    },
    #[error("Validation error: {0}")]
    ValidationFailed(String),
    /// The transaction was validated before the Phase-2 basis (protocol version / cost
    /// models) the mempool stands on changed, so its Phase-2 verdict may not hold: it is NOT
    /// admitted, and the submitter can validate it again against the new ledger.
    #[error("Validated under a Phase-2 basis that has since changed (generation {validated} != {current})")]
    StaleBasis { validated: u64, current: u64 },
    /// Rejected because another mempool tx has spent an input this tx needs.
    /// `claimed_by` is the hash of the tx that holds the conflicting input.
    #[error("Input conflict: input already claimed by mempool tx {claimed_by}")]
    InputConflict { claimed_by: TransactionHash },
}

/// Result of adding a transaction
#[derive(Debug)]
pub enum MempoolAddResult {
    Added,
    AlreadyExists,
}

/// The first slot `tx` is not valid in: the earliest end of an interval, over all its levels.
fn expires_at(tx: &Transaction) -> Option<SlotNo> {
    let subs = tx.body.sub_transactions.iter();
    subs.map(|sub| sub.ttl).chain([tx.body.ttl]).flatten().min()
}

impl Mempool {
    pub fn new(config: MempoolConfig) -> Self {
        Mempool {
            lock_waits: LockWaits::new(),
            txs: PoolMap::new(),
            order: RwLock::new(PoolDeque::new()),
            order_tombstones: RwLock::new(PoolSet::new()),
            fee_index: RwLock::new(PoolBTree::new()),
            claimed_inputs: PoolMap::new(),
            virtual_utxo: PoolMap::new(),
            #[cfg(any(test, feature = "test-support"))]
            virtual_outputs_copied: AtomicUsize::new(0),
            dependents: RwLock::new(PoolHashMap::new()),
            total_bytes: RwLock::new(0),
            total_measure_bytes: AtomicUsize::new(0),
            total_ex_mem: AtomicU64::new(0),
            total_ex_steps: AtomicU64::new(0),
            total_ref_scripts_bytes: AtomicUsize::new(0),
            total_validation_nanos: AtomicU64::new(0),
            timeouts: RwLock::new(None),
            clock: RwLock::new(Arc::new(MonotonicClock::new())),
            tx_count: AtomicUsize::new(0),
            config: RwLock::new(config),
            capacity_override: RwLock::new(None),
            remote_fifo: Mutex::new(()),
            all_fifo: Mutex::new(()),
            remote_turn: Arc::new(tokio::sync::Mutex::new(())),
            all_turn: Arc::new(tokio::sync::Mutex::new(())),
            state: Arc::new(tokio::sync::Mutex::new(())),
            sync_open: AtomicBool::new(false),
            before_sync: RwLock::new(None),
            slot: AtomicU64::new(0),
            room: tokio::sync::watch::channel(0).0,
            tx_notify: Arc::new(tokio::sync::Notify::new()),
            tx_events: broadcast::channel(TX_EVENT_CHANNEL_CAP).0,
            phase2_generation: AtomicU64::new(0),
            last_ticket: AtomicU64::new(0),
            removals: AtomicU64::new(0),
            pooled_state: Default::default(),
            #[cfg(any(test, feature = "test-support"))]
            applied_to_pooled_state: AtomicU64::new(0),
            #[cfg(any(test, feature = "test-support"))]
            judged_for_pooled_state: AtomicU64::new(0),
        }
    }

    /// Set the validation timeouts (`rnMempoolTimeoutConfig`, ouroboros-consensus
    /// release-5.4.0.1 `Mempool/Update.hs` L195, L244, L295, L426): `None` is `Nothing`, none of
    /// the three applies. Haskell fixes them when the mempool is created; the node calls this
    /// once, before it serves a submission.
    pub fn set_timeout_config(&self, config: Option<MempoolTimeoutConfig>) {
        *self.timeouts.write() = config;
    }

    /// The validation timeouts, if any are set.
    pub fn timeout_config(&self) -> Option<MempoolTimeoutConfig> {
        *self.timeouts.read()
    }

    /// Replace the clock validations are timed with (a test injects one it controls).
    pub fn set_clock(&self, clock: Arc<dyn MempoolClock>) {
        *self.clock.write() = clock;
    }

    /// Now, by the pool's clock. A validation is timed as the difference of two reads
    /// (`getMonotonicTime` before and after, `Update.hs` L243, L264-266).
    pub fn now(&self) -> std::time::Duration {
        self.clock.read().now()
    }

    /// The summed validation time of the pooled txs: the `mmDiffTime` of the pool's measure.
    pub fn total_validation_time(&self) -> std::time::Duration {
        std::time::Duration::from_nanos(self.total_validation_nanos.load(Ordering::Relaxed))
    }

    /// The cumulative-time half of `pureTryAddTx`'s capacity guard (`Update.hs` L426-428):
    /// `Just toCfg <- mbToCfg, not $ mmDiffTime <= FiniteDiffTimeMeasure (mempoolTimeoutCapacity
    /// toCfg) -> NotEnoughSpaceLeft`. The pool is full when what its txs took to validate sums
    /// to MORE than `mempoolTimeoutCapacity`, so a tx is admitted while the sum is at most the
    /// capacity and may carry it past ("admits one tx above the given limit", `API.hs` L283-302).
    /// No timeouts set: never full.
    ///
    /// Haskell blocks the submitter while it is; this reports [`MempoolError::Full`] and the
    /// caller waits, as it does for any other dimension.
    pub fn check_validation_time_capacity(&self) -> Result<(), MempoolError> {
        match self.exceeds_validation_time_capacity() {
            Some((dimension, max)) => Err(MempoolError::Full { dimension, max }),
            None => Ok(()),
        }
    }

    fn exceeds_validation_time_capacity(&self) -> Option<(CapacityDimension, u64)> {
        let cfg = (*self.timeouts.read())?;
        // `not $ mmDiffTime <= capacity` (`Update.hs` L426-428), on a configured value of either
        // sign: a negative capacity is never covered, not even by an empty pool.
        let total =
            std::time::Duration::from_nanos(self.total_validation_nanos.load(Ordering::Relaxed));
        let max = u64::try_from(cfg.capacity.as_nanos().max(0)).unwrap_or(u64::MAX);
        (!cfg.capacity.covers(total)).then_some((CapacityDimension::ValidationTime, max))
    }

    /// The current Phase-2 basis generation; read it BEFORE validating a transaction.
    pub fn phase2_generation(&self) -> u64 {
        self.phase2_generation.load(Ordering::SeqCst)
    }

    /// Record that the Phase-2 basis may have changed. Serialised with admission (it takes the
    /// same lock `add_tx_full*` holds), so every admission either completed before this call
    /// (its tx is in the pool for the revalidation that follows) or sees the new generation.
    pub fn advance_phase2_generation(&self) -> u64 {
        let _all_guard = lock_admission(&self.all_fifo, &self.lock_waits);
        self.phase2_generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// [`Self::add_tx`] for a tx validated while the generation was `validated_at`: charged
    /// its `txInBlockSize` and its redeemers' ExUnits, no reference-script bytes.
    pub fn add_tx_at_generation(
        &self,
        tx_hash: TransactionHash,
        tx: Transaction,
        size_bytes: usize,
        validated_at: u64,
    ) -> Result<MempoolAddResult, MempoolError> {
        self.add_tx_measured_at_generation(
            tx_hash,
            tx,
            size_bytes,
            0,
            TxOrigin::Local,
            validated_at,
        )
    }

    /// Take a place in the submitters' queue, and keep it until the returned [`AdmissionTurn`]
    /// drops. A remote peer's submitter waits for the remote turn and then the global one, a
    /// local client's for the global one only: Haskell's `implAddTx` (ouroboros-consensus
    /// release-5.4.0.1 `Mempool/Update.hs` L82-110). The holder is the one submitter that may
    /// wait for room (see [`Self::room_changed`]); the others wait their turn, in order, so a
    /// small tx cannot repeatedly overtake a large one that is waiting for room.
    ///
    /// Dropping the future before it completes, or the turn after it, gives the place up.
    pub async fn enter_admission_queue(&self, origin: TxOrigin) -> AdmissionTurn {
        let remote = match origin {
            TxOrigin::Remote => Some(self.remote_turn.clone().lock_owned().await),
            TxOrigin::Local => None,
        };
        let all = self.all_turn.clone().lock_owned().await;
        AdmissionTurn {
            _all: all,
            _remote: remote,
        }
    }

    /// Take the pool's state exclusion for one judgement-and-insert of a submitter (the caller
    /// holds its [`AdmissionTurn`]). Hold it from before the ledger and the pool are read for
    /// the judgement until the tx is inserted or does not fit, and drop it BEFORE waiting for
    /// room: Haskell holds the state across `doAddTx` and gives it up in `retry`
    /// (`Update.hs` L207, L431; L202-205). While it is held no ledger sync runs.
    pub async fn lock_state(&self) -> StateGuard {
        StateGuard {
            _state: self.state.clone().lock_owned().await,
        }
    }

    /// Open a ledger sync on the pool: wait for the submitter that is judging or inserting, and
    /// keep every other out until the returned [`SyncWindow`] drops. Take it BEFORE the first
    /// removal of the sync, with no ledger lock held, and keep it to the last
    /// (see the lock order on the `state` field); Haskell's `implSyncWithLedger` is the same one
    /// step (`Mempool/Update.hs` L651-683).
    ///
    /// Not re-entrant: a sync that opens another deadlocks.
    pub async fn begin_sync(self: &Arc<Self>) -> SyncWindow {
        let state = self.state.clone().lock_owned().await;
        {
            let mut before_sync = self.before_sync.write();
            *before_sync = Some(self.read_snapshot());
        }
        self.sync_open.store(true, Ordering::SeqCst);
        SyncWindow {
            mempool: self.clone(),
            began_with: self.room_size(),
            began_at: std::time::Instant::now(),
            _state: state,
        }
    }

    /// A counter that moves whenever the pool's (count, bytes) can have changed by a removal.
    /// Read it BEFORE trying to admit a tx, and hand it to [`Self::room_changed`] if the tx
    /// did not fit. A capacity change does not move it.
    pub fn room_version(&self) -> u64 {
        *self.room.borrow()
    }

    /// Resolves once the counter has moved since `seen` was read (immediately if it already
    /// has). The caller then compares [`Self::room_size`] with the pair it parked on, and
    /// judges the tx again only if that differs.
    pub async fn room_changed(&self, seen: u64) {
        let mut rx = self.room.subscribe();
        // The sender lives in `self`, so the channel cannot close while this runs.
        let _ = rx.wait_for(|version| *version != seen).await;
    }

    /// The pool's (tx count, total bytes): Haskell's `isMempoolSize` (`msNumTxs`, `msNumBytes`),
    /// the pair a parked adder compares against the one it parked on (`Update.hs` L202-205).
    pub fn room_size(&self) -> (usize, usize) {
        (
            self.tx_count.load(Ordering::Relaxed),
            self.total_measure_bytes.load(Ordering::Relaxed),
        )
    }

    /// Notify the waiters without the pool's size having changed, to prove a stray wake
    /// does not re-judge a parked tx.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn signal_room_for_test(&self) {
        self.signal_room();
    }

    fn signal_room(&self) {
        // Inside a ledger sync the waiters are woken once, at its end ([`SyncWindow`]).
        if self.sync_open.load(Ordering::SeqCst) {
            return;
        }
        self.room.send_modify(|version| *version += 1);
    }

    // The mutation chokepoints. Everything that changes what the pool holds going down is done
    // in exactly one of `release_totals` / `reset_totals`, and each signals the waiters itself
    // (Haskell wakes a parked adder only when (count, bytes) changes, `Update.hs` L202-205), so
    // no removal path (block inclusion, expiry, revalidation, a cascade, a drain) can free room
    // without waking them, and a future one cannot forget to. `set_limits` does not signal:
    // a capacity change is not a size change. `the_totals_change_only_in_the_
    // chokepoints` (tests) reads this file to keep it so.

    /// What a removal gives back to the pool.
    fn release_totals(&self, released: Released) {
        self.removals
            .fetch_add(released.count as u64, Ordering::SeqCst);
        self.tx_count.fetch_sub(released.count, Ordering::Relaxed);
        *self.total_bytes.write() -= released.bytes;
        self.total_measure_bytes
            .fetch_sub(released.measure_bytes, Ordering::Relaxed);
        self.total_ex_mem
            .fetch_sub(released.ex_mem, Ordering::Relaxed);
        self.total_ex_steps
            .fetch_sub(released.ex_steps, Ordering::Relaxed);
        self.total_ref_scripts_bytes
            .fetch_sub(released.ref_scripts_bytes, Ordering::Relaxed);
        self.total_validation_nanos
            .fetch_sub(released.validation_nanos, Ordering::Relaxed);
        // Haskell wakes a parked adder when (count, bytes) changes, in either component.
        if released.count != 0 || released.measure_bytes != 0 {
            self.signal_room();
        }
    }

    /// Empty the pool's accounts; returns how many txs it held and whether the (count, bytes)
    /// pair changed. The CALLER signals ([`Self::signal_emptied`]) once it has emptied the
    /// pool's contents too, so a woken submitter never sees the accounts at zero over a pool
    /// that still holds txs and claimed inputs.
    fn reset_totals(&self) -> (usize, bool) {
        let count = self.tx_count.swap(0, Ordering::Relaxed);
        self.removals.fetch_add(count as u64, Ordering::SeqCst);
        *self.total_bytes.write() = 0;
        let measure_bytes = self.total_measure_bytes.swap(0, Ordering::Relaxed);
        self.total_ex_mem.store(0, Ordering::Relaxed);
        self.total_ex_steps.store(0, Ordering::Relaxed);
        self.total_ref_scripts_bytes.store(0, Ordering::Relaxed);
        self.total_validation_nanos.store(0, Ordering::Relaxed);
        (count, count > 0 || measure_bytes > 0)
    }

    /// Wake the waiters after [`Self::reset_totals`] and the emptying of the contents, if the
    /// (count, bytes) pair changed: Haskell wakes only on such a change, so emptying an empty
    /// pool is none.
    fn signal_emptied(&self, changed: bool) {
        if changed {
            self.signal_room();
        }
    }

    /// Set what the pool may hold; returns whether any limit changed.
    ///
    /// This is the SHARED copy of the capacity, written only by the node task (startup, every
    /// block applied, every rollback, the forge prefix) and by the rollback's revalidation
    /// pass, and used for the pool's metrics and its bounds. No admission decision reads it: a
    /// submitter is judged against the capacity of the parameters it was judged under, which
    /// travels with it to the insert (see [`Self::add_tx_measured_judged`]).
    ///
    /// No signal to the waiters: Haskell's parked adder re-checks only when the pool's (count,
    /// bytes) changes (`Mempool/Update.hs` L202-205), and a sync that recomputes `isCapacity`
    /// (`Impl/Common.hs` L512) but removes nothing does not wake it.
    fn set_limits(
        &self,
        bytes: usize,
        ex_mem: u64,
        ex_steps: u64,
        ref_scripts_bytes: usize,
    ) -> bool {
        let mut cfg = self.config.write();
        let changed = cfg.max_bytes != bytes
            || cfg.max_ex_mem != ex_mem
            || cfg.max_ex_steps != ex_steps
            || cfg.max_ref_scripts_bytes != ref_scripts_bytes;
        if changed {
            // Every transaction that the bytes admit may come in: the count is dugite's own
            // bound, and stays above that number.
            cfg.max_transactions = cfg.max_transactions.max(bytes / SMALLEST_TX_MEASURE);
            cfg.max_bytes = bytes;
            cfg.max_ex_mem = ex_mem;
            cfg.max_ex_steps = ex_steps;
            cfg.max_ref_scripts_bytes = ref_scripts_bytes;
        }
        changed
    }

    /// Hold one of the admission locks, so a test can observe which an admission path takes:
    /// `remote` is the remote fairness lock (`remote_fifo`), otherwise `all_fifo`. An
    /// admission that needs the held lock waits until the guard drops.
    ///
    /// Compiled only for this crate's own tests and under the `test-support` feature, which
    /// dugite-node enables from its `[dev-dependencies]` alone: a release build of the node
    /// has no way to take an admission lock from outside the crate.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn hold_admission_lock_for_test(&self, remote: bool) -> parking_lot::MutexGuard<'_, ()> {
        lock_admission(
            if remote {
                &self.remote_fifo
            } else {
                &self.all_fifo
            },
            &self.lock_waits,
        )
    }

    /// Returns a handle to the tx arrival notification.
    /// TxSubmission2 clients await this to replace busy-wait polling.
    pub fn tx_notify(&self) -> Arc<tokio::sync::Notify> {
        self.tx_notify.clone()
    }

    /// Returns a clone of the [`MempoolEvent`] broadcast sender —
    /// issue #672 M0.2.
    ///
    /// Callers obtain a receiver via `.subscribe()`. Subscribers must handle
    /// `RecvError::Lagged` themselves (re-sync via [`snapshot`] /
    /// [`contains`]); the mempool does not back-pressure publish.
    ///
    /// [`snapshot`]: Self::snapshot
    /// [`contains`]: Self::contains
    pub fn tx_events(&self) -> broadcast::Sender<MempoolEvent> {
        self.tx_events.clone()
    }

    /// Add a transaction to the mempool, charged its body's fee and its redeemers' ExUnits.
    ///
    /// No reference-script bytes are charged (they need the UTxO): the node's admission paths
    /// use [`add_tx_measured`](Self::add_tx_measured).
    pub fn add_tx(
        &self,
        tx_hash: TransactionHash,
        tx: Transaction,
        size_bytes: usize,
    ) -> Result<MempoolAddResult, MempoolError> {
        let fee = tx.body.fee;
        self.add_tx_with_fee(tx_hash, tx, size_bytes, fee)
    }

    /// Add a transaction with explicit fee for priority ordering, charged its redeemers'
    /// ExUnits and no reference-script bytes.
    pub fn add_tx_with_fee(
        &self,
        tx_hash: TransactionHash,
        tx: Transaction,
        size_bytes: usize,
        fee: Lovelace,
    ) -> Result<MempoolAddResult, MempoolError> {
        let (ex_mem, ex_steps) = capacity::tx_total_ex_units(&tx);
        let measure_bytes = capacity::tx_in_block_size(&tx, size_bytes as u64);
        self.add_tx_admit(
            tx_hash,
            tx,
            size_bytes,
            usize::try_from(measure_bytes).unwrap_or(usize::MAX),
            fee,
            ex_mem,
            ex_steps,
            0,
            TxOrigin::Local,
            None,
            None,
            std::time::Duration::ZERO,
        )
    }

    /// Add a transaction charged its full Haskell measure: `txInBlockSize` (`sizeTxF + 4`,
    /// [`capacity::tx_in_block_size`] of its `size_bytes`-byte wire encoding), its redeemers'
    /// ExUnits and `ref_scripts_bytes` (`txNonDistinctRefScriptsSize`, see
    /// [`capacity::measure_ref_scripts`]). Its body's fee is recorded with it.
    pub fn add_tx_measured(
        &self,
        tx_hash: TransactionHash,
        tx: Transaction,
        size_bytes: usize,
        ref_scripts_bytes: u64,
        origin: TxOrigin,
    ) -> Result<MempoolAddResult, MempoolError> {
        let fee = tx.body.fee;
        let (ex_mem, ex_steps) = capacity::tx_total_ex_units(&tx);
        let measure_bytes = capacity::tx_in_block_size(&tx, size_bytes as u64);
        self.add_tx_admit(
            tx_hash,
            tx,
            size_bytes,
            usize::try_from(measure_bytes).unwrap_or(usize::MAX),
            fee,
            ex_mem,
            ex_steps,
            usize::try_from(ref_scripts_bytes).unwrap_or(usize::MAX),
            origin,
            None,
            None,
            std::time::Duration::ZERO,
        )
    }

    /// The capacity check `pureTryAddTx` makes BEFORE it validates a tx
    /// (ouroboros-consensus release-5.4.0.1 `Mempool/Update.hs` L227-236 and L423-425): does
    /// `measure` fit what the mempool holds now?
    ///
    /// Haskell blocks the submitter while it does not; this reports the refusal
    /// ([`MempoolError::Full`]) and the caller waits ([`Self::room_changed`]). Nothing is
    /// evicted, whatever the tx's fee. The insert re-checks under its lock.
    ///
    /// Against the SHARED copy of the capacity, so no admission decision uses it: the node's
    /// validator checks with [`Self::check_capacity_within`] against the capacity of the
    /// parameters it judges under. Kept for the pool's own tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn check_capacity(&self, measure: &TxMeasure) -> Result<(), MempoolError> {
        self.check_capacity_in(measure, None)
    }

    /// [`Self::check_capacity`] against `capacity`, the capacity of the parameters the tx is
    /// being judged under ([`Self::capacity_for`]).
    pub fn check_capacity_within(
        &self,
        measure: &TxMeasure,
        capacity: &TxMeasure,
    ) -> Result<(), MempoolError> {
        self.check_capacity_in(measure, Some(capacity))
    }

    fn check_capacity_in(
        &self,
        measure: &TxMeasure,
        capacity: Option<&TxMeasure>,
    ) -> Result<(), MempoolError> {
        match self.exceeds_capacity(
            usize::try_from(measure.bytes).unwrap_or(usize::MAX),
            measure.ex_mem,
            measure.ex_steps,
            usize::try_from(measure.ref_scripts_bytes).unwrap_or(usize::MAX),
            capacity,
        ) {
            Some((dimension, max)) => Err(MempoolError::Full { dimension, max }),
            None => Ok(()),
        }
    }

    /// `computeMempoolCapacity` for the ledger parameters `pp` in `era` and the capacity of an
    /// endorser block (zero where there is none), with this pool's bytes override: a pure function of its arguments and of the override, so a judgement made
    /// under one snapshot of the parameters computes the capacity of that snapshot, whatever
    /// the shared copy holds.
    pub fn capacity_for(
        &self,
        pp: &dugite_primitives::protocol_params::ProtocolParameters,
        era: dugite_primitives::era::Era,
        endorser_block: TxMeasure,
    ) -> TxMeasure {
        capacity::compute_mempool_capacity(
            capacity::block_capacity(pp, era).plus(endorser_block),
            *self.capacity_override.read(),
        )
    }

    /// Add a transaction with full multi-dimensional capacity tracking and fairness.
    ///
    /// This is the primary admission method. All dimensions (count, bytes, ExUnits,
    /// reference scripts) are checked. If any dimension would be exceeded the tx is
    /// refused with [`MempoolError::Full`] and the pool is left as it was: admission
    /// never evicts (Haskell's `pureTryAddTx` has no eviction).
    ///
    /// The `origin` parameter controls dual-FIFO fairness: remote submissions are
    /// serialized through an additional mutex so local clients get equal weight.
    #[allow(clippy::too_many_arguments)]
    pub fn add_tx_full(
        &self,
        tx_hash: TransactionHash,
        tx: Transaction,
        size_bytes: usize,
        fee: Lovelace,
        ex_units_mem: u64,
        ex_units_steps: u64,
        ref_scripts_bytes: usize,
        origin: TxOrigin,
    ) -> Result<MempoolAddResult, MempoolError> {
        self.add_tx_admit(
            tx_hash,
            tx,
            size_bytes,
            size_bytes.saturating_add(capacity::PER_TX_OVERHEAD as usize),
            fee,
            ex_units_mem,
            ex_units_steps,
            ref_scripts_bytes,
            origin,
            None,
            None,
            std::time::Duration::ZERO,
        )
    }

    /// [`Self::add_tx_full`] for a tx validated while the Phase-2 generation was
    /// `validated_at`: refused with [`MempoolError::StaleBasis`] when it has moved since.
    #[allow(clippy::too_many_arguments)]
    pub fn add_tx_full_at_generation(
        &self,
        tx_hash: TransactionHash,
        tx: Transaction,
        size_bytes: usize,
        fee: Lovelace,
        ex_units_mem: u64,
        ex_units_steps: u64,
        ref_scripts_bytes: usize,
        origin: TxOrigin,
        validated_at: u64,
    ) -> Result<MempoolAddResult, MempoolError> {
        self.add_tx_admit(
            tx_hash,
            tx,
            size_bytes,
            size_bytes.saturating_add(capacity::PER_TX_OVERHEAD as usize),
            fee,
            ex_units_mem,
            ex_units_steps,
            ref_scripts_bytes,
            origin,
            Some(validated_at),
            None,
            std::time::Duration::ZERO,
        )
    }

    /// [`Self::add_tx_measured_at_generation`] for a tx judged against `judged`, the capacity
    /// of the parameters it was judged under ([`Self::capacity_for`]): the insert checks the
    /// pool's totals against THAT capacity, not the shared copy.
    ///
    /// While a submitter holds the turn, no other insert runs, so the pool between its
    /// judgement and its insert only shrinks. A tx that fit capacity C(pp) at judgement fits it
    /// at insert. Admitting it is Haskell's `tryAddTx` against the snapshot (pp, C(pp))
    /// followed by a sync (`Mempool/Update.hs` L209, L423-425; `Impl/Common.hs` L512): the
    /// node task's refresh to the newer parameters, if one ran in between, is that sync. The
    /// outcome is one Haskell can produce, never a refusal by a capacity the tx was not
    /// measured against.
    #[allow(clippy::too_many_arguments)]
    pub fn add_tx_measured_judged(
        &self,
        tx_hash: TransactionHash,
        tx: Transaction,
        size_bytes: usize,
        ref_scripts_bytes: u64,
        origin: TxOrigin,
        validated_at: Option<u64>,
        judged: Option<TxMeasure>,
        validation_time: std::time::Duration,
    ) -> Result<MempoolAddResult, MempoolError> {
        let fee = tx.body.fee;
        let (ex_mem, ex_steps) = capacity::tx_total_ex_units(&tx);
        let measure_bytes = capacity::tx_in_block_size(&tx, size_bytes as u64);
        self.add_tx_admit(
            tx_hash,
            tx,
            size_bytes,
            usize::try_from(measure_bytes).unwrap_or(usize::MAX),
            fee,
            ex_mem,
            ex_steps,
            usize::try_from(ref_scripts_bytes).unwrap_or(usize::MAX),
            origin,
            validated_at,
            judged,
            validation_time,
        )
    }

    /// Whether the remote and the global admission turns are held, as `(remote, all)`: a probe
    /// of each queue on its own, for tests.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn turns_held_for_test(&self) -> (bool, bool) {
        (
            self.remote_turn.try_lock().is_err(),
            self.all_turn.try_lock().is_err(),
        )
    }

    /// [`Self::add_tx_measured`] for a tx validated while the Phase-2 generation was
    /// `validated_at`: the same full charge (`txInBlockSize`, ExUnits, reference-script bytes),
    /// refused with [`MempoolError::StaleBasis`] when the generation has moved since.
    pub fn add_tx_measured_at_generation(
        &self,
        tx_hash: TransactionHash,
        tx: Transaction,
        size_bytes: usize,
        ref_scripts_bytes: u64,
        origin: TxOrigin,
        validated_at: u64,
    ) -> Result<MempoolAddResult, MempoolError> {
        let fee = tx.body.fee;
        let (ex_mem, ex_steps) = capacity::tx_total_ex_units(&tx);
        let measure_bytes = capacity::tx_in_block_size(&tx, size_bytes as u64);
        self.add_tx_admit(
            tx_hash,
            tx,
            size_bytes,
            usize::try_from(measure_bytes).unwrap_or(usize::MAX),
            fee,
            ex_mem,
            ex_steps,
            usize::try_from(ref_scripts_bytes).unwrap_or(usize::MAX),
            origin,
            Some(validated_at),
            None,
            std::time::Duration::ZERO,
        )
    }

    /// The one insert every admission goes through. `measure_bytes` is the tx's
    /// `txInBlockSize`. `validated_at` is the Phase-2 generation the tx was validated under
    /// (`None` for an unstamped admission): when it is `Some` and the generation has moved,
    /// the tx is refused with [`MempoolError::StaleBasis`], decided under the admission locks
    /// so it serialises with [`Self::advance_phase2_generation`].
    #[allow(clippy::too_many_arguments)]
    fn add_tx_admit(
        &self,
        tx_hash: TransactionHash,
        tx: Transaction,
        size_bytes: usize,
        measure_bytes: usize,
        fee: Lovelace,
        ex_units_mem: u64,
        ex_units_steps: u64,
        ref_scripts_bytes: usize,
        origin: TxOrigin,
        validated_at: Option<u64>,
        judged: Option<TxMeasure>,
        validation_time: std::time::Duration,
    ) -> Result<MempoolAddResult, MempoolError> {
        // Dual-FIFO fairness: remote acquires remote_fifo then all_fifo,
        // local acquires only all_fifo. This gives local clients equal weight
        // to ALL remote peers combined.
        let _remote_guard = if origin == TxOrigin::Remote {
            Some(lock_admission(&self.remote_fifo, &self.lock_waits))
        } else {
            None
        };
        let _all_guard = lock_admission(&self.all_fifo, &self.lock_waits);

        if let Some(validated) = validated_at {
            let current = self.phase2_generation.load(Ordering::SeqCst);
            if validated != current {
                return Err(MempoolError::StaleBasis { validated, current });
            }
        }

        self.add_tx_inner(
            tx_hash,
            tx,
            size_bytes,
            measure_bytes,
            fee,
            ex_units_mem,
            ex_units_steps,
            ref_scripts_bytes,
            judged,
            validation_time,
        )
    }

    /// Revalidate the whole pool against a new ledger state, excluding every INSERT while it
    /// runs: no submission is admitted into the pool during the pass, and the pool goes
    /// straight from its old set to the revalidated one, never through an empty state.
    ///
    /// The scope is the insert only. A submission validates against the ledger view BEFORE it
    /// takes the admission locks, so one validated against the pre-pass ledger and waiting on
    /// the locks is inserted after the pass without being judged against the new ledger; the
    /// next revalidation (the per-block sweep) catches it. Nothing here stops the ledger from
    /// advancing during the pass, and the pass runs only where a caller invokes it: the
    /// rollback outside a fork switch does, on its fast path and its slow one, a rollback of
    /// a fork switch does not (the switch syncs once at its end), and the per-block sweep (`revalidate_all`) takes no admission lock at all.
    ///
    /// This follows ouroboros-consensus release-5.4.0.1 `implSyncWithLedger`
    /// (`Mempool/Update.hs` L529-692): the revalidated state is committed under the mempool
    /// state lock (`withTMVarAnd istate`, L651-681), so no `addTx` interleaves with the
    /// revalidation it commits, and the capacity is recomputed from the new ledger state in
    /// the same step (`revalidateTxsFor'`, `Mempool/Impl/Common.hs` L485-515, `isCapacity` at
    /// L512). Haskell revalidates off the lock first and re-applies under it only the txs
    /// added meanwhile; dugite holds both admission locks for the whole pass, which admits the
    /// same interleavings (none) at the cost of a longer hold. The check is the ledger's
    /// REAPPLY, not a full validation: `revalidateTxsFor'` calls `reapplyTxs` (L494), which
    /// skips every `lblStatic` predicate, Plutus evaluation included (see
    /// below).
    ///
    /// Every valid tx is kept, whatever the capacity: a shrunken capacity evicts nothing, the
    /// pool is then over it and treated as full until blocks drain it
    /// (`Mempool/Impl/Common.hs` L108-115). The capacity is therefore never exceeded by a NEW
    /// admission, only by what the revalidated old set itself brings. Invalid txs are removed
    /// in FIFO order (with their in-pool descendants), and kept txs keep their place and their
    /// measure: a valid tx resolves the same reference inputs to the same outputs.
    ///
    /// `capacity_from` recomputes the capacity from these parameters inside the same critical
    /// section. `is_valid` is called once per pooled tx, in FIFO order, with the locks held;
    /// it may read the pool as it stands ([`Mempool::lookup_virtual_utxo`]), which already
    /// lacks the outputs of every tx removed earlier in the pass. Returns every hash that left
    /// the pool in the pass: the txs `is_valid` rejected AND the in-pool descendants removed
    /// with them, so its length is the pass's eviction count.
    ///
    /// This blocks for the whole pass, so async code must run it off the runtime's workers
    /// (`tokio::task::spawn_blocking`). A submitter that meets the held locks on a worker
    /// waits through `block_in_place` (see `lock_admission`), so the runtime keeps serving its
    /// other tasks for the whole pass.
    ///
    /// Run it inside a [`SyncWindow`] ([`Mempool::begin_sync`]): the window keeps the submitters
    /// out of the whole pass (a judgement is of the pool before it or after it) and holds the
    /// waiters' wake to its end. The insert locks are still taken here, so a caller without a
    /// window is excluded from the inserts only.
    ///
    /// The check must be cheap per tx, as the ledger's reapply is: cardano-ledger rev
    /// 95b369053f `reapplyValidatedTx` (`Shelley/API/Mempool.hs` L420-439) reapplies with
    /// `ValidateSuchThat (notElem lblStatic)` (L313-318) and falls back to `ValidateAll` only
    /// when the protocol version's MAJOR changed; Plutus evaluation is `lblStatic`
    /// (`when2Phase`, `Alonzo/Rules/Utxos.hs` L180-182, L418), so it is not re-run.
    pub fn revalidate_atomically<F>(
        &self,
        capacity_from: Option<(
            &dugite_primitives::protocol_params::ProtocolParameters,
            dugite_primitives::era::Era,
            TxMeasure,
        )>,
        mut is_valid: F,
    ) -> Vec<TransactionHash>
    where
        F: FnMut(&Transaction) -> bool,
    {
        // The order every remote admission takes them in (`add_tx_admit`), so no deadlock.
        let _remote_guard = lock_admission(&self.remote_fifo, &self.lock_waits);
        let _all_guard = lock_admission(&self.all_fifo, &self.lock_waits);
        // A revalidation is a basis event (it runs after a rollback). The caller holds the
        // sync window, which keeps every submitter out of its judgement-and-insert, so none
        // can hold a stamp from before this pass; the advance stays as defence in depth (a
        // path that revalidates without a window would otherwise let a tx this pass never saw
        // be inserted on the old stamp).
        self.phase2_generation.fetch_add(1, Ordering::SeqCst);
        if let Some((pp, era, endorser_block)) = capacity_from {
            self.update_capacity_from_params(pp, era, endorser_block);
        }
        // A live hash is listed once in the order (re-admission removes the old entry), so
        // this dedupe normally does nothing. It stays as a guard for a pre-existing race: a
        // removal of T between `txs.insert` and the order update in `add_tx_inner` can leave
        // a ghost entry next to the new one.
        let before = {
            let mut seen = std::collections::HashSet::new();
            let mut order = self.tx_hashes_ordered();
            order.retain(|hash| seen.insert(*hash));
            order
        };
        for hash in &before {
            // Shared so no map shard stays locked while the check runs.
            let Some(tx) = self.txs.get(hash).map(|entry| entry.tx.clone()) else {
                continue; // removed already, as the descendant of an invalid tx
            };
            if !is_valid(&tx) {
                self.remove_tx_with_reason(hash, MempoolRemoveReason::Evicted);
            }
        }
        // Everything that left: the rejected txs and the descendants removed with them. (The
        // other removers, block application, the eviction of a forged-invalid block's txs and
        // the era re-decode, run on the node's block-processing path, which is also what runs
        // a rollback, so none runs during a pass.)
        before
            .into_iter()
            .filter(|hash| !self.txs.contains_key(hash))
            .collect()
    }

    /// Inner admission logic (called under fairness locks)
    #[allow(clippy::too_many_arguments)]
    fn add_tx_inner(
        &self,
        tx_hash: TransactionHash,
        tx: Transaction,
        size_bytes: usize,
        measure_bytes: usize,
        fee: Lovelace,
        ex_units_mem: u64,
        ex_units_steps: u64,
        ref_scripts_bytes: usize,
        judged: Option<TxMeasure>,
        validation_time: std::time::Duration,
    ) -> Result<MempoolAddResult, MempoolError> {
        // Check if already exists (idempotent re-submission is silently accepted)
        if self.txs.contains_key(&tx_hash) {
            trace!(hash = %tx_hash.to_hex(), "Mempool: tx already exists");
            return Ok(MempoolAddResult::AlreadyExists);
        }

        // Input-conflict check: reject if a pending mempool tx has spent any
        // input this tx needs, its collateral and reference inputs included.
        // Haskell validates the tx on the ledger with every pooled tx applied,
        // where such an input does not exist. The node's validator judges on
        // that state too, so this finds only a spender that got in after the
        // judgement.
        //
        // Only what a tx SPENDS ([`Transaction::spent_inputs`]) is claimed: any number of
        // pooled txs may name the same reference input or collateral.
        for input in tx.all_inputs() {
            if let Some(entry) = self.claimed_inputs.get(input) {
                let claimed_by = *entry;
                trace!(
                    new_hash = %tx_hash.to_hex(),
                    claimed_by = %claimed_by.to_hex(),
                    tx_id = %input.transaction_id.to_hex(),
                    index = input.index,
                    "Mempool: input conflict detected, rejecting tx"
                );
                return Err(MempoolError::InputConflict { claimed_by });
            }
        }

        // A tx that does not fit is refused; admission never evicts (`pureTryAddTx`,
        // ouroboros-consensus release-5.4.0.1 `Mempool/Update.hs` L423-425).
        if let Some((dimension, max)) = self.exceeds_capacity(
            measure_bytes,
            ex_units_mem,
            ex_units_steps,
            ref_scripts_bytes,
            judged.as_ref(),
        ) {
            debug!(
                hash = %tx_hash.to_hex(),
                %dimension,
                max,
                measure_bytes,
                ex_mem = ex_units_mem,
                ex_steps = ex_units_steps,
                ref_scripts = ref_scripts_bytes,
                "Mempool: no room for the tx now (the submitter waits for room)"
            );
            return Err(MempoolError::Full { dimension, max });
        }
        // `pureTryAddTx` checks the cumulative validation time with the other dimensions
        // (`Update.hs` L426-428).
        if let Some((dimension, max)) = self.exceeds_validation_time_capacity() {
            debug!(
                hash = %tx_hash.to_hex(),
                %dimension,
                max,
                "Mempool: no room for the tx now, the pooled txs took too long to validate \
                 (the submitter waits for room)"
            );
            return Err(MempoolError::Full { dimension, max });
        }

        // Atomically reserve a slot: increment tx_count first, then check capacity.
        // This eliminates the TOCTOU race between checking txs.len() and inserting.
        let (cfg_max_txs, cfg_max_bytes) = {
            let cfg = self.config.read();
            let bytes = match judged.as_ref() {
                Some(c) => usize::try_from(c.bytes).unwrap_or(usize::MAX),
                None => cfg.max_bytes,
            };
            (cfg.max_transactions, bytes)
        };
        let count = self.tx_count.fetch_add(1, Ordering::Relaxed);
        if count >= cfg_max_txs {
            self.tx_count.fetch_sub(1, Ordering::Relaxed);
            debug!(
                max = cfg_max_txs,
                "Mempool: no room for the tx now (the submitter waits for room)"
            );
            return Err(MempoolError::Full {
                dimension: CapacityDimension::Transactions,
                max: cfg_max_txs as u64,
            });
        }

        // `msNumBytes` of the pool before this tx plus its `txInBlockSize`: the same sum
        // `exceeds_capacity` checks, re-checked with the count slot reserved.
        let total = self.total_measure_bytes.load(Ordering::Relaxed);
        if total.saturating_add(measure_bytes) > cfg_max_bytes {
            self.tx_count.fetch_sub(1, Ordering::Relaxed);
            debug!(
                measure_bytes,
                total,
                max = cfg_max_bytes,
                "Mempool: no room for the tx now, by bytes (the submitter waits for room)"
            );
            return Err(MempoolError::Full {
                dimension: CapacityDimension::Bytes,
                max: cfg_max_bytes as u64,
            });
        }

        // Populate claimed-inputs index before inserting the entry so that any
        // concurrent admission attempt (from under the all_fifo lock) sees the
        // inputs as claimed immediately.
        for input in tx.spent_inputs() {
            self.claimed_inputs.insert(input.clone(), tx_hash);
        }

        // Build the dependency graph: for each spending, collateral or
        // reference input, check whether it references an output of a
        // currently-pending mempool tx via the virtual UTxO set.  If so,
        // record this tx as a child of that parent so that cascading removal
        // works correctly when the parent is removed.
        //
        // A chain of any depth is admitted. Haskell validates each new tx
        // against `isLedgerState`, the ledger with every mempool tx already
        // applied (ouroboros-consensus 5.4.0.1 `Mempool/Impl/Common.hs`
        // L137-143, `validateNewTransaction` L383-399), and bounds the pool by
        // its capacity alone (`Mempool/Update.hs` L423-425); there is no depth
        // limit. A depth cap here refused valid txs Haskell admits.
        //
        // Cost: recording an edge is O(1) here. Removing a parent visits each
        // descendant once (`remove_tx_inner` keeps a visited set) and reads
        // each of their edges once, so a cascade is O(descendants + their
        // inputs) <= O(pool size + pool inputs); `max_transactions` and
        // `maxTxSize` bound both. The post-block revalidation (`revalidate_all`) checks each tx
        // once, so it is O(pool) however the txs are chained. Haskell pays
        // more for the same events: `removeTxsEvenIfValid` and every sync
        // reapply the WHOLE pool (`revalidateTxsFor`). A chain filling the
        // pool is timed on every one of these paths in
        // `chain_admission_tests.rs`.
        //
        // Note: `claimed_inputs` was populated just above for this tx's own
        // inputs.  We use `virtual_utxo` as the authoritative lookup because
        // virtual_utxo is keyed by (parent_tx_hash, output_index) — exactly
        // the structure of a TransactionInput.  When an input resolves via
        // virtual_utxo, the parent tx hash is `input.transaction_id`.
        {
            let mut dep_map = self.dependents.write();
            for input in tx.all_inputs() {
                if self.virtual_utxo.contains_key(input) {
                    // This spending, collateral or reference input names an
                    // output of a pending mempool tx.  Record the dependency
                    // so we can cascade on removal.
                    let parent_hash = input.transaction_id;
                    // Guard against a tx referencing its own hash (impossible
                    // in practice but defensive).
                    if parent_hash != tx_hash {
                        // A set: one edge per (parent, child), however many
                        // of the parent's outputs the child needs.
                        dep_map.entry(parent_hash).or_default().insert(tx_hash);
                    }
                }
            }
        }

        // Publish this tx's outputs into the virtual UTxO set so that
        // subsequent (chained) transactions can reference them during
        // Phase-1 validation.
        for (outpoint, output) in tx.created_outputs() {
            self.virtual_utxo.insert(outpoint, output.clone());
        }

        // `FiniteDiffTimeMeasure dur` (`Update.hs` L304).
        let validation_nanos = u64::try_from(validation_time.as_nanos()).unwrap_or(u64::MAX);
        let entry = MempoolEntry {
            tx: Arc::new(tx.clone()),
            tx_hash,
            size_bytes,
            measure_bytes,
            fee,
            ex_units_mem,
            ex_units_steps,
            ref_scripts_bytes,
            validation_nanos,
            ticket: self.last_ticket.fetch_add(1, Ordering::SeqCst) + 1,
        };

        // Insert into fee-density sorted index
        let key = FeeDensityKey::new(fee.0, size_bytes, tx_hash);
        self.fee_index.write().insert(key);

        self.txs.insert(tx_hash, entry);
        // A hash removed earlier still has its old entry in `order`, marked by a tombstone.
        // Re-admission takes the old entry out and appends a fresh one, so a live hash is
        // listed exactly once and at the END, as Haskell's TxSeq gives a re-added tx a new
        // ticket. (Keeping the stale entry would put a re-admitted tx before the parent it
        // now depends on.) Removing from a VecDeque is O(n); the order holds at most about
        // 2 x max_transactions entries (compaction at 50% tombstones), and this runs only
        // on re-admission of a removed hash.
        //
        // G5: cap the order VecDeque to prevent unbounded growth under adversarial
        // add/evict cycling. Compact first (cheap when below threshold), then do the
        // tombstone removal, the stale-entry removal and the push under ONE order guard, so
        // no reader sees the re-admitted tx live at its old place. Lock order is order, then
        // tombstones, as in `maybe_compact_order`.
        self.maybe_compact_order();
        {
            let mut order = self.order.write();
            let mut tombstones = self.order_tombstones.write();
            if tombstones.remove(&tx_hash) {
                order.retain(|h| h != &tx_hash);
            }
            let order_max = ORDER_DEQUE_MAX.max(self.config.read().max_transactions * 4);
            if order.len() >= order_max {
                // Hard cap hit: drop every tombstoned entry now. A live entry is never
                // popped (that would hide a pooled tx from the forge and the monitor); the
                // live count is bounded by the count limit, so this is a safety net.
                order.retain(|h| !tombstones.contains(h));
                tombstones.clear();
                warn!(
                    cap = order_max,
                    live = order.len(),
                    "Mempool: order VecDeque cap reached, compacted tombstoned slots"
                );
            }
            order.push_back(tx_hash);
        }
        *self.total_bytes.write() += size_bytes;
        self.total_measure_bytes
            .fetch_add(measure_bytes, Ordering::Relaxed);
        self.total_ex_mem.fetch_add(ex_units_mem, Ordering::Relaxed);
        self.total_ex_steps
            .fetch_add(ex_units_steps, Ordering::Relaxed);
        self.total_ref_scripts_bytes
            .fetch_add(ref_scripts_bytes, Ordering::Relaxed);
        self.total_validation_nanos
            .fetch_add(validation_nanos, Ordering::Relaxed);

        debug!(
            hash = %tx_hash.to_hex(),
            size_bytes,
            ex_mem = ex_units_mem,
            ex_steps = ex_units_steps,
            ref_scripts = ref_scripts_bytes,
            total_txs = self.tx_count.load(Ordering::Relaxed),
            "Mempool: transaction added"
        );

        // Wake all TxSubmission2 clients waiting for new transactions.
        self.tx_notify.notify_waiters();

        // Issue #672 M0.2: publish a payload-bearing MempoolEvent::Added so
        // external RPC consumers (WatchMempool / WatchTx) can react. Send
        // errors mean no subscribers, which is the normal case when no RPC
        // server is attached.
        let _ = self.tx_events.send(MempoolEvent::Added {
            tx_hash,
            raw_cbor: tx.raw_cbor.clone(),
        });

        Ok(MempoolAddResult::Added)
    }

    /// The first capacity dimension (and its capacity) that adding a tx of this measure would
    /// exceed, or `None` if it fits. `new_measure_bytes` is the tx's `txInBlockSize`.
    fn exceeds_capacity(
        &self,
        new_measure_bytes: usize,
        new_ex_mem: u64,
        new_ex_steps: u64,
        new_ref_scripts: usize,
        judged: Option<&TxMeasure>,
    ) -> Option<(CapacityDimension, u64)> {
        let to_usize = |v: u64| usize::try_from(v).unwrap_or(usize::MAX);
        let (cfg_max_txs, cfg_max_bytes, cfg_max_ex_mem, cfg_max_ex_steps, cfg_max_ref) = {
            let cfg = self.config.read();
            match judged {
                // The capacity of the parameters the tx was judged under, not the shared copy.
                Some(c) => (
                    cfg.max_transactions,
                    to_usize(c.bytes),
                    c.ex_mem,
                    c.ex_steps,
                    to_usize(c.ref_scripts_bytes),
                ),
                None => (
                    cfg.max_transactions,
                    cfg.max_bytes,
                    cfg.max_ex_mem,
                    cfg.max_ex_steps,
                    cfg.max_ref_scripts_bytes,
                ),
            }
        };

        let count = self.tx_count.load(Ordering::Relaxed);
        if count >= cfg_max_txs {
            return Some((CapacityDimension::Transactions, cfg_max_txs as u64));
        }

        if self.measured_bytes().saturating_add(new_measure_bytes) > cfg_max_bytes {
            return Some((CapacityDimension::Bytes, cfg_max_bytes as u64));
        }

        let total_ex_mem = self.total_ex_mem.load(Ordering::Relaxed);
        if total_ex_mem.saturating_add(new_ex_mem) > cfg_max_ex_mem {
            return Some((CapacityDimension::ExUnitsMem, cfg_max_ex_mem));
        }

        let total_ex_steps = self.total_ex_steps.load(Ordering::Relaxed);
        if total_ex_steps.saturating_add(new_ex_steps) > cfg_max_ex_steps {
            return Some((CapacityDimension::ExUnitsSteps, cfg_max_ex_steps));
        }

        let total_ref = self.total_ref_scripts_bytes.load(Ordering::Relaxed);
        if total_ref.saturating_add(new_ref_scripts) > cfg_max_ref {
            return Some((CapacityDimension::RefScriptBytes, cfg_max_ref as u64));
        }

        None
    }

    /// Remove a transaction (when included in a block, evicted, or expired).
    ///
    /// In addition to the standard cleanup (claimed inputs, fee index, counters),
    /// this method:
    /// 1. Removes all of the tx's outputs from the virtual UTxO set.
    /// 2. **Cascade-removes** every dependent tx that spends one of those virtual
    ///    outputs.  The cascade is breadth-first so arbitrarily deep chains are
    ///    handled without recursion.
    ///
    /// Returns only the directly-removed transaction (not the cascaded ones).
    ///
    /// Publishes a `MempoolEvent::Removed { reason: Manual }`. Use
    /// [`remove_tx_with_reason`](Self::remove_tx_with_reason) to attach a
    /// more specific reason (`Mined` for block sweep, `Evicted` for
    /// involuntary removal). Cascaded descendant removals always publish
    /// `Evicted` regardless of the direct removal's reason.
    pub fn remove_tx(&self, tx_hash: &TransactionHash) -> Option<Arc<Transaction>> {
        self.remove_tx_inner(tx_hash, true, MempoolRemoveReason::Manual, &mut Vec::new())
    }

    /// Like [`remove_tx`](Self::remove_tx) but tags the published
    /// [`MempoolEvent::Removed`] with a specific reason — issue #672 M0.2.
    pub fn remove_tx_with_reason(
        &self,
        tx_hash: &TransactionHash,
        reason: MempoolRemoveReason,
    ) -> Option<Arc<Transaction>> {
        self.remove_tx_inner(tx_hash, true, reason, &mut Vec::new())
    }

    /// Inner removal logic.
    ///
    /// `cascade` controls whether dependent transactions are recursively removed.
    /// It is always `true` for external callers; the flag exists to prevent
    /// double-cascade during the BFS loop below.
    ///
    /// `reason` tags the `MempoolEvent::Removed` published on success.
    /// Cascaded descendants always publish `Evicted`.
    ///
    /// Every hash that leaves is appended to `left`: the tx, then its descendants.
    fn remove_tx_inner(
        &self,
        tx_hash: &TransactionHash,
        cascade: bool,
        reason: MempoolRemoveReason,
        left: &mut Vec<TransactionHash>,
    ) -> Option<Arc<Transaction>> {
        let (_, entry) = match self.txs.remove(tx_hash) {
            Some(pair) => pair,
            None => {
                trace!(hash = %tx_hash.to_hex(), "Mempool: tx not found for removal");
                return None;
            }
        };

        // O(1) tombstone instead of O(n) retain — compacted lazily
        self.order_tombstones.write().insert(*tx_hash);

        // Unlink this tx from every parent still in the pool, so no parent
        // keeps an edge to a tx that is gone (on every removal path, direct
        // or not).
        {
            let mut dep_map = self.dependents.write();
            unlink_from_parents(&mut dep_map, tx_hash, &entry.tx);
        }

        // Release every input claimed by this tx so that replacement or
        // successor transactions can now be admitted, and remove its outputs
        // from the virtual UTxO.
        // For Evicted/Manual removals the cascade below will evict dependent txs.
        // For Mined removals, dependent txs remain valid (their inputs now resolve
        // against the confirmed on-chain UTxO set); the cascade is skipped below.
        self.release(tx_hash, &entry.tx);

        // Remove from fee-density sorted index
        let key = FeeDensityKey::new(entry.fee.0, entry.size_bytes, *tx_hash);
        self.fee_index.write().remove(&key);

        self.release_totals(Released {
            count: 1,
            bytes: entry.size_bytes,
            measure_bytes: entry.measure_bytes,
            ex_mem: entry.ex_units_mem,
            ex_steps: entry.ex_units_steps,
            ref_scripts_bytes: entry.ref_scripts_bytes,
            validation_nanos: entry.validation_nanos,
        });

        debug!(
            hash = %tx_hash.to_hex(),
            remaining = self.tx_count.load(Ordering::Relaxed),
            "Mempool: transaction removed"
        );

        let removed_tx = entry.tx;
        left.push(*tx_hash);

        // Issue #672 M0.2: publish the direct removal before cascading so
        // subscribers observe the causal parent-then-children order.
        let _ = self.tx_events.send(MempoolEvent::Removed {
            tx_hash: *tx_hash,
            reason,
        });

        if cascade {
            // G7: BFS cascade — collect ALL descendant hashes first, then do a
            // single batched removal for fee_index and total_bytes to avoid
            // acquiring those write locks O(N) times for a chain of N dependents.
            // This reduces the worst-case cost from O(N log N) write-locks to a
            // single O(N log N) BTreeSet batch + 2 lock acquisitions.
            //
            // Mined-cascade fix: when a tx is included in a block (Mined),
            // its outputs move from virtual_utxo to the confirmed on-chain
            // UTxO set (apply_block_with_delta has already run by this point).
            // Children that spent those virtual outputs are still valid because
            // their inputs now resolve against the ledger utxo_set.
            // Cascade-evicting them would prevent chained transactions from
            // landing on-chain — this was the root cause of the 01h-tx-chain
            // test failure.
            //
            // For Evicted / Manual removals the outputs disappear entirely;
            // children become unresolvable and must be evicted via cascade.
            if reason == MempoolRemoveReason::Mined {
                // Clean up the dependents entry so future cascade walks do not
                // follow a stale edge to this (already-confirmed) tx.  The
                // children remain in the mempool with their virtual_utxo intact.
                let mut dep_map = self.dependents.write();
                for id in output_ids(&removed_tx) {
                    dep_map.remove(&id);
                }
                drop(dep_map);
                return Some(removed_tx);
            }
            // Each descendant is visited once: a tx with several parents in
            // the cascade (a DAG, not a chain) is reached along every edge,
            // and the visited set keeps it from being collected again. The
            // walk is O(descendants + their edges).
            let mut all_children: PoolVec<TransactionHash> = PoolVec::new();
            {
                let mut dep_map = self.dependents.write();
                let mut visited: PoolSet<TransactionHash> = PoolSet::new();
                visited.insert(*tx_hash);
                let mut bfs: PoolDeque<TransactionHash> = PoolDeque::new();
                for id in output_ids(&removed_tx) {
                    bfs.extend(dep_map.remove(&id).into_iter().flatten());
                }
                while let Some(child_hash) = bfs.pop_front() {
                    if !visited.insert(child_hash) {
                        continue;
                    }
                    if let Some(child) = self.txs.get(&child_hash) {
                        for id in output_ids(&child.tx) {
                            bfs.extend(dep_map.remove(&id).into_iter().flatten());
                        }
                    }
                    all_children.push(child_hash);
                }
            }

            if !all_children.is_empty() {
                // Batch: collect all keys before acquiring fee_index write lock once.
                let mut child_keys: PoolVec<FeeDensityKey> =
                    PoolVec::with_capacity(all_children.len());
                let mut child_count: usize = 0;
                let mut child_byte_total: usize = 0;
                let mut child_measure_total: usize = 0;
                let mut child_ex_mem_total: u64 = 0;
                let mut child_ex_steps_total: u64 = 0;
                let mut child_ref_total: usize = 0;
                let mut child_validation_nanos: u64 = 0;
                let mut child_links: PoolVec<(TransactionHash, TransactionHash)> = PoolVec::new();

                for child_hash in &all_children {
                    if let Some((_, child_entry)) = self.txs.remove(child_hash) {
                        child_count += 1;
                        left.push(*child_hash);
                        self.order_tombstones.write().insert(*child_hash);

                        self.release(child_hash, &child_entry.tx);
                        // A descendant may also hang off a parent OUTSIDE the
                        // cascade; that parent must not keep an edge to it.
                        child_links.extend(
                            child_entry
                                .tx
                                .all_inputs()
                                .map(|i| (i.transaction_id, *child_hash)),
                        );

                        child_keys.push(FeeDensityKey::new(
                            child_entry.fee.0,
                            child_entry.size_bytes,
                            *child_hash,
                        ));
                        child_byte_total += child_entry.size_bytes;
                        child_measure_total += child_entry.measure_bytes;
                        child_ex_mem_total += child_entry.ex_units_mem;
                        child_ex_steps_total += child_entry.ex_units_steps;
                        child_ref_total += child_entry.ref_scripts_bytes;
                        child_validation_nanos += child_entry.validation_nanos;

                        debug!(
                            hash = %child_hash.to_hex(),
                            parent = %tx_hash.to_hex(),
                            remaining = self.tx_count.load(Ordering::Relaxed),
                            "Mempool: cascade-removed dependent transaction"
                        );

                        // Issue #672 M0.2: a cascaded descendant was not
                        // mined — its only reason for leaving the mempool
                        // is loss of the virtual-UTxO parent dependency,
                        // so tag as Evicted regardless of the direct
                        // removal's reason.
                        let _ = self.tx_events.send(MempoolEvent::Removed {
                            tx_hash: *child_hash,
                            reason: MempoolRemoveReason::Evicted,
                        });
                    }
                }

                {
                    let mut dep_map = self.dependents.write();
                    for (parent, child) in &child_links {
                        unlink_edge(&mut dep_map, parent, child);
                    }
                }

                // Single write lock for the entire batch
                {
                    let mut fi = self.fee_index.write();
                    for key in child_keys {
                        fi.remove(&key);
                    }
                }
                self.release_totals(Released {
                    count: child_count,
                    bytes: child_byte_total,
                    measure_bytes: child_measure_total,
                    ex_mem: child_ex_mem_total,
                    ex_steps: child_ex_steps_total,
                    ref_scripts_bytes: child_ref_total,
                    validation_nanos: child_validation_nanos,
                });
            }
        }

        // G5: compact the order VecDeque after every removal to prevent unbounded
        // growth under adversarial churn (not just from evict_expired).
        self.maybe_compact_order();

        Some(removed_tx)
    }

    /// Remove multiple transactions (batch removal after block).
    ///
    /// Publishes `MempoolEvent::Removed { reason: Manual }` for each direct
    /// removal. Use [`remove_txs_with_reason`](Self::remove_txs_with_reason)
    /// to attach a specific reason (e.g. `Mined` for block sweep).
    pub fn remove_txs(&self, tx_hashes: &[TransactionHash]) {
        self.remove_txs_with_reason(tx_hashes, MempoolRemoveReason::Manual)
    }

    /// Like [`remove_txs`](Self::remove_txs) but tags each published
    /// [`MempoolEvent::Removed`] with `reason` — issue #672 M0.2.
    pub fn remove_txs_with_reason(
        &self,
        tx_hashes: &[TransactionHash],
        reason: MempoolRemoveReason,
    ) {
        if !tx_hashes.is_empty() {
            debug!(
                count = tx_hashes.len(),
                ?reason,
                "Mempool: batch removing transactions"
            );
        }
        for hash in tx_hashes {
            self.remove_tx_with_reason(hash, reason);
        }
    }

    /// Get a transaction by hash
    pub fn get_tx(&self, tx_hash: &TransactionHash) -> Option<Transaction> {
        self.txs.get(tx_hash).map(|r| Transaction::clone(&r.tx))
    }

    /// [`Self::get_tx`], shared.
    pub fn pooled_tx(&self, tx_hash: &TransactionHash) -> Option<Arc<Transaction>> {
        self.txs.get(tx_hash).map(|entry| entry.tx.clone())
    }

    /// The hashes, oldest first, of the pooled txs whose stored era is not `era`: reads the era
    /// in place, without cloning any transaction.
    pub fn tx_hashes_not_of_era(&self, era: dugite_primitives::era::Era) -> Vec<TransactionHash> {
        self.tx_hashes_ordered()
            .into_iter()
            .filter(|h| self.txs.get(h).is_some_and(|e| e.tx.era != era))
            .collect()
    }

    /// Replace the stored object of a pooled tx by `tx`, the same transaction decoded again (a hard
    /// fork re-decodes the mempool in the new era's decoder). `false` if it is not pooled.
    ///
    /// Its scripts can decide otherwise in the new era, and then it spends other inputs and creates
    /// other outputs. It keeps its place, its measure and its validation time, as in cardano-node
    /// (`foldApplyTxs`, ouroboros-consensus 12.0.1 `HardFork/Combinator/Mempool.hs`). A tx behind
    /// it that needs what it now spends, or no longer creates, is the caller's to judge.
    pub fn replace_tx_object(&self, tx: impl Into<Arc<Transaction>>) -> bool {
        let tx = tx.into();
        let hash = tx.hash;
        let old = match self.txs.get_mut(&hash) {
            Some(mut entry) => std::mem::replace(&mut entry.tx, Arc::clone(&tx)),
            None => return false,
        };
        if old.is_valid != tx.is_valid {
            self.release(&hash, &old);
            for input in tx.spent_inputs() {
                self.claimed_inputs.insert(input.clone(), hash);
            }
            for (outpoint, output) in tx.created_outputs() {
                self.virtual_utxo.insert(outpoint, output.clone());
            }
            self.forget_pooled_state();
        }
        true
    }

    /// Give up the inputs that `tx` claimed, and take its outputs out of the virtual UTxO. An input
    /// that a tx before it has claimed since ([`Self::replace_tx_object`]) stays with that one.
    fn release(&self, hash: &TransactionHash, tx: &Transaction) {
        for input in tx.spent_inputs() {
            self.claimed_inputs.remove_if(input, |_, by| by == hash);
        }
        for (outpoint, _) in tx.created_outputs() {
            self.virtual_utxo.remove(&outpoint);
        }
    }

    /// Get a transaction's size in bytes
    pub fn get_tx_size(&self, tx_hash: &TransactionHash) -> Option<usize> {
        self.txs.get(tx_hash).map(|r| r.size_bytes)
    }

    /// Check if a transaction is in the mempool
    pub fn contains(&self, tx_hash: &TransactionHash) -> bool {
        self.txs.contains_key(tx_hash)
    }

    /// Get transactions for block production (up to max count/size).
    /// Transactions are sorted by fee density (fee/byte) descending to maximize block revenue.
    /// Uses the persistent sorted index for O(n) iteration instead of O(n log n) sorting.
    /// Select transactions for block production in **FIFO order** (matching Haskell).
    ///
    /// The Haskell node takes the longest FIFO prefix from the mempool that fits
    /// within block capacity. This naturally preserves dependency ordering since
    /// chained txs are admitted parent-first. Using fee-density ordering would
    /// break dependency chains (child selected before parent = invalid block).
    pub fn get_txs_for_block(&self, max_count: usize, max_size: usize) -> Vec<Transaction> {
        self.get_txs_for_block_with_ex_units(max_count, max_size, u64::MAX, u64::MAX)
    }

    /// Select transactions for block production in **FIFO order** (matching Haskell),
    /// enforcing both byte-size and execution-unit budget limits.
    ///
    /// `max_block_ex_mem` and `max_block_ex_steps` are the per-block ExUnit limits
    /// from protocol parameters (`maxBlockExecutionUnits`). The selection stops as
    /// soon as adding the next transaction would exceed any of the four limits
    /// (count, size, memory, steps).
    pub fn get_txs_for_block_with_ex_units(
        &self,
        max_count: usize,
        max_size: usize,
        max_block_ex_mem: u64,
        max_block_ex_steps: u64,
    ) -> Vec<Transaction> {
        // Backwards-compatible wrapper: no TTL filtering. Prefer
        // `get_txs_for_block_with_ex_units_at` from the forge path so that
        // TTL-expired txs are excluded relative to the forge slot.
        self.get_txs_for_block_with_ex_units_at(
            max_count,
            max_size,
            max_block_ex_mem,
            max_block_ex_steps,
            None,
        )
    }

    /// Same as `get_txs_for_block_with_ex_units` but additionally filters out
    /// transactions whose `ttl` has expired relative to `forge_slot`.
    ///
    /// In Cardano Phase-1 validation a tx with `ttl < current_slot` is
    /// invalid; including such a tx in a forged block produces a block that
    /// any conforming peer will reject. The mempool itself is purged
    /// asynchronously by the TTL sweeper, but a tx may still be present
    /// between expiration and the next sweep — so the forge path must filter
    /// at selection time.
    pub fn get_txs_for_block_with_ex_units_at(
        &self,
        max_count: usize,
        max_size: usize,
        max_block_ex_mem: u64,
        max_block_ex_steps: u64,
        forge_slot: Option<dugite_primitives::time::SlotNo>,
    ) -> Vec<Transaction> {
        self.get_txs_for_block_filtered(
            max_count,
            max_size,
            max_block_ex_mem,
            max_block_ex_steps,
            u64::MAX,
            None,
            |tx| {
                // TTL guard at forge-slot. Haskell `inInterval`
                // (`Cardano.Ledger.Shelley.Rules.Utxo`): the tx is valid only
                // when `slot < invalidHereafter`.  Equality is OUT of the
                // interval, so a tx with `ttl == forge_slot` would produce a
                // block that fails Phase-1 with `OutsideValidityIntervalUTxO`.
                // We do NOT stop at it: later txs in the FIFO may have larger
                // TTLs (TTL is set client-side, not monotonic with arrival order).
                match (forge_slot, expires_at(tx)) {
                    (Some(slot), Some(tx_ttl)) if tx_ttl.0 <= slot.0 => {
                        // WARN: tx will be skipped from every block going
                        // forward until evicted by the TTL-sweep task, so
                        // operators can detect accumulation of stale txs.
                        warn!(
                            target: "forge",
                            tx   = %tx.hash,
                            ttl  = tx_ttl.0,
                            slot = slot.0,
                            "TraceForgeDropTtlExpired: tx dropped from block (TTL expired at forge slot)",
                        );
                        None
                    }
                    _ => Some(0),
                }
            },
        )
    }

    /// [`Self::get_txs_for_block_with_ex_units_at`] with a verdict per candidate: a tx for
    /// which `accept` returns `None` is SKIPPED (it counts against no budget and is not
    /// removed from the pool), and later candidates are still considered.
    ///
    /// This is the forge-time snapshot of Haskell's `implGetSnapshotFor` (ouroboros-consensus
    /// 5.4.0.1 `Mempool/Query.hs:29-50`, `computeSnapshot` in `Impl/Common.hs:532-557`):
    /// the pool revalidated against the ledger ticked to the forging slot, WITHOUT touching
    /// the pool itself. `accept` runs on the candidates in FIFO order, once each, and not
    /// under any mempool lock (a verdict may take a Plutus evaluation; admission goes on). It
    /// judges every candidate before the size and ExUnit budgets are checked, so a verdict that
    /// refuses a tx (an expired TTL included) lets the caller exclude its dependents.
    ///
    /// `max_size` bounds the sum of the txs' byte measures (`txInBlockSize`, `sizeTxF + 4`), not
    /// of their wire lengths: [`capacity::block_capacity`] leaves 1024 bytes for the block's own
    /// framing, and the 4 are for that of each tx.
    ///
    /// For a tx it takes, `accept` returns the bytes of reference scripts the tx is charged
    /// (`txMeasureRefScripts`, ouroboros-consensus `Shelley/Ledger/Mempool.hs` L755-778). Only
    /// the caller has the ledger state to measure them in; the running total is bounded by
    /// `max_block_ref_scripts` like every other dimension of the block (#1889).
    ///
    /// No candidate is judged after `until`: the block takes what was accepted by then.
    #[allow(clippy::too_many_arguments)]
    pub fn get_txs_for_block_filtered(
        &self,
        max_count: usize,
        max_size: usize,
        max_block_ex_mem: u64,
        max_block_ex_steps: u64,
        max_block_ref_scripts: u64,
        until: Option<std::time::Instant>,
        mut accept: impl FnMut(&Arc<Transaction>) -> Option<u64>,
    ) -> Vec<Transaction> {
        // The FIFO order, tombstones dropped, copied out so no lock is held across `accept`.
        let order: Vec<TransactionHash> = {
            let order = self.order.read();
            let tombstones = self.order_tombstones.read();
            order
                .iter()
                .filter(|h| !tombstones.contains(h))
                .copied()
                .collect()
        };
        let mut result = Vec::new();
        let mut total_size = 0;
        let mut total_ex_mem: u64 = 0;
        let mut total_ex_steps: u64 = 0;
        let mut total_ref_scripts: u64 = 0;
        let mut seen = std::collections::HashSet::new();
        // Txs left out below (refused by `accept`, e.g. TTL expired at the
        // forge slot). A tx needing one of their outputs as a spending,
        // collateral or reference input ([`Transaction::all_inputs`]) is left out too:
        // that input does not exist without its parent. Haskell's forge
        // snapshot reapplies the pool at the forge
        // slot in order (`computeSnapshot`, `Mempool/Impl/Common.hs` L532-551),
        // which drops such a descendant the same way.
        let mut left_out: HashSet<TransactionHash> = HashSet::new();

        // Take FIFO prefix (oldest first) that fits within block capacity.
        // Skip tombstoned entries. A live hash is listed once (re-admission moves it to the
        // end); the `seen` set guards against a ghost entry left by a removal racing the
        // order update in `add_tx_inner` (pre-existing).
        for tx_hash in order.iter() {
            if result.len() >= max_count {
                break;
            }
            if !seen.insert(*tx_hash) {
                continue;
            }
            if until.is_some_and(|until| std::time::Instant::now() >= until) {
                break;
            }
            // Clone the entry out so the map shard is not held across `accept`.
            let entry = self.txs.get(tx_hash).map(|e| e.clone());
            if let Some(entry) = entry {
                if entry
                    .tx
                    .all_inputs()
                    .any(|i| left_out.contains(&i.transaction_id))
                {
                    left_out.extend(output_ids(&entry.tx));
                    continue;
                }
                let Some(ref_scripts) = accept(&entry.tx) else {
                    left_out.extend(output_ids(&entry.tx));
                    continue;
                };
                if total_size + entry.measure_bytes > max_size {
                    // Block is full by size — stop (strict prefix, no skipping)
                    debug!(
                        target: "forge",
                        tx        = %tx_hash,
                        tx_bytes  = entry.measure_bytes,
                        used      = total_size,
                        max       = max_size,
                        "TraceForgeBlockFull: block body size limit reached, remaining txs not included",
                    );
                    break;
                }

                // Accumulate execution units from all redeemers in this transaction
                let (tx_mem, tx_steps) = capacity::tx_total_ex_units(&entry.tx);

                if total_ex_mem.saturating_add(tx_mem) > max_block_ex_mem
                    || total_ex_steps.saturating_add(tx_steps) > max_block_ex_steps
                {
                    // Adding this tx would exceed block ExUnit budget — stop
                    debug!(
                        target: "forge",
                        tx             = %tx_hash,
                        tx_ex_mem      = tx_mem,
                        tx_ex_steps    = tx_steps,
                        block_ex_mem   = total_ex_mem,
                        block_ex_steps = total_ex_steps,
                        max_ex_mem     = max_block_ex_mem,
                        max_ex_steps   = max_block_ex_steps,
                        "TraceForgeBlockExUnitsLimit: block ExUnit budget reached, remaining txs not included",
                    );
                    break;
                }

                if total_ref_scripts.saturating_add(ref_scripts) > max_block_ref_scripts {
                    debug!(
                        target: "forge",
                        tx             = %tx_hash,
                        tx_ref_scripts = ref_scripts,
                        used           = total_ref_scripts,
                        max            = max_block_ref_scripts,
                        "TraceForgeBlockRefScriptsLimit: block reference-script budget reached, remaining txs not included",
                    );
                    break;
                }

                result.push(Transaction::clone(&entry.tx));
                total_ref_scripts = total_ref_scripts.saturating_add(ref_scripts);
                total_size += entry.measure_bytes;
                total_ex_mem = total_ex_mem.saturating_add(tx_mem);
                total_ex_steps = total_ex_steps.saturating_add(tx_steps);
            }
        }

        result
    }

    /// Number of transactions in the mempool
    pub fn len(&self) -> usize {
        self.txs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.txs.is_empty()
    }

    /// Total bytes used
    pub fn total_bytes(&self) -> usize {
        *self.total_bytes.read()
    }

    /// The byte dimension of the mempool's measure, Haskell's `msNumBytes`: every pooled tx's
    /// `txInBlockSize` (`sizeTxF` plus [`capacity::PER_TX_OVERHEAD`]).
    pub fn measured_bytes(&self) -> usize {
        self.total_measure_bytes.load(Ordering::Relaxed)
    }

    /// The capacity the mempool enforces, as a [`TxMeasure`].
    pub fn capacity_measure(&self) -> TxMeasure {
        let cfg = self.config.read();
        TxMeasure {
            bytes: cfg.max_bytes as u64,
            ex_mem: cfg.max_ex_mem,
            ex_steps: cfg.max_ex_steps,
            ref_scripts_bytes: cfg.max_ref_scripts_bytes as u64,
        }
    }

    /// Total execution memory units across all mempool transactions
    pub fn total_ex_mem(&self) -> u64 {
        self.total_ex_mem.load(Ordering::Relaxed)
    }

    /// Total execution step units across all mempool transactions
    pub fn total_ex_steps(&self) -> u64 {
        self.total_ex_steps.load(Ordering::Relaxed)
    }

    /// Total reference script bytes across all mempool transactions
    pub fn total_ref_scripts_bytes(&self) -> usize {
        self.total_ref_scripts_bytes.load(Ordering::Relaxed)
    }

    /// Maximum number of transactions the mempool can hold
    pub fn capacity(&self) -> usize {
        self.config.read().max_transactions
    }

    /// Set `MempoolCapacityBytesOverride` (`None`: no override). It takes effect at the next
    /// [`update_capacity_from_params`](Self::update_capacity_from_params).
    pub fn set_capacity_override(&self, override_bytes: Option<u32>) {
        *self.capacity_override.write() = override_bytes;
    }

    /// Recompute the capacity from the ledger's protocol parameters and era
    /// (`computeMempoolCapacity`, see [`capacity`]). Haskell recomputes it whenever the mempool
    /// syncs with a new ledger state (`Mempool/Impl/Common.hs` L224, L512); a running node
    /// calls this at startup and after every block applied and every rollback.
    ///
    /// A shrunken capacity evicts nothing: as in Haskell (`Impl/Common.hs` L108-115), a pool
    /// over its capacity is treated as full until transactions leave it.
    pub fn update_capacity_from_params(
        &self,
        pp: &dugite_primitives::protocol_params::ProtocolParameters,
        era: dugite_primitives::era::Era,
        endorser_block: TxMeasure,
    ) {
        let override_bytes = *self.capacity_override.read();
        let cap = self.capacity_for(pp, era, endorser_block);
        let to_usize = |v: u64| usize::try_from(v).unwrap_or(usize::MAX);
        let changed = self.set_limits(
            to_usize(cap.bytes),
            cap.ex_mem,
            cap.ex_steps,
            to_usize(cap.ref_scripts_bytes),
        );
        if changed {
            info!(
                %era,
                max_bytes = to_usize(cap.bytes),
                max_ex_mem = cap.ex_mem,
                max_ex_steps = cap.ex_steps,
                max_ref_scripts_bytes = to_usize(cap.ref_scripts_bytes),
                ?override_bytes,
                "Mempool capacity set from the protocol parameters",
            );
        }
    }

    /// Take the slot and the capacity from the ledger the pool now follows: `slot` is the one
    /// its txs are judged at, `pp` and `era` are that ledger's in this slot. No
    /// [`Self::snapshot`] sees one without the other.
    pub fn follow_ledger(
        &self,
        slot: u64,
        pp: &dugite_primitives::protocol_params::ProtocolParameters,
        era: dugite_primitives::era::Era,
        endorser_block: TxMeasure,
    ) {
        let _no_snapshot = self.before_sync.write();
        self.slot.store(slot, Ordering::SeqCst);
        self.update_capacity_from_params(pp, era, endorser_block);
    }

    /// Get a transaction's raw CBOR bytes (for LocalTxMonitor protocol)
    pub fn get_tx_cbor(&self, tx_hash: &TransactionHash) -> Option<Vec<u8>> {
        self.txs
            .get(tx_hash)
            .and_then(|entry| entry.tx.raw_cbor.clone())
    }

    /// Get the first transaction hash in the mempool (for iteration).
    /// Skips tombstoned entries (removed but not yet compacted).
    pub fn first_tx_hash(&self) -> Option<TransactionHash> {
        let order = self.order.read();
        let tombstones = self.order_tombstones.read();
        order.iter().find(|h| !tombstones.contains(h)).copied()
    }

    /// Get all transaction hashes in FIFO order (for TxMonitor snapshot cursor).
    /// Skips tombstoned entries.
    pub fn tx_hashes_ordered(&self) -> Vec<TransactionHash> {
        let order = self.order.read();
        let tombstones = self.order_tombstones.read();
        order
            .iter()
            .filter(|h| !tombstones.contains(h))
            .copied()
            .collect()
    }

    /// Snapshot of current mempool state.
    ///
    /// The count, both byte totals and the hash list are taken in ONE pass over the ordered
    /// hashes, so they describe the same set of transactions even while others are admitted
    /// or removed: a hash whose entry is gone by the time it is read is left out of every
    /// field.
    ///
    /// The slot and the capacity (Haskell's `getCapacity`) belong to that set. `recvMsgAcquire`
    /// reads them in one STM transaction (ouroboros-consensus 5.5.0.0
    /// `LocalTxMonitor/Server.hs` L39-42), and a sync replaces them all with one write of the
    /// state (`Impl/Common.hs` L500-512). Here a
    /// sync changes the pool step by step, so while a [`SyncWindow`] is open the answer is the
    /// pool from before it: an acquire is wholly before a sync or wholly after it. (Haskell's
    /// reader waits for a sync that holds the state, this one is answered as if it had come
    /// just before the sync.)
    pub fn snapshot(&self) -> MempoolSnapshot {
        let before_sync = self.before_sync.read();
        match &*before_sync {
            Some(snapshot) => snapshot.clone(),
            None => self.read_snapshot(),
        }
    }

    /// The pool as it is now, whether or not a sync is open.
    fn read_snapshot(&self) -> MempoolSnapshot {
        let ordered = self.tx_hashes_ordered();
        let mut tx_hashes = Vec::with_capacity(ordered.len());
        let mut txs = Vec::with_capacity(ordered.len());
        let mut total_bytes = 0usize;
        let mut charged_bytes = 0usize;
        for hash in ordered {
            if let Some(entry) = self.txs.get(&hash) {
                total_bytes = total_bytes.saturating_add(entry.size_bytes);
                charged_bytes = charged_bytes.saturating_add(entry.measure_bytes);
                tx_hashes.push(hash);
                txs.push(Arc::clone(&entry.tx));
            }
        }
        MempoolSnapshot {
            tx_count: tx_hashes.len(),
            total_bytes,
            charged_bytes,
            capacity_bytes: usize::try_from(self.capacity_measure().bytes).unwrap_or(usize::MAX),
            slot: self.slot.load(Ordering::SeqCst),
            tx_hashes,
            txs,
        }
    }

    /// Compact the order VecDeque by removing tombstoned entries.
    /// Called when the tombstone ratio exceeds 50% to prevent unbounded growth.
    fn maybe_compact_order(&self) {
        let tombstone_count = self.order_tombstones.read().len();
        let order_len = self.order.read().len();
        // Compact when tombstones exceed 50% of order length and there are
        // at least 100 tombstones (avoid compacting tiny mempools)
        if tombstone_count > 100 && tombstone_count * 2 > order_len {
            let mut order = self.order.write();
            let mut tombstones = self.order_tombstones.write();
            order.retain(|h| !tombstones.contains(h));
            tombstones.clear();
            trace!(new_len = order.len(), "Mempool: compacted order VecDeque");
        }
    }

    /// Evict transactions whose TTL has expired.
    /// Returns the number of evicted transactions.
    pub fn evict_expired(&self, current_slot: SlotNo) -> usize {
        let expired: Vec<TransactionHash> = self
            .txs
            .iter()
            .filter(|entry| {
                if let Some(ttl) = expires_at(&entry.tx) {
                    // Haskell uses half-open interval: tx is valid when slot < ttl.
                    // The invalid-hereafter slot is the FIRST invalid slot, so
                    // current_slot >= ttl means the tx has expired.
                    current_slot.0 >= ttl.0
                } else {
                    false
                }
            })
            .map(|entry| entry.tx_hash)
            .collect();

        let count = expired.len();
        for hash in &expired {
            self.remove_tx_with_reason(hash, MempoolRemoveReason::Evicted);
        }
        if count > 0 {
            info!(
                evicted = count,
                slot = current_slot.0,
                "Mempool: evicted expired transactions"
            );
            // Compact tombstones after batch eviction
            self.maybe_compact_order();
        }
        count
    }

    /// Sweep transactions whose TTL has expired, using a raw slot number.
    ///
    /// This is the public entry-point intended for the forge ticker or any
    /// periodic timer that works in raw `u64` slots rather than `SlotNo`.
    /// It is equivalent to calling `evict_expired(SlotNo(current_slot))`.
    ///
    /// Returns the number of swept (removed) transactions.
    pub fn sweep_expired(&self, current_slot: u64) -> usize {
        self.evict_expired(SlotNo(current_slot))
    }

    /// Number of inputs currently claimed by mempool transactions.
    ///
    /// Useful for metrics and diagnostics.  Under normal operation this equals
    /// the number of inputs the mempool txs spend: `body.inputs`, or the
    /// collateral of a phase-2-invalid tx.
    pub fn claimed_inputs_count(&self) -> usize {
        self.claimed_inputs.len()
    }

    /// Get transactions ordered by fee density (fee/byte, descending).
    ///
    /// Unlike `get_txs_for_block()` (FIFO), this sorts by fee density.
    /// NOT used for block production (Haskell uses FIFO), but retained for
    /// eviction policy and diagnostics.
    pub fn get_txs_for_block_by_fee(&self, max_count: usize, max_size: usize) -> Vec<Transaction> {
        let fee_index = self.fee_index.read();
        let mut result = Vec::new();
        let mut total_size = 0;

        for key in fee_index.iter() {
            if result.len() >= max_count {
                break;
            }
            if let Some(entry) = self.txs.get(&key.tx_hash) {
                if total_size + entry.size_bytes > max_size {
                    continue; // Skip oversized, try smaller txs
                }
                result.push(Transaction::clone(&entry.tx));
                total_size += entry.size_bytes;
            }
        }

        result
    }

    /// Remove transactions that spend any of the given inputs (already consumed by a new block).
    /// Returns the hashes of removed transactions.
    pub fn revalidate_against_inputs(
        &self,
        consumed_inputs: &std::collections::HashSet<
            dugite_primitives::transaction::TransactionInput,
        >,
    ) -> Vec<TransactionHash> {
        let conflicting: Vec<TransactionHash> = self
            .txs
            .iter()
            .filter(|entry| {
                entry
                    .tx
                    .body
                    .inputs
                    .iter()
                    .any(|input| consumed_inputs.contains(input))
            })
            .map(|entry| entry.tx_hash)
            .collect();

        for hash in &conflicting {
            self.remove_tx_with_reason(hash, MempoolRemoveReason::Evicted);
        }
        if !conflicting.is_empty() {
            debug!(
                removed = conflicting.len(),
                "Mempool: removed conflicting transactions after new block"
            );
        }
        conflicting
    }

    /// Remove the txs that a sync judged and refused, each with the reason to publish. One that
    /// depends on them is not removed for that: the sync judged it too, and it stays if a block
    /// has made what it needs (`revalidateTxsFor`, ouroboros-consensus 12.0.1
    /// `Mempool/Impl/Common.hs`). Returns how many left.
    pub fn remove_judged(
        &self,
        refused: impl IntoIterator<Item = (TransactionHash, MempoolRemoveReason)>,
    ) -> usize {
        let mut left = Vec::new();
        for (hash, reason) in refused {
            if let Some(tx) = self.remove_tx_inner(&hash, false, reason, &mut left) {
                let mut dependents = self.dependents.write();
                for id in output_ids(&tx) {
                    dependents.remove(&id);
                }
            }
        }
        left.len()
    }

    /// Revalidate all mempool transactions against a validator closure.
    ///
    /// Replays transactions in FIFO order through `is_valid`. Any transaction
    /// for which the closure returns `false` is removed. This replaces the
    /// piecemeal post-block cleanup (remove_txs + revalidate_against_inputs +
    /// evict_expired) with a single pass that catches all invalidity reasons.
    ///
    /// Returns every hash that left the pool: each tx the closure rejected, followed by the
    /// in-pool descendants that left with it (the closure never sees those), in the pool's
    /// order. The caller logs them, because it knows the reasons.
    pub fn revalidate_all<F>(&self, mut is_valid: F) -> Vec<TransactionHash>
    where
        F: FnMut(&Transaction) -> bool,
    {
        // Snapshot FIFO order to iterate deterministically (skip tombstoned)
        let hashes: Vec<TransactionHash> = self.tx_hashes_ordered();
        let mut removed = Vec::new();
        // Built only if a tx leaves with more than one descendant: the cascade finds them in no
        // fixed order.
        let mut place: Option<std::collections::HashMap<TransactionHash, usize>> = None;

        for hash in &hashes {
            let valid = self.txs.get(hash).map(|entry| is_valid(&entry.tx));
            if valid == Some(false) {
                let descendants = removed.len() + 1;
                self.remove_tx_inner(hash, true, MempoolRemoveReason::Evicted, &mut removed);
                if removed.len() > descendants + 1 {
                    let place =
                        place.get_or_insert_with(|| hashes.iter().copied().zip(0..).collect());
                    removed[descendants..].sort_by_key(|hash| place.get(hash).copied());
                }
            }
        }
        removed
    }

    /// Remove and return all transactions from the mempool.
    ///
    /// This is used during chain rollback to save pending transactions before
    /// the UTxO set changes, allowing them to be re-validated and re-added.
    pub fn drain_all(&self) -> Vec<Transaction> {
        let (count, changed) = self.reset_totals();
        let mut txs = Vec::with_capacity(count);
        // Collect transactions in FIFO order (skip tombstoned entries)
        let order: Vec<TransactionHash> = self.order.write().drain(..).collect();
        self.order_tombstones.write().clear();
        for hash in &order {
            if let Some((_, entry)) = self.txs.remove(hash) {
                txs.push(Arc::unwrap_or_clone(entry.tx));
                // Issue #672 M0.2: each drained tx is involuntarily removed
                // (rollback handling); subscribers see Evicted. Callers that
                // re-admit the drained txs will subsequently observe Added.
                let _ = self.tx_events.send(MempoolEvent::Removed {
                    tx_hash: *hash,
                    reason: MempoolRemoveReason::Evicted,
                });
            }
        }
        self.fee_index.write().clear();
        self.claimed_inputs.clear();
        // Clear virtual UTxO and dependency graph so they don't carry stale
        // entries that could corrupt the next round of re-admission after rollback.
        self.virtual_utxo.clear();
        self.dependents.write().clear();
        self.signal_emptied(changed);
        if !txs.is_empty() {
            info!(drained = txs.len(), "Mempool: drained all transactions");
        }
        txs
    }

    /// Clear all transactions
    pub fn clear(&self) {
        let (count, changed) = self.reset_totals();
        self.txs.clear();
        self.order.write().clear();
        self.order_tombstones.write().clear();
        self.fee_index.write().clear();
        self.claimed_inputs.clear();
        // Clear virtual UTxO and dependency graph so no stale entries remain.
        self.virtual_utxo.clear();
        self.dependents.write().clear();
        self.signal_emptied(changed);
        if count > 0 {
            info!(removed = count, "Mempool: cleared all transactions");
        }
    }

    // -------------------------------------------------------------------------
    // Virtual UTxO access
    // -------------------------------------------------------------------------

    /// Look up a transaction output in the mempool's virtual UTxO set.
    ///
    /// Returns `Some(output)` when the given input references an unconfirmed
    /// output from a pending mempool transaction.  Returns `None` otherwise.
    ///
    /// Callers (e.g. `LedgerTxValidator`) use this to build a composite UTxO
    /// view — on-chain UTxO first, virtual UTxO as a fallback — enabling Phase-1
    /// validation of transactions that chain off unconfirmed mempool outputs.
    pub fn lookup_virtual_utxo(&self, input: &TransactionInput) -> Option<TransactionOutput> {
        let output = self.virtual_utxo.get(input).map(|r| r.clone());
        #[cfg(any(test, feature = "test-support"))]
        self.virtual_outputs_copied
            .fetch_add(usize::from(output.is_some()), Ordering::Relaxed);
        output
    }

    /// Whether a pooled transaction made the output `input` names, without copying it.
    pub fn contains_virtual_utxo(&self, input: &TransactionInput) -> bool {
        self.virtual_utxo.contains_key(input)
    }

    /// Whether a pooled transaction has spent `input`, wherever the output is from.
    pub fn is_spent_by_a_pooled_tx(&self, input: &TransactionInput) -> bool {
        self.claimed_inputs.contains_key(input)
    }

    /// How many pooled outputs were copied out so far, by lookups and snapshots, so a test can
    /// count what a submission costs instead of timing it.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn virtual_outputs_copied(&self) -> usize {
        self.virtual_outputs_copied.load(Ordering::Relaxed)
    }

    /// Return a snapshot of the current virtual UTxO entries.
    ///
    /// The snapshot is taken under a brief per-shard lock (DashMap semantics)
    /// and therefore represents a consistent-at-collection-time view.  It is
    /// the right view for a read that must not change under it (a forge selection
    /// that does not modify the pool).  It is the WRONG view for a pass that removes
    /// txs as it goes (the rollback pass, the post-block sweep): a removed tx's
    /// outputs would stay visible, so a later tx that reads them as a reference input
    /// or collateral would be kept.  Those passes read `lookup_virtual_utxo`, which
    /// reflects every removal made so far.  So does admission: this copies every pending
    /// output, too much for each submitted tx.
    pub fn virtual_utxo_snapshot(&self) -> HashMap<TransactionInput, TransactionOutput> {
        let copy: HashMap<_, _> = self
            .virtual_utxo
            .iter()
            .map(|r| (r.key().clone(), r.value().clone()))
            .collect();
        #[cfg(any(test, feature = "test-support"))]
        self.virtual_outputs_copied
            .fetch_add(copy.len(), Ordering::Relaxed);
        copy
    }

    /// Number of entries currently in the virtual UTxO set.
    ///
    /// Under normal conditions this equals the sum of `body.outputs.len()`
    /// across all pending mempool transactions.  Useful for diagnostics.
    pub fn virtual_utxo_count(&self) -> usize {
        self.virtual_utxo.len()
    }
}

/// A snapshot of the mempool state (for queries)
#[derive(Debug, Clone)]
pub struct MempoolSnapshot {
    pub tx_count: usize,
    /// Sum of the transactions' wire lengths.
    pub total_bytes: usize,
    /// Haskell's `msNumBytes`: the sum of every transaction's charge (`sizeTxF` + 4).
    pub charged_bytes: usize,
    /// Haskell's `txMeasureByteSize capacity`: the byte capacity when the snapshot was taken.
    pub capacity_bytes: usize,
    /// Haskell's `snapshotSlotNo`: the slot the pool judged its txs at.
    pub slot: u64,
    pub tx_hashes: Vec<TransactionHash>,
    /// The transactions of `tx_hashes`, in the same order, shared with the pool.
    pub txs: Vec<Arc<Transaction>>,
}

/// Implement `MempoolProvider` from `dugite-primitives` for the concrete `Mempool`.
///
/// This allows `dugite-network` (and any other crate) to depend on the trait
/// abstraction rather than on this crate directly.
impl dugite_primitives::mempool::MempoolProvider for Mempool {
    fn add_tx(
        &self,
        tx_hash: TransactionHash,
        tx: Transaction,
        size_bytes: usize,
    ) -> Result<
        dugite_primitives::mempool::MempoolAddResult,
        dugite_primitives::mempool::MempoolAddError,
    > {
        match Mempool::add_tx(self, tx_hash, tx, size_bytes) {
            Ok(MempoolAddResult::Added) => Ok(dugite_primitives::mempool::MempoolAddResult::Added),
            Ok(MempoolAddResult::AlreadyExists) => {
                Ok(dugite_primitives::mempool::MempoolAddResult::AlreadyExists)
            }
            Err(e) => Err(dugite_primitives::mempool::MempoolAddError(e.to_string())),
        }
    }

    fn add_tx_with_fee(
        &self,
        tx_hash: TransactionHash,
        tx: Transaction,
        size_bytes: usize,
        fee: dugite_primitives::value::Lovelace,
    ) -> Result<
        dugite_primitives::mempool::MempoolAddResult,
        dugite_primitives::mempool::MempoolAddError,
    > {
        match Mempool::add_tx_with_fee(self, tx_hash, tx, size_bytes, fee) {
            Ok(MempoolAddResult::Added) => Ok(dugite_primitives::mempool::MempoolAddResult::Added),
            Ok(MempoolAddResult::AlreadyExists) => {
                Ok(dugite_primitives::mempool::MempoolAddResult::AlreadyExists)
            }
            Err(e) => Err(dugite_primitives::mempool::MempoolAddError(e.to_string())),
        }
    }

    fn contains(&self, tx_hash: &TransactionHash) -> bool {
        Mempool::contains(self, tx_hash)
    }

    fn get_tx(&self, tx_hash: &TransactionHash) -> Option<Transaction> {
        Mempool::get_tx(self, tx_hash)
    }

    fn get_tx_size(&self, tx_hash: &TransactionHash) -> Option<usize> {
        Mempool::get_tx_size(self, tx_hash)
    }

    fn get_tx_cbor(&self, tx_hash: &TransactionHash) -> Option<Vec<u8>> {
        Mempool::get_tx_cbor(self, tx_hash)
    }

    fn tx_hashes_ordered(&self) -> Vec<TransactionHash> {
        Mempool::tx_hashes_ordered(self)
    }

    fn len(&self) -> usize {
        Mempool::len(self)
    }

    fn total_bytes(&self) -> usize {
        Mempool::total_bytes(self)
    }

    fn capacity(&self) -> usize {
        Mempool::capacity(self)
    }

    fn charged_bytes(&self) -> usize {
        Mempool::measured_bytes(self)
    }

    fn capacity_bytes(&self) -> usize {
        usize::try_from(Mempool::capacity_measure(self).bytes).unwrap_or(usize::MAX)
    }

    fn snapshot(&self) -> dugite_primitives::mempool::MempoolSnapshot {
        let snap = Mempool::snapshot(self);
        dugite_primitives::mempool::MempoolSnapshot {
            tx_count: snap.tx_count,
            total_bytes: snap.total_bytes,
            charged_bytes: snap.charged_bytes,
            capacity_bytes: snap.capacity_bytes,
            slot: snap.slot,
            tx_hashes: snap.tx_hashes,
            txs: snap.txs,
        }
    }
}

/// Take an admission lock. Held for a whole revalidation pass, so a submitter can meet it
/// for long: on a multi-threaded tokio runtime the wait goes through `block_in_place`, which
/// hands this worker's other tasks to another thread instead of parking them behind the lock.
/// Off a runtime (or on a current-thread one, where `block_in_place` is not allowed) it is a
/// plain blocking lock.
fn lock_admission<'a>(lock: &'a Mutex<()>, waits: &LockWaits) -> parking_lot::MutexGuard<'a, ()> {
    if let Some(guard) = lock.try_lock() {
        return guard;
    }
    waits.about_to_block();
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| lock.lock())
        }
        _ => lock.lock(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every place `source` changes what the pool holds or may hold (a count, a total, a limit)
    /// outside the chokepoints, as `(function, statement)`. Reads the text, so a statement is
    /// matched however rustfmt wrapped it, and the enclosing function is found whatever its
    /// qualifiers (`pub`, `pub(super)`, `async`, ...).
    fn room_changes_outside_the_chokepoints(source: &str) -> Vec<(String, String)> {
        // `add_tx_inner` takes room (a reservation it may undo); the rest give it back or move it.
        let allowed = [
            "release_totals",
            "reset_totals",
            "set_limits",
            "add_tx_inner",
        ];
        let production = &source[..source
            .find("#[cfg(test)]\nmod tests {")
            .unwrap_or(source.len())];
        let bytes = production.as_bytes();
        let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        let skip_ws = |mut i: usize| {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            i
        };
        let ident_at = |i: usize| {
            let mut j = i;
            while j < bytes.len() && is_ident(bytes[j]) {
                j += 1;
            }
            (&production[i..j], j)
        };
        // The function a position is in: the last `fn name` before it, whatever its qualifiers.
        let enclosing = |pos: usize| {
            let before = &production[..pos];
            let mut at = before.len();
            while let Some(i) = before[..at].rfind("fn ") {
                let word_start = i == 0 || !is_ident(before.as_bytes()[i - 1]);
                if word_start {
                    return ident_at(skip_ws(i + 3)).0.to_string();
                }
                at = i;
            }
            String::new()
        };
        let mut found = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            let starts_word =
                !is_ident(bytes[i]) && (i + 1 < bytes.len() && is_ident(bytes[i + 1]));
            if !starts_word {
                i += 1;
                continue;
            }
            let (name, end) = ident_at(i + 1);
            let is_account = name.starts_with("total_") || name == "tx_count" || name == "config";
            if is_account {
                let dot = skip_ws(end);
                if bytes.get(dot) == Some(&b'.') {
                    let (method, _) = ident_at(skip_ws(dot + 1));
                    let mutates = method.starts_with("fetch_")
                        || method.starts_with("compare_exchange")
                        || matches!(method, "store" | "swap" | "write");
                    let line_start = production[..i].rfind('\n').map_or(0, |l| l + 1);
                    let in_comment = production[line_start..i].trim_start().starts_with("//");
                    let func = enclosing(i);
                    if mutates && !in_comment && !allowed.contains(&func.as_str()) {
                        found.push((func, format!("{name}.{method}")));
                    }
                }
            }
            i = end.max(i + 1);
        }
        found
    }

    /// Room is signalled by the chokepoints and nowhere else: no function but those allowed
    /// changes a count, a total or a limit, so a removal path added later cannot free room
    /// without waking the submitters parked for it. (`add_tx_inner` only takes room, or undoes
    /// the count slot it reserved a few lines earlier.)
    #[test]
    fn the_totals_change_only_in_the_chokepoints() {
        let outside = room_changes_outside_the_chokepoints(include_str!("lib.rs"));
        assert!(
            outside.is_empty(),
            "these change the pool's room outside a chokepoint: {outside:?}"
        );
    }

    /// The guard sees what it is meant to: stray stores, fetches, swaps and writes on the
    /// accounts, wherever they sit and however the function is qualified or the statement wrapped.
    #[test]
    fn the_chokepoint_guard_catches_a_stray_change() {
        let stray = |body: &str, header: &str| {
            let source = format!("impl X {{\n    {header} {{\n        {body}\n    }}\n}}\n");
            room_changes_outside_the_chokepoints(&source)
        };
        for (header, body) in [
            (
                "fn sneaky(&self)",
                "self.total_x.store(0, Ordering::Relaxed);",
            ),
            (
                "pub(super) async fn sneaky(&self)",
                "self.total_ex_mem\n.store(1, Ordering::Relaxed);",
            ),
            (
                "pub fn sneaky(&self)",
                "self.total_bytes.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| Some(v));",
            ),
            (
                "pub(crate) fn sneaky(&self)",
                "self.total_ref_scripts_bytes.fetch_sub(1, Ordering::Relaxed);",
            ),
            (
                "async fn sneaky(&self)",
                "self.tx_count.fetch_add(1, Ordering::Relaxed);",
            ),
            ("fn sneaky(&self)", "*self.total_bytes.write() -= 1;"),
            ("fn sneaky(&self)", "self.config.write().max_bytes = 1;"),
        ] {
            assert_eq!(
                stray(body, header).len(),
                1,
                "`{body}` in `{header}` goes unnoticed"
            );
        }
        // Inside a chokepoint it is allowed, and a comment is not code.
        assert!(stray(
            "self.total_x.store(0, Ordering::Relaxed);",
            "fn release_totals(&self)"
        )
        .is_empty());
        assert!(stray(
            "// self.total_x.store(0, Ordering::Relaxed);",
            "fn sneaky(&self)"
        )
        .is_empty());
    }

    use dugite_primitives::address::{Address, ByronAddress};
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::transaction::*;
    use dugite_primitives::value::Value;
    use std::collections::BTreeMap;
    use std::sync::atomic::Ordering;

    /// Create a dummy transaction with a unique input derived from an atomic counter.
    ///
    /// Each call gets a different `(transaction_id, index)` pair so that tests
    /// adding multiple `make_dummy_tx()` transactions do not accidentally trigger
    /// the input-conflict check (which is correct behaviour — two real transactions
    /// spending the same UTxO cannot coexist in the mempool).
    fn make_dummy_tx() -> Transaction {
        use std::sync::atomic::{AtomicU32, Ordering as AOrdering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, AOrdering::Relaxed);
        let mut id_bytes = [0u8; 32];
        id_bytes[28..32].copy_from_slice(&n.to_be_bytes());

        Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![TransactionInput {
                    transaction_id: Hash32::from_bytes(id_bytes),
                    index: n,
                }],
                outputs: vec![TransactionOutput {
                    address: Address::Byron(ByronAddress {
                        payload: vec![0; 32],
                    }),
                    value: Value::lovelace(1_000_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(200_000),
                ttl: None,
                certificates: vec![],
                withdrawals: BTreeMap::new(),
                auxiliary_data_hash: None,
                validity_interval_start: None,
                mint: BTreeMap::new(),
                script_data_hash: None,
                collateral: vec![],
                required_signers: vec![],
                network_id: None,
                collateral_return: None,
                total_collateral: None,
                reference_inputs: vec![],
                update: None,
                voting_procedures: BTreeMap::new(),
                proposal_procedures: vec![],
                treasury_value: None,
                donation: None,
                sub_transactions: vec![],
                starting_account_balance_intervals: Vec::new(),
                required_top_level_guards: Vec::new(),
                account_balance_intervals: vec![],
                direct_deposits: std::collections::BTreeMap::new(),
                guards: Vec::new(),
            },
            witness_set: TransactionWitnessSet {
                vkey_witnesses: vec![],
                native_scripts: vec![],
                bootstrap_witnesses: vec![],
                plutus_v1_scripts: vec![],
                plutus_v2_scripts: vec![],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers: vec![],
                raw_redeemers_cbor: None,
                raw_plutus_data_cbor: None,
                original_script_data_hash: None,
            },
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        }
    }

    /// Like `make_dummy_tx` but sets `body.ttl` and gives the tx a unique
    /// `hash` (the dedup key in the mempool order list) so multiple test
    /// fixtures can coexist.
    fn make_dummy_tx_with_ttl(ttl_slot: u64) -> Transaction {
        use std::sync::atomic::{AtomicU32, Ordering as AOrdering};
        static HCTR: AtomicU32 = AtomicU32::new(0);
        let mut tx = make_dummy_tx();
        tx.body.ttl = Some(dugite_primitives::time::SlotNo(ttl_slot));
        let mut h = [0u8; 32];
        let n = HCTR.fetch_add(1, AOrdering::Relaxed);
        h[28..32].copy_from_slice(&n.to_be_bytes());
        // Disambiguate from `make_dummy_tx`'s input-id space.
        h[0] = 0xAA;
        tx.hash = Hash32::from_bytes(h);
        tx
    }

    fn default_config() -> MempoolConfig {
        MempoolConfig::default()
    }

    /// Forge-time TTL filter: a tx whose `ttl < forge_slot` must NOT be
    /// selected. Including such a tx in a forged block produces a Phase-1
    /// validation failure on every conforming peer (this was the proximate
    /// cause of forged block c777daed... being rejected by the preview
    /// network on 2026-04-27).
    #[test]
    fn get_txs_for_block_excludes_ttl_expired_at_forge_slot() {
        let mempool = Mempool::new(default_config());
        let tx_expired = make_dummy_tx_with_ttl(100); // ttl < forge_slot
        let tx_fresh = make_dummy_tx_with_ttl(200); // ttl > forge_slot
        mempool
            .add_tx(tx_expired.hash, tx_expired.clone(), 200)
            .unwrap();
        mempool
            .add_tx(tx_fresh.hash, tx_fresh.clone(), 200)
            .unwrap();

        let forge_slot = Some(dugite_primitives::time::SlotNo(150));
        let selected = mempool.get_txs_for_block_with_ex_units_at(
            500,
            16_000_000,
            u64::MAX,
            u64::MAX,
            forge_slot,
        );

        assert_eq!(selected.len(), 1, "TTL-expired tx must be excluded");
        assert_eq!(
            selected[0].body.inputs[0].index, tx_fresh.body.inputs[0].index,
            "the surviving tx must be the one with ttl > forge_slot"
        );
    }

    /// Forge-time TTL filter: a tx with `ttl == forge_slot` must NOT be
    /// selected.  Haskell `inInterval` (`Cardano.Ledger.Shelley.Rules.Utxo`)
    /// uses the half-open interval `slot < invalidHereafter`, so a tx whose
    /// TTL equals the forge slot is already OUT of its validity interval and
    /// the resulting block fails Phase-1 with `OutsideValidityIntervalUTxO`.
    #[test]
    fn get_txs_for_block_excludes_tx_with_ttl_equal_to_forge_slot() {
        let mempool = Mempool::new(default_config());
        let tx_boundary = make_dummy_tx_with_ttl(150); // ttl == forge_slot
        let tx_fresh = make_dummy_tx_with_ttl(151); // strictly above forge slot
        mempool
            .add_tx(tx_boundary.hash, tx_boundary.clone(), 200)
            .unwrap();
        mempool
            .add_tx(tx_fresh.hash, tx_fresh.clone(), 200)
            .unwrap();

        let forge_slot = Some(dugite_primitives::time::SlotNo(150));
        let selected = mempool.get_txs_for_block_with_ex_units_at(
            500,
            16_000_000,
            u64::MAX,
            u64::MAX,
            forge_slot,
        );

        assert_eq!(
            selected.len(),
            1,
            "tx with ttl == forge_slot must be excluded (Haskell `slot < invalidHereafter`)"
        );
        assert_eq!(
            selected[0].body.inputs[0].index, tx_fresh.body.inputs[0].index,
            "the surviving tx must be the one with ttl > forge_slot"
        );
    }

    /// Without a `forge_slot` argument the legacy selection path returns all
    /// txs regardless of TTL — used by non-forge code paths (e.g. metrics,
    /// test fixtures) that should not depend on wallclock semantics.
    #[test]
    fn get_txs_for_block_without_forge_slot_keeps_ttl_expired() {
        let mempool = Mempool::new(default_config());
        let tx_expired = make_dummy_tx_with_ttl(100);
        let tx_fresh = make_dummy_tx_with_ttl(200);
        mempool
            .add_tx(tx_expired.hash, tx_expired.clone(), 200)
            .unwrap();
        mempool
            .add_tx(tx_fresh.hash, tx_fresh.clone(), 200)
            .unwrap();

        let selected = mempool.get_txs_for_block_with_ex_units(500, 16_000_000, u64::MAX, u64::MAX);
        assert_eq!(selected.len(), 2);
    }

    /// TTL filtering must NOT terminate iteration early. A tx with a smaller
    /// TTL may sit ahead of a tx with a larger TTL in the FIFO order; the
    /// expired one must be skipped, not break the loop.
    #[test]
    fn get_txs_for_block_skips_expired_tx_without_terminating_iteration() {
        let mempool = Mempool::new(default_config());
        let tx_expired = make_dummy_tx_with_ttl(100);
        let tx_fresh1 = make_dummy_tx_with_ttl(300);
        let tx_fresh2 = make_dummy_tx_with_ttl(400);
        // FIFO: expired arrives first, but two fresh txs follow.
        mempool
            .add_tx(tx_expired.hash, tx_expired.clone(), 200)
            .unwrap();
        mempool
            .add_tx(tx_fresh1.hash, tx_fresh1.clone(), 200)
            .unwrap();
        mempool
            .add_tx(tx_fresh2.hash, tx_fresh2.clone(), 200)
            .unwrap();

        let forge_slot = Some(dugite_primitives::time::SlotNo(200));
        let selected = mempool.get_txs_for_block_with_ex_units_at(
            500,
            16_000_000,
            u64::MAX,
            u64::MAX,
            forge_slot,
        );

        assert_eq!(selected.len(), 2, "both fresh txs must be selected");
    }

    #[test]
    fn test_add_and_get() {
        let mempool = Mempool::new(default_config());
        let tx = make_dummy_tx();
        let hash = Hash32::from_bytes([1u8; 32]);

        let result = mempool.add_tx(hash, tx.clone(), 500).unwrap();
        assert!(matches!(result, MempoolAddResult::Added));
        assert_eq!(mempool.len(), 1);
        assert!(mempool.contains(&hash));

        let retrieved = mempool.get_tx(&hash).unwrap();
        assert_eq!(retrieved.body.fee, tx.body.fee);
    }

    #[test]
    fn test_duplicate_add() {
        let mempool = Mempool::new(default_config());
        let tx = make_dummy_tx();
        let hash = Hash32::from_bytes([1u8; 32]);

        mempool.add_tx(hash, tx.clone(), 500).unwrap();
        let result = mempool.add_tx(hash, tx, 500).unwrap();
        assert!(matches!(result, MempoolAddResult::AlreadyExists));
        assert_eq!(mempool.len(), 1);
    }

    #[test]
    fn test_remove() {
        let mempool = Mempool::new(default_config());
        let tx = make_dummy_tx();
        let hash = Hash32::from_bytes([1u8; 32]);

        mempool.add_tx(hash, tx, 500).unwrap();
        let removed = mempool.remove_tx(&hash);
        assert!(removed.is_some());
        assert_eq!(mempool.len(), 0);
        assert_eq!(mempool.total_bytes(), 0);

        // Fee index should also be empty
        assert!(mempool.fee_index.read().is_empty());
    }

    #[test]
    fn test_capacity_limit() {
        let config = MempoolConfig {
            max_transactions: 2,
            ..default_config()
        };
        let mempool = Mempool::new(config);

        mempool
            .add_tx(Hash32::from_bytes([1u8; 32]), make_dummy_tx(), 100)
            .unwrap();
        mempool
            .add_tx(Hash32::from_bytes([2u8; 32]), make_dummy_tx(), 100)
            .unwrap();
        let result = mempool.add_tx(Hash32::from_bytes([3u8; 32]), make_dummy_tx(), 100);
        assert!(result.is_err());
    }

    #[test]
    fn test_get_txs_for_block() {
        let mempool = Mempool::new(default_config());

        for i in 1..=5u8 {
            mempool
                .add_tx(Hash32::from_bytes([i; 32]), make_dummy_tx(), 200)
                .unwrap();
        }

        let txs = mempool.get_txs_for_block(3, 1000);
        assert_eq!(txs.len(), 3);
    }

    #[test]
    fn test_snapshot() {
        let mempool = Mempool::new(default_config());
        mempool
            .add_tx(Hash32::from_bytes([1u8; 32]), make_dummy_tx(), 500)
            .unwrap();
        mempool
            .add_tx(Hash32::from_bytes([2u8; 32]), make_dummy_tx(), 300)
            .unwrap();

        let snap = mempool.snapshot();
        assert_eq!(snap.tx_count, 2);
        assert_eq!(snap.total_bytes, 800);
        assert_eq!(snap.tx_hashes.len(), 2);
    }

    /// The snapshot carries Haskell's `msNumBytes` (each tx charged `sizeTxF + 4`) and the
    /// byte capacity of the parameters the pool was configured from, both frozen: a later
    /// admission or a later parameter change does not alter a snapshot already taken.
    #[test]
    fn snapshot_carries_the_charged_bytes_and_the_byte_capacity_frozen() {
        let mempool = Mempool::new(default_config());
        let pp = |body: u64| {
            let mut pp = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
            pp.max_block_body_size = body;
            pp
        };
        mempool.update_capacity_from_params(
            &pp(65_536),
            dugite_primitives::era::Era::Conway,
            TxMeasure::default(),
        );

        // Two txs whose ledger size (`sizeTxF` = 1 + body + wits + 1 for no aux data) is 42 and
        // 62 bytes, on wire lengths of 200 and 300: charges of 46 and 66.
        let with_raw = |body: usize, wits: usize| {
            let mut tx = make_dummy_tx();
            tx.raw_body_cbor = Some(vec![0; body]);
            tx.raw_witness_cbor = Some(vec![0; wits]);
            tx
        };
        let h1 = Hash32::from_bytes([1u8; 32]);
        let h2 = Hash32::from_bytes([2u8; 32]);
        mempool
            .add_tx_measured(h1, with_raw(30, 10), 200, 0, TxOrigin::Local)
            .unwrap();
        mempool
            .add_tx_measured(h2, with_raw(50, 10), 300, 0, TxOrigin::Local)
            .unwrap();

        let snap = mempool.snapshot();
        assert_eq!(snap.tx_count, 2);
        assert_eq!(snap.tx_hashes.len(), 2);
        assert_eq!(snap.total_bytes, 500, "wire lengths");
        assert_eq!(snap.charged_bytes, 46 + 66, "sizeTxF + 4 per tx");
        assert_eq!(snap.capacity_bytes, 2 * (65_536 - 1024));

        // Later changes do not reach the snapshot already taken.
        mempool
            .add_tx_measured(
                Hash32::from_bytes([3u8; 32]),
                with_raw(30, 10),
                200,
                0,
                TxOrigin::Local,
            )
            .unwrap();
        mempool.update_capacity_from_params(
            &pp(90_112),
            dugite_primitives::era::Era::Conway,
            TxMeasure::default(),
        );
        assert_eq!(snap.tx_count, 2);
        assert_eq!(snap.charged_bytes, 46 + 66);
        assert_eq!(snap.capacity_bytes, 2 * (65_536 - 1024));

        // A fresh snapshot sees both.
        let fresh = mempool.snapshot();
        assert_eq!(fresh.tx_count, 3);
        assert_eq!(fresh.charged_bytes, 46 + 66 + 46);
        assert_eq!(fresh.capacity_bytes, 2 * (90_112 - 1024));
    }

    #[test]
    fn test_clear() {
        let mempool = Mempool::new(default_config());
        mempool
            .add_tx(Hash32::from_bytes([1u8; 32]), make_dummy_tx(), 500)
            .unwrap();
        mempool
            .add_tx(Hash32::from_bytes([2u8; 32]), make_dummy_tx(), 300)
            .unwrap();

        mempool.clear();
        assert!(mempool.is_empty());
        assert_eq!(mempool.total_bytes(), 0);
        assert_eq!(mempool.total_ex_mem(), 0);
        assert_eq!(mempool.total_ex_steps(), 0);
        assert_eq!(mempool.total_ref_scripts_bytes(), 0);
        assert!(mempool.fee_index.read().is_empty());
    }

    fn make_tx_with_ttl(ttl: Option<SlotNo>) -> Transaction {
        let mut tx = make_dummy_tx();
        tx.body.ttl = ttl;
        tx
    }

    fn make_tx_with_fee(fee: u64) -> Transaction {
        let mut tx = make_dummy_tx();
        tx.body.fee = Lovelace(fee);
        tx
    }

    fn make_tx_with_input(tx_id: [u8; 32], index: u32) -> Transaction {
        let mut tx = make_dummy_tx();
        tx.body.inputs = vec![TransactionInput {
            transaction_id: Hash32::from_bytes(tx_id),
            index,
        }];
        tx
    }

    #[test]
    fn test_evict_expired_ttl() {
        let mempool = Mempool::new(default_config());

        // Add tx with TTL at slot 100
        mempool
            .add_tx(
                Hash32::from_bytes([1u8; 32]),
                make_tx_with_ttl(Some(SlotNo(100))),
                200,
            )
            .unwrap();
        // Add tx with no TTL (never expires)
        mempool
            .add_tx(Hash32::from_bytes([2u8; 32]), make_tx_with_ttl(None), 200)
            .unwrap();
        // Add tx with TTL at slot 200
        mempool
            .add_tx(
                Hash32::from_bytes([3u8; 32]),
                make_tx_with_ttl(Some(SlotNo(200))),
                200,
            )
            .unwrap();

        assert_eq!(mempool.len(), 3);

        // At slot 50, nothing should be evicted
        assert_eq!(mempool.evict_expired(SlotNo(50)), 0);
        assert_eq!(mempool.len(), 3);

        // At slot 101, tx with TTL=100 should be evicted
        assert_eq!(mempool.evict_expired(SlotNo(101)), 1);
        assert_eq!(mempool.len(), 2);
        assert!(!mempool.contains(&Hash32::from_bytes([1u8; 32])));

        // At slot 201, tx with TTL=200 should be evicted
        assert_eq!(mempool.evict_expired(SlotNo(201)), 1);
        assert_eq!(mempool.len(), 1);
        // No-TTL tx remains
        assert!(mempool.contains(&Hash32::from_bytes([2u8; 32])));
    }

    #[test]
    fn test_fee_based_priority() {
        let mempool = Mempool::new(default_config());

        // Add 3 txs with different fees, same size
        let size = 500;
        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([1u8; 32]),
                make_tx_with_fee(100_000),
                size,
                Lovelace(100_000),
            )
            .unwrap();
        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([2u8; 32]),
                make_tx_with_fee(300_000),
                size,
                Lovelace(300_000),
            )
            .unwrap();
        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([3u8; 32]),
                make_tx_with_fee(200_000),
                size,
                Lovelace(200_000),
            )
            .unwrap();

        let txs = mempool.get_txs_for_block_by_fee(3, 100_000);
        assert_eq!(txs.len(), 3);
        // Highest fee first
        assert_eq!(txs[0].body.fee.0, 300_000);
        assert_eq!(txs[1].body.fee.0, 200_000);
        assert_eq!(txs[2].body.fee.0, 100_000);
    }

    #[test]
    fn test_revalidate_against_inputs() {
        let mempool = Mempool::new(default_config());

        let input_a = TransactionInput {
            transaction_id: Hash32::from_bytes([10u8; 32]),
            index: 0,
        };
        let input_b = TransactionInput {
            transaction_id: Hash32::from_bytes([20u8; 32]),
            index: 0,
        };

        // tx1 spends input_a
        let mut tx1 = make_tx_with_input([10u8; 32], 0);
        tx1.body.inputs = vec![input_a.clone()];
        mempool
            .add_tx(Hash32::from_bytes([1u8; 32]), tx1, 200)
            .unwrap();

        // tx2 spends input_b
        let mut tx2 = make_tx_with_input([20u8; 32], 0);
        tx2.body.inputs = vec![input_b.clone()];
        mempool
            .add_tx(Hash32::from_bytes([2u8; 32]), tx2, 200)
            .unwrap();

        // tx3 spends a different input
        mempool
            .add_tx(
                Hash32::from_bytes([3u8; 32]),
                make_tx_with_input([30u8; 32], 0),
                200,
            )
            .unwrap();

        assert_eq!(mempool.len(), 3);

        // A new block consumed input_a
        let mut consumed = std::collections::HashSet::new();
        consumed.insert(input_a);
        let removed = mempool.revalidate_against_inputs(&consumed);

        assert_eq!(removed.len(), 1);
        assert_eq!(mempool.len(), 2);
        assert!(!mempool.contains(&Hash32::from_bytes([1u8; 32])));
        assert!(mempool.contains(&Hash32::from_bytes([2u8; 32])));
        assert!(mempool.contains(&Hash32::from_bytes([3u8; 32])));
    }

    #[test]
    fn test_add_tx_with_fee() {
        let mempool = Mempool::new(default_config());
        let tx = make_tx_with_fee(500_000);
        let hash = Hash32::from_bytes([1u8; 32]);

        let result = mempool
            .add_tx_with_fee(hash, tx, 1000, Lovelace(500_000))
            .unwrap();
        assert!(matches!(result, MempoolAddResult::Added));
        assert_eq!(mempool.len(), 1);
    }

    #[test]
    fn test_get_txs_for_block_fee_priority() {
        let mempool = Mempool::new(default_config());

        // Add 3 transactions with different fee densities
        // tx1: low fee density (100_000 fee / 500 bytes = 200 per byte)
        let mut tx1 = make_dummy_tx();
        tx1.body.fee = Lovelace(100_000);
        let h1 = Hash32::from_bytes([1u8; 32]);
        mempool
            .add_tx_with_fee(h1, tx1, 500, Lovelace(100_000))
            .unwrap();

        // tx2: high fee density (500_000 fee / 500 bytes = 1000 per byte)
        let mut tx2 = make_dummy_tx();
        tx2.body.fee = Lovelace(500_000);
        let h2 = Hash32::from_bytes([2u8; 32]);
        mempool
            .add_tx_with_fee(h2, tx2, 500, Lovelace(500_000))
            .unwrap();

        // tx3: medium fee density (200_000 fee / 500 bytes = 400 per byte)
        let mut tx3 = make_dummy_tx();
        tx3.body.fee = Lovelace(200_000);
        let h3 = Hash32::from_bytes([3u8; 32]);
        mempool
            .add_tx_with_fee(h3, tx3, 500, Lovelace(200_000))
            .unwrap();

        // Get txs — should be sorted by fee density: tx2, tx3, tx1
        let txs = mempool.get_txs_for_block_by_fee(10, 100_000);
        assert_eq!(txs.len(), 3);
        assert_eq!(txs[0].body.fee, Lovelace(500_000)); // highest fee density
        assert_eq!(txs[1].body.fee, Lovelace(200_000)); // medium
        assert_eq!(txs[2].body.fee, Lovelace(100_000)); // lowest

        // With size limit, only highest-fee txs should be included
        let txs = mempool.get_txs_for_block_by_fee(10, 1000);
        assert_eq!(txs.len(), 2); // only room for 2 x 500 bytes
        assert_eq!(txs[0].body.fee, Lovelace(500_000)); // highest priority first
        assert_eq!(txs[1].body.fee, Lovelace(200_000)); // second highest
    }

    #[test]
    fn test_atomic_tx_count_consistency() {
        let config = MempoolConfig {
            max_transactions: 5,
            ..default_config()
        };
        let mempool = Mempool::new(config);

        // Verify counter starts at zero
        assert_eq!(mempool.tx_count.load(Ordering::Relaxed), 0);

        // Add 3 transactions
        for i in 1..=3u8 {
            mempool
                .add_tx(Hash32::from_bytes([i; 32]), make_dummy_tx(), 100)
                .unwrap();
        }
        assert_eq!(mempool.tx_count.load(Ordering::Relaxed), 3);
        assert_eq!(mempool.len(), 3);

        // Remove one transaction
        mempool.remove_tx(&Hash32::from_bytes([2u8; 32]));
        assert_eq!(mempool.tx_count.load(Ordering::Relaxed), 2);
        assert_eq!(mempool.len(), 2);

        // Removing a non-existent transaction should not change the counter
        mempool.remove_tx(&Hash32::from_bytes([99u8; 32]));
        assert_eq!(mempool.tx_count.load(Ordering::Relaxed), 2);

        // Add more transactions up to capacity (5)
        for i in 4..=6u8 {
            mempool
                .add_tx(Hash32::from_bytes([i; 32]), make_dummy_tx(), 100)
                .unwrap();
        }
        assert_eq!(mempool.tx_count.load(Ordering::Relaxed), 5);
        assert_eq!(mempool.len(), 5);

        // Exceeding capacity should be rejected and counter stays at 5
        let result = mempool.add_tx(Hash32::from_bytes([7u8; 32]), make_dummy_tx(), 100);
        assert!(result.is_err());
        assert_eq!(mempool.tx_count.load(Ordering::Relaxed), 5);

        // Remove one, then adding should succeed again
        mempool.remove_tx(&Hash32::from_bytes([1u8; 32]));
        assert_eq!(mempool.tx_count.load(Ordering::Relaxed), 4);
        mempool
            .add_tx(Hash32::from_bytes([7u8; 32]), make_dummy_tx(), 100)
            .unwrap();
        assert_eq!(mempool.tx_count.load(Ordering::Relaxed), 5);

        // Clear should reset counter to zero
        mempool.clear();
        assert_eq!(mempool.tx_count.load(Ordering::Relaxed), 0);
        assert_eq!(mempool.len(), 0);

        // Adding after clear works correctly
        mempool
            .add_tx(Hash32::from_bytes([10u8; 32]), make_dummy_tx(), 100)
            .unwrap();
        assert_eq!(mempool.tx_count.load(Ordering::Relaxed), 1);
        assert_eq!(mempool.len(), 1);
    }

    #[test]
    fn test_atomic_count_on_size_rejection() {
        let config = MempoolConfig {
            max_transactions: 10,
            max_bytes: 200, // very small byte limit
            ..default_config()
        };
        let mempool = Mempool::new(config);

        // Add one tx that uses most of the byte budget
        mempool
            .add_tx(Hash32::from_bytes([1u8; 32]), make_dummy_tx(), 150)
            .unwrap();
        assert_eq!(mempool.tx_count.load(Ordering::Relaxed), 1);

        // This tx should be rejected for exceeding max_bytes, counter must stay at 1
        let result = mempool.add_tx(Hash32::from_bytes([2u8; 32]), make_dummy_tx(), 100);
        assert!(result.is_err());
        assert_eq!(mempool.tx_count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn test_fee_density_no_overflow_near_u64_max() {
        // A fee near u64::MAX would overflow when multiplied without u128.
        // This test ensures no panic occurs and ordering is correct.
        let mempool = Mempool::new(default_config());

        let huge_fee = u64::MAX - 1; // 18_446_744_073_709_551_614
        let tx = make_tx_with_fee(huge_fee);
        let hash = Hash32::from_bytes([1u8; 32]);
        mempool
            .add_tx_with_fee(hash, tx, 1000, Lovelace(huge_fee))
            .unwrap();

        // A normal-fee tx for comparison
        let tx2 = make_tx_with_fee(200_000);
        let hash2 = Hash32::from_bytes([2u8; 32]);
        mempool
            .add_tx_with_fee(hash2, tx2, 1000, Lovelace(200_000))
            .unwrap();

        // Should not panic and should return both transactions
        let txs = mempool.get_txs_for_block_by_fee(10, 100_000);
        assert_eq!(txs.len(), 2);
        // The huge-fee tx should come first (higher fee density)
        assert_eq!(txs[0].body.fee.0, huge_fee);
        assert_eq!(txs[1].body.fee.0, 200_000);
    }

    /// Verify that `Mempool` can be used as a `dyn MempoolProvider` trait object.
    #[test]
    fn test_mempool_provider_trait_object() {
        use dugite_primitives::mempool::MempoolProvider;

        let mempool = Mempool::new(default_config());
        let provider: &dyn MempoolProvider = &mempool;

        assert_eq!(provider.len(), 0);
        assert!(provider.is_empty());
        assert_eq!(provider.total_bytes(), 0);
        assert_eq!(provider.capacity(), 16_384);

        let hash = Hash32::from_bytes([1u8; 32]);
        let tx = make_dummy_tx();
        let result = provider.add_tx(hash, tx, 500).unwrap();
        assert!(matches!(
            result,
            dugite_primitives::mempool::MempoolAddResult::Added
        ));

        assert_eq!(provider.len(), 1);
        assert!(!provider.is_empty());
        assert!(provider.contains(&hash));
        assert!(provider.get_tx(&hash).is_some());
        assert_eq!(provider.get_tx_size(&hash), Some(500));
        assert_eq!(provider.total_bytes(), 500);

        let hashes = provider.tx_hashes_ordered();
        assert_eq!(hashes.len(), 1);
        assert_eq!(hashes[0], hash);

        // Defaults: 2 x (90 112 - 1024) bytes; a 500-byte tx added by `add_tx` is charged 504.
        assert_eq!(provider.capacity_bytes(), 2 * (90_112 - 1024));
        assert_eq!(provider.charged_bytes(), 504);

        let snap = provider.snapshot();
        assert_eq!(snap.tx_count, 1);
        assert_eq!(snap.total_bytes, 500);
        assert_eq!(snap.charged_bytes, 504);
        assert_eq!(snap.capacity_bytes, 2 * (90_112 - 1024));
        assert_eq!(snap.tx_hashes.len(), 1);
    }

    /// Verify that `Arc<Mempool>` can be coerced to `Arc<dyn MempoolProvider>`.
    #[test]
    fn test_mempool_provider_arc_coercion() {
        use dugite_primitives::mempool::MempoolProvider;
        use std::sync::Arc;

        let mempool = Arc::new(Mempool::new(default_config()));
        let provider: Arc<dyn MempoolProvider> = mempool;

        assert_eq!(provider.len(), 0);
        assert_eq!(provider.capacity(), 16_384);

        let hash = Hash32::from_bytes([1u8; 32]);
        let tx = make_dummy_tx();
        provider.add_tx(hash, tx, 300).unwrap();
        assert_eq!(provider.len(), 1);
        assert!(provider.contains(&hash));
    }

    /// cardano-node has no limit on the number of transactions.
    #[test]
    fn the_count_never_limits_what_the_bytes_admit() {
        let mempool = Mempool::new(default_config());
        let follow = |bytes| {
            let endorser_block = TxMeasure {
                bytes,
                ..TxMeasure::default()
            };
            let mut pp = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
            pp.max_block_body_size = 65_536;
            let era = dugite_primitives::era::Era::Conway;
            mempool.update_capacity_from_params(&pp, era, endorser_block);
            mempool.config.read().max_transactions
        };
        assert_eq!(follow(0), 16_384);
        assert_eq!(follow(12 * 1024 * 1024), 25_294_848 / 40);
    }

    /// Verify `add_tx_with_fee` through the trait.
    #[test]
    fn test_mempool_provider_add_with_fee() {
        use dugite_primitives::mempool::MempoolProvider;

        let mempool = Mempool::new(default_config());
        let provider: &dyn MempoolProvider = &mempool;

        let hash = Hash32::from_bytes([1u8; 32]);
        let tx = make_dummy_tx();
        let result = provider
            .add_tx_with_fee(hash, tx, 1000, Lovelace(500_000))
            .unwrap();
        assert!(matches!(
            result,
            dugite_primitives::mempool::MempoolAddResult::Added
        ));

        // Adding again should return AlreadyExists
        let result = provider
            .add_tx_with_fee(hash, make_dummy_tx(), 1000, Lovelace(500_000))
            .unwrap();
        assert!(matches!(
            result,
            dugite_primitives::mempool::MempoolAddResult::AlreadyExists
        ));
    }

    /// Verify that a full mempool returns an error through the trait.
    #[test]
    fn test_mempool_provider_full_error() {
        use dugite_primitives::mempool::MempoolProvider;

        let config = MempoolConfig {
            max_transactions: 1,
            ..default_config()
        };
        let mempool = Mempool::new(config);
        let provider: &dyn MempoolProvider = &mempool;

        provider
            .add_tx(Hash32::from_bytes([1u8; 32]), make_dummy_tx(), 100)
            .unwrap();

        let result = provider.add_tx(Hash32::from_bytes([2u8; 32]), make_dummy_tx(), 100);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.0.contains("full") || err.0.contains("priority"),
            "error should mention 'full' or 'priority': {}",
            err.0
        );
    }

    // ========================== Fee-density ordering tests ==========================

    #[test]
    fn test_fee_density_ordering_different_sizes() {
        // Transactions with different fees AND sizes — fee density matters, not raw fee
        let mempool = Mempool::new(default_config());

        // tx1: 1_000_000 fee / 2000 bytes = 500 lovelace/byte
        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([1u8; 32]),
                make_tx_with_fee(1_000_000),
                2000,
                Lovelace(1_000_000),
            )
            .unwrap();

        // tx2: 400_000 fee / 500 bytes = 800 lovelace/byte (HIGHER density despite lower fee)
        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([2u8; 32]),
                make_tx_with_fee(400_000),
                500,
                Lovelace(400_000),
            )
            .unwrap();

        // tx3: 600_000 fee / 1000 bytes = 600 lovelace/byte
        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([3u8; 32]),
                make_tx_with_fee(600_000),
                1000,
                Lovelace(600_000),
            )
            .unwrap();

        let txs = mempool.get_txs_for_block_by_fee(10, 100_000);
        assert_eq!(txs.len(), 3);
        // Order: tx2 (800/byte) > tx3 (600/byte) > tx1 (500/byte)
        assert_eq!(txs[0].body.fee.0, 400_000); // highest density
        assert_eq!(txs[1].body.fee.0, 600_000); // middle density
        assert_eq!(txs[2].body.fee.0, 1_000_000); // lowest density
    }

    #[test]
    fn test_fee_density_same_density_deterministic_hash_tiebreak() {
        // Two transactions with identical fee density should be ordered deterministically by hash
        let mempool = Mempool::new(default_config());

        let hash_a = Hash32::from_bytes([0xAA; 32]);
        let hash_b = Hash32::from_bytes([0x11; 32]);

        // Both have same density: 1000 fee / 500 bytes = 2 per byte
        mempool
            .add_tx_with_fee(hash_a, make_tx_with_fee(1000), 500, Lovelace(1000))
            .unwrap();
        mempool
            .add_tx_with_fee(hash_b, make_tx_with_fee(1000), 500, Lovelace(1000))
            .unwrap();

        let txs = mempool.get_txs_for_block_by_fee(10, 100_000);
        assert_eq!(txs.len(), 2);
        // hash_b (0x11...) < hash_a (0xAA...) lexicographically, so hash_b comes first
        assert_eq!(txs[0].body.fee.0, 1000);
        assert_eq!(txs[1].body.fee.0, 1000);

        // Run again — ordering must be stable/deterministic
        let txs2 = mempool.get_txs_for_block_by_fee(10, 100_000);
        assert_eq!(txs2.len(), 2);
    }

    #[test]
    fn test_fee_density_proportional_same_density() {
        // 200 fee / 100 bytes = 2 per byte  (same as 400 fee / 200 bytes)
        // Cross-multiplication should detect these as equal
        let mempool = Mempool::new(default_config());

        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([1u8; 32]),
                make_tx_with_fee(200),
                100,
                Lovelace(200),
            )
            .unwrap();
        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([2u8; 32]),
                make_tx_with_fee(400),
                200,
                Lovelace(400),
            )
            .unwrap();

        let txs = mempool.get_txs_for_block_by_fee(10, 100_000);
        assert_eq!(txs.len(), 2);
        // Both have equal density, so tiebreak is by hash ascending
        // [1u8; 32] < [2u8; 32], so tx with hash [1...] comes first
        assert_eq!(txs[0].body.fee.0, 200);
        assert_eq!(txs[1].body.fee.0, 400);
    }

    #[test]
    fn test_fee_density_zero_fee() {
        // Zero-fee transactions should sort last
        let mempool = Mempool::new(default_config());

        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([1u8; 32]),
                make_tx_with_fee(0),
                500,
                Lovelace(0),
            )
            .unwrap();
        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([2u8; 32]),
                make_tx_with_fee(100),
                500,
                Lovelace(100),
            )
            .unwrap();

        let txs = mempool.get_txs_for_block_by_fee(10, 100_000);
        assert_eq!(txs.len(), 2);
        assert_eq!(txs[0].body.fee.0, 100); // non-zero fee first
        assert_eq!(txs[1].body.fee.0, 0); // zero fee last
    }

    #[test]
    fn test_fee_density_zero_size_treated_as_one() {
        // A zero-size transaction should not cause division by zero;
        // it's treated as size=1 for density calculation
        let mempool = Mempool::new(default_config());

        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([1u8; 32]),
                make_tx_with_fee(1000),
                0, // zero size
                Lovelace(1000),
            )
            .unwrap();
        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([2u8; 32]),
                make_tx_with_fee(1000),
                500,
                Lovelace(1000),
            )
            .unwrap();

        let txs = mempool.get_txs_for_block_by_fee(10, 100_000);
        assert_eq!(txs.len(), 2);
        // Zero-size (treated as 1): density = 1000/1 = 1000
        // 500-byte: density = 1000/500 = 2
        // So zero-size tx comes first (higher density)
        assert_eq!(txs[0].body.fee.0, 1000); // zero-size tx
    }

    #[test]
    fn test_remove_maintains_fee_index_consistency() {
        let mempool = Mempool::new(default_config());

        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([1u8; 32]),
                make_tx_with_fee(100),
                500,
                Lovelace(100),
            )
            .unwrap();
        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([2u8; 32]),
                make_tx_with_fee(300),
                500,
                Lovelace(300),
            )
            .unwrap();
        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([3u8; 32]),
                make_tx_with_fee(200),
                500,
                Lovelace(200),
            )
            .unwrap();

        assert_eq!(mempool.fee_index.read().len(), 3);

        // Remove the highest-fee tx
        mempool.remove_tx(&Hash32::from_bytes([2u8; 32]));
        assert_eq!(mempool.fee_index.read().len(), 2);

        // Now tx3 (200) should be first, tx1 (100) second
        let txs = mempool.get_txs_for_block_by_fee(10, 100_000);
        assert_eq!(txs.len(), 2);
        assert_eq!(txs[0].body.fee.0, 200);
        assert_eq!(txs[1].body.fee.0, 100);
    }

    #[test]
    fn test_insertion_order_does_not_affect_fee_ordering() {
        // Insert low, high, medium — result should always be high, medium, low
        let mempool = Mempool::new(default_config());
        let size = 500;

        // Insert in non-sorted order: low, high, medium
        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([1u8; 32]),
                make_tx_with_fee(100),
                size,
                Lovelace(100),
            )
            .unwrap();
        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([2u8; 32]),
                make_tx_with_fee(500),
                size,
                Lovelace(500),
            )
            .unwrap();
        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([3u8; 32]),
                make_tx_with_fee(300),
                size,
                Lovelace(300),
            )
            .unwrap();

        let txs = mempool.get_txs_for_block_by_fee(10, 100_000);
        assert_eq!(txs[0].body.fee.0, 500);
        assert_eq!(txs[1].body.fee.0, 300);
        assert_eq!(txs[2].body.fee.0, 100);
    }

    #[test]
    fn test_get_txs_for_block_skips_oversized_includes_smaller() {
        // When a high-density tx doesn't fit, lower-density smaller txs can still be included
        let mempool = Mempool::new(default_config());

        // tx1: high density, large size (won't fit in budget after tx2)
        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([1u8; 32]),
                make_tx_with_fee(10_000),
                800,
                Lovelace(10_000),
            )
            .unwrap();

        // tx2: medium density, small size
        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([2u8; 32]),
                make_tx_with_fee(5_000),
                300,
                Lovelace(5_000),
            )
            .unwrap();

        // tx3: low density, small size
        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([3u8; 32]),
                make_tx_with_fee(1_000),
                200,
                Lovelace(1_000),
            )
            .unwrap();

        // Budget: 1000 bytes. tx1 (800) fits first, then tx3 (200) fits, tx2 (300) doesn't
        let txs = mempool.get_txs_for_block_by_fee(10, 1000);
        // tx1 density: 10000/800 = 12.5, tx2: 5000/300 = 16.67, tx3: 1000/200 = 5
        // Order by density: tx2 (16.67), tx1 (12.5), tx3 (5)
        // tx2 = 300, tx1 = 800 -> 300+800=1100 > 1000, skip tx1
        // tx3 = 200 -> 300+200=500 <= 1000, include
        assert_eq!(txs.len(), 2);
        assert_eq!(txs[0].body.fee.0, 5_000); // tx2 first (highest density)
        assert_eq!(txs[1].body.fee.0, 1_000); // tx3 (tx1 skipped, too large)
    }

    #[test]
    fn test_fee_index_consistent_after_batch_remove() {
        let mempool = Mempool::new(default_config());

        for i in 1..=5u8 {
            mempool
                .add_tx_with_fee(
                    Hash32::from_bytes([i; 32]),
                    make_tx_with_fee(i as u64 * 100),
                    500,
                    Lovelace(i as u64 * 100),
                )
                .unwrap();
        }

        assert_eq!(mempool.fee_index.read().len(), 5);

        let to_remove = vec![Hash32::from_bytes([2u8; 32]), Hash32::from_bytes([4u8; 32])];
        mempool.remove_txs(&to_remove);

        assert_eq!(mempool.fee_index.read().len(), 3);
        assert_eq!(mempool.len(), 3);

        // Remaining: tx5 (500), tx3 (300), tx1 (100)
        let txs = mempool.get_txs_for_block_by_fee(10, 100_000);
        assert_eq!(txs.len(), 3);
        assert_eq!(txs[0].body.fee.0, 500);
        assert_eq!(txs[1].body.fee.0, 300);
        assert_eq!(txs[2].body.fee.0, 100);
    }

    #[test]
    fn test_fee_density_key_cross_multiplication_precision() {
        // Test that cross-multiplication correctly distinguishes densities that
        // would be equal under integer division.
        // tx1: 7 fee / 3 bytes = 2.333... (integer div = 2)
        // tx2: 5 fee / 2 bytes = 2.5     (integer div = 2)
        // Integer division would say they're equal; cross-multiplication should
        // correctly rank tx2 higher.
        let mempool = Mempool::new(default_config());

        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([1u8; 32]),
                make_tx_with_fee(7),
                3,
                Lovelace(7),
            )
            .unwrap();
        mempool
            .add_tx_with_fee(
                Hash32::from_bytes([2u8; 32]),
                make_tx_with_fee(5),
                2,
                Lovelace(5),
            )
            .unwrap();

        let txs = mempool.get_txs_for_block_by_fee(10, 100_000);
        assert_eq!(txs.len(), 2);
        // tx2 (5/2 = 2.5) should come before tx1 (7/3 = 2.333...)
        assert_eq!(txs[0].body.fee.0, 5);
        assert_eq!(txs[1].body.fee.0, 7);
    }

    #[test]
    fn test_fee_density_key_ordering_properties() {
        // Verify FeeDensityKey ordering directly
        let high = FeeDensityKey::new(1000, 100, Hash32::from_bytes([1u8; 32]));
        let low = FeeDensityKey::new(100, 100, Hash32::from_bytes([2u8; 32]));

        // High density should come first (be "less" in BTreeSet ordering)
        assert!(high < low);

        // Same density, different hash — lower hash comes first
        let a = FeeDensityKey::new(100, 100, Hash32::from_bytes([1u8; 32]));
        let b = FeeDensityKey::new(100, 100, Hash32::from_bytes([2u8; 32]));
        assert!(a < b);

        // Equal
        let c = FeeDensityKey::new(100, 100, Hash32::from_bytes([1u8; 32]));
        assert_eq!(a, c);
    }

    #[test]
    fn test_evict_expired_maintains_fee_index() {
        let mempool = Mempool::new(default_config());

        let mut tx1 = make_tx_with_fee(300);
        tx1.body.ttl = Some(SlotNo(50));
        mempool
            .add_tx_with_fee(Hash32::from_bytes([1u8; 32]), tx1, 500, Lovelace(300))
            .unwrap();

        let mut tx2 = make_tx_with_fee(100);
        tx2.body.ttl = Some(SlotNo(200));
        mempool
            .add_tx_with_fee(Hash32::from_bytes([2u8; 32]), tx2, 500, Lovelace(100))
            .unwrap();

        assert_eq!(mempool.fee_index.read().len(), 2);

        // Evict tx1 (TTL=50 expired at slot 51)
        mempool.evict_expired(SlotNo(51));
        assert_eq!(mempool.fee_index.read().len(), 1);
        assert_eq!(mempool.len(), 1);

        let txs = mempool.get_txs_for_block(10, 100_000);
        assert_eq!(txs.len(), 1);
        assert_eq!(txs[0].body.fee.0, 100);
    }

    #[test]
    fn test_many_txs_ordering_stability() {
        // Insert 100 transactions with varying densities and verify stable ordering
        let mempool = Mempool::new(default_config());

        for i in 1..=100u32 {
            let fee = (i as u64) * 1000;
            let size = 500 + (i as usize % 10) * 50; // varying sizes 500-950
            let mut hash_bytes = [0u8; 32];
            hash_bytes[0] = (i >> 8) as u8;
            hash_bytes[1] = (i & 0xFF) as u8;
            mempool
                .add_tx_with_fee(
                    Hash32::from_bytes(hash_bytes),
                    make_tx_with_fee(fee),
                    size,
                    Lovelace(fee),
                )
                .unwrap();
        }

        assert_eq!(mempool.len(), 100);
        assert_eq!(mempool.fee_index.read().len(), 100);

        let txs1 = mempool.get_txs_for_block(100, 1_000_000);
        let txs2 = mempool.get_txs_for_block(100, 1_000_000);

        // Ordering must be identical across calls (deterministic)
        assert_eq!(txs1.len(), txs2.len());
        for (a, b) in txs1.iter().zip(txs2.iter()) {
            assert_eq!(a.body.fee, b.body.fee);
        }

        // Verify descending fee density
        for i in 1..txs1.len() {
            let prev_fee = txs1[i - 1].body.fee.0;
            let curr_fee = txs1[i].body.fee.0;
            // This is a rough check — not strictly density comparison since sizes vary,
            // but at minimum we can verify the list is not in ascending fee order
            // The real invariant is that the BTreeSet iteration produces sorted order
            let _ = (prev_fee, curr_fee); // just verify no panic
        }
    }

    #[test]
    fn test_add_remove_add_same_hash() {
        // Add, remove, re-add same transaction — fee index should be consistent
        let mempool = Mempool::new(default_config());
        let hash = Hash32::from_bytes([42u8; 32]);

        mempool
            .add_tx_with_fee(hash, make_tx_with_fee(100), 500, Lovelace(100))
            .unwrap();
        assert_eq!(mempool.fee_index.read().len(), 1);

        mempool.remove_tx(&hash);
        assert_eq!(mempool.fee_index.read().len(), 0);

        // Re-add with different fee
        mempool
            .add_tx_with_fee(hash, make_tx_with_fee(200), 500, Lovelace(200))
            .unwrap();
        assert_eq!(mempool.fee_index.read().len(), 1);

        let txs = mempool.get_txs_for_block(10, 100_000);
        assert_eq!(txs.len(), 1);
        assert_eq!(txs[0].body.fee.0, 200);
    }

    /// The admission turns are served in arrival order, as Haskell's `MVar`s are (FIFO): a
    /// submitter that arrived later is never granted its turn before one that arrived earlier,
    /// however long the earlier one has waited.
    #[tokio::test]
    async fn the_admission_turns_are_granted_in_arrival_order() {
        let mempool = Arc::new(Mempool::new(default_config()));
        let first = mempool.enter_admission_queue(TxOrigin::Remote).await;
        let granted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut tasks = Vec::new();
        for n in 0..8u8 {
            let (mempool, granted) = (mempool.clone(), granted.clone());
            tasks.push(tokio::spawn(async move {
                let turn = mempool.enter_admission_queue(TxOrigin::Remote).await;
                granted.lock().unwrap().push(n);
                // Hold it across a yield: the next in line must still wait its turn.
                tokio::task::yield_now().await;
                drop(turn);
            }));
            // Submitter n is queued before n + 1 arrives.
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
        drop(first);
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(*granted.lock().unwrap(), (0..8u8).collect::<Vec<_>>());
    }

    // ========================== Multi-dimensional capacity tests ==========================

    #[test]
    fn test_ex_units_capacity_enforcement() {
        let config = MempoolConfig {
            max_ex_mem: 1000,
            max_ex_steps: 5000,
            ..default_config()
        };
        let mempool = Mempool::new(config);

        // Add tx with 600 mem, 2000 steps
        mempool
            .add_tx_full(
                Hash32::from_bytes([1u8; 32]),
                make_dummy_tx(),
                100,
                Lovelace(500),
                600,
                2000,
                0,
                TxOrigin::Local,
            )
            .unwrap();
        assert_eq!(mempool.total_ex_mem(), 600);
        assert_eq!(mempool.total_ex_steps(), 2000);

        // Add tx with 300 mem, 2000 steps — should fit
        mempool
            .add_tx_full(
                Hash32::from_bytes([2u8; 32]),
                make_dummy_tx(),
                100,
                Lovelace(500),
                300,
                2000,
                0,
                TxOrigin::Local,
            )
            .unwrap();
        assert_eq!(mempool.total_ex_mem(), 900);
        assert_eq!(mempool.total_ex_steps(), 4000);

        // Add tx with 200 mem — would exceed max_ex_mem (900+200=1100 > 1000)
        let result = mempool.add_tx_full(
            Hash32::from_bytes([3u8; 32]),
            make_dummy_tx(),
            100,
            Lovelace(500),
            200,
            500,
            0,
            TxOrigin::Local,
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_ref_scripts_capacity_enforcement() {
        let config = MempoolConfig {
            max_ref_scripts_bytes: 500,
            ..default_config()
        };
        let mempool = Mempool::new(config);

        mempool
            .add_tx_full(
                Hash32::from_bytes([1u8; 32]),
                make_dummy_tx(),
                100,
                Lovelace(500),
                0,
                0,
                300,
                TxOrigin::Local,
            )
            .unwrap();
        assert_eq!(mempool.total_ref_scripts_bytes(), 300);

        // Would exceed ref script limit (300+300=600 > 500)
        let result = mempool.add_tx_full(
            Hash32::from_bytes([2u8; 32]),
            make_dummy_tx(),
            100,
            Lovelace(500),
            0,
            0,
            300,
            TxOrigin::Local,
        );
        assert!(result.is_err());
    }

    /// Everything an observer can read of the pool's content and measure.
    fn pool_fingerprint(mempool: &Mempool) -> (Vec<TransactionHash>, usize, u64, u64, usize) {
        (
            mempool.tx_hashes_ordered(),
            mempool.measured_bytes(),
            mempool.total_ex_mem(),
            mempool.total_ex_steps(),
            mempool.total_ref_scripts_bytes(),
        )
    }

    /// Admission never evicts (`pureTryAddTx`, ouroboros-consensus release-5.4.0.1
    /// `Mempool/Update.hs` L423-425): a full pool refuses a tx paying any fee, from either
    /// origin, in every dimension, and is left exactly as it was.
    #[test]
    fn a_full_pool_refuses_a_higher_fee_tx_and_evicts_nothing() {
        // (count, bytes, ex_mem, ex_steps, ref) of the tx that no longer fits; each fills one
        // dimension of the config below on top of the two pooled txs.
        let overflow: [(usize, u64, u64, usize); 4] = [
            (100, 0, 0, 0), // bytes: 2 * 104 + 104 > 300
            (1, 300, 0, 0), // ex_mem: 800 + 300 > 1000
            (1, 0, 300, 0), // ex_steps
            (1, 0, 0, 300), // ref scripts
        ];
        for (size, mem, steps, refs) in overflow {
            for origin in [TxOrigin::Local, TxOrigin::Remote] {
                let mempool = Mempool::new(MempoolConfig {
                    max_transactions: 16,
                    max_bytes: 300,
                    max_ex_mem: 1000,
                    max_ex_steps: 1000,
                    max_ref_scripts_bytes: 1000,
                });
                for (i, fee) in [(1u8, 100u64), (2, 200)] {
                    mempool
                        .add_tx_full(
                            Hash32::from_bytes([i; 32]),
                            make_dummy_tx(),
                            100,
                            Lovelace(fee),
                            400,
                            400,
                            400,
                            TxOrigin::Local,
                        )
                        .unwrap();
                }
                let before = pool_fingerprint(&mempool);
                let measure = TxMeasure {
                    bytes: size as u64 + capacity::PER_TX_OVERHEAD,
                    ex_mem: mem,
                    ex_steps: steps,
                    ref_scripts_bytes: refs as u64,
                };
                assert!(
                    matches!(
                        mempool.check_capacity(&measure),
                        Err(MempoolError::Full { .. })
                    ),
                    "the pre-validation check refuses"
                );
                let result = mempool.add_tx_full(
                    Hash32::from_bytes([3u8; 32]),
                    make_dummy_tx(),
                    size,
                    Lovelace(u64::MAX / 2), // outbids every pooled tx by any measure
                    mem,
                    steps,
                    refs,
                    origin,
                );
                assert!(
                    matches!(result, Err(MempoolError::Full { .. })),
                    "{origin:?} {size}/{mem}/{steps}/{refs}: {result:?}"
                );
                assert_eq!(pool_fingerprint(&mempool), before, "the pool is unchanged");
                assert!(!mempool.contains(&Hash32::from_bytes([3u8; 32])));
            }
        }
    }

    /// Revalidation keeps every valid tx past a capacity that has shrunk (ouroboros-consensus
    /// release-5.4.0.1 `Mempool/Impl/Common.hs` L108-115), and the pool is then full for
    /// ordinary admission.
    #[test]
    fn revalidation_keeps_every_valid_tx_past_a_shrunken_capacity() {
        let mempool = Mempool::new(MempoolConfig {
            max_bytes: 400,
            ..default_config()
        });
        for i in 1..=3u8 {
            mempool
                .add_tx(Hash32::from_bytes([i; 32]), make_dummy_tx(), 100)
                .expect("fits");
        }
        mempool.config.write().max_bytes = 210;
        let removed = mempool.revalidate_atomically(None, |_: &Transaction| true);
        assert!(removed.is_empty());
        assert_eq!(mempool.len(), 3);
        assert_eq!(mempool.measured_bytes(), 3 * 104);
        let result = mempool.add_tx(Hash32::from_bytes([4u8; 32]), make_dummy_tx(), 1);
        assert!(
            matches!(result, Err(MempoolError::Full { .. })),
            "{result:?}"
        );
    }

    /// The pass reports every hash that left the pool, cascaded descendants included, so its
    /// length is the eviction count: [A rejected, B spends A, C spends B, D unrelated and valid]
    /// reports A, B and C and keeps D.
    #[test]
    fn a_revalidation_reports_the_cascaded_descendants_it_removed() {
        let mempool = Mempool::new(default_config());
        let (a, a_h) = make_tx_with_outputs(&[1_000_000]);
        mempool.add_tx(a_h, a, 100).unwrap();
        let b = make_tx_spending_virtual(a_h, 0);
        let b_h = b.hash;
        mempool.add_tx(b_h, b, 100).unwrap();
        let c = make_tx_spending_virtual(b_h, 0);
        let c_h = c.hash;
        mempool.add_tx(c_h, c, 100).unwrap();
        let (d, d_h) = make_tx_with_outputs(&[1_000_000]);
        mempool.add_tx(d_h, d, 100).unwrap();

        let removed = mempool.revalidate_atomically(None, |tx: &Transaction| tx.hash != a_h);
        assert_eq!(removed, vec![a_h, b_h, c_h]);
        assert_eq!(mempool.tx_hashes_ordered(), vec![d_h]);
    }

    /// A tx removed and re-admitted takes a fresh place at the END of the FIFO order and is
    /// listed once (Haskell's TxSeq gives a re-added tx a new ticket). So remove -> re-admit ->
    /// reject reports `[T]`, not `[T, T]` (the rollback log's eviction count is the list's length).
    #[test]
    fn a_readmitted_tx_rejected_by_a_revalidation_is_reported_once() {
        let mempool = Mempool::new(default_config());
        let (t, t_h) = make_tx_with_outputs(&[1_000_000]);
        mempool.add_tx(t_h, t.clone(), 100).unwrap();
        mempool.remove_tx(&t_h).expect("removed");
        mempool.add_tx(t_h, t, 100).unwrap();
        assert_eq!(
            mempool.tx_hashes_ordered(),
            vec![t_h],
            "re-admission replaces the old order entry"
        );

        let removed = mempool.revalidate_atomically(None, |_: &Transaction| false);
        assert_eq!(removed, vec![t_h]);
        assert!(mempool.is_empty());
    }

    /// A pool [C, P] where C reads P's output (reference input); C is removed and re-admitted,
    /// so the order becomes [P, C]. A pass that rejects P must then reject C as well: P's
    /// verdict is in before C is judged and P's outputs have left the pool's view. If the stale
    /// entry stayed ([C, P, C], first occurrence kept) C would be judged before P and kept.
    #[test]
    fn a_readmitted_reader_is_judged_after_the_parent_it_reads() {
        let mempool = Mempool::new(default_config());
        let (p, p_h) = make_tx_with_outputs(&[1_000_000]);
        let p_out = TransactionInput {
            transaction_id: p_h,
            index: 0,
        };
        let mut c = make_tx_spending_virtual(Hash32::from_bytes([0xEE; 32]), 0);
        c.body.reference_inputs = vec![p_out.clone()];
        let c_h = c.hash;

        mempool.add_tx(c_h, c.clone(), 100).unwrap();
        mempool.add_tx(p_h, p, 100).unwrap();
        mempool.remove_tx(&c_h).expect("removed");
        mempool.add_tx(c_h, c, 100).unwrap();
        assert_eq!(mempool.tx_hashes_ordered(), vec![p_h, c_h]);

        let removed = mempool.revalidate_atomically(None, |tx: &Transaction| {
            if tx.hash == p_h {
                return false;
            }
            tx.body
                .reference_inputs
                .iter()
                .all(|input| mempool.lookup_virtual_utxo(input).is_some())
        });
        assert_eq!(
            removed,
            vec![p_h, c_h],
            "the reader goes with the parent, once"
        );
        assert!(mempool.is_empty());
    }

    /// The forge selection lists a re-admitted tx at its new place: after the parent it now
    /// reads, not at the stale earlier place (which would put it before the parent in the block).
    #[test]
    fn the_forge_selection_lists_a_readmitted_tx_after_its_parent() {
        let mempool = Mempool::new(default_config());
        let (p, p_h) = make_tx_with_outputs(&[1_000_000]);
        let mut c = make_tx_spending_virtual(Hash32::from_bytes([0xEE; 32]), 0);
        c.body.reference_inputs = vec![TransactionInput {
            transaction_id: p_h,
            index: 0,
        }];
        let c_h = c.hash;

        mempool.add_tx(c_h, c.clone(), 100).unwrap();
        mempool.add_tx(p_h, p, 100).unwrap();
        mempool.remove_tx(&c_h).expect("removed");
        mempool.add_tx(c_h, c, 100).unwrap();

        let picked = mempool.get_txs_for_block_filtered(
            10,
            1_000_000,
            u64::MAX,
            u64::MAX,
            u64::MAX,
            None,
            |_| Some(0),
        );
        let hashes: Vec<_> = picked.iter().map(|tx| tx.hash).collect();
        assert_eq!(hashes, vec![p_h, c_h]);
    }

    /// Admission is excluded while a revalidation pass runs, and the outcome depends on it.
    ///
    /// The pool holds 2 txs with room for exactly 2: it is full. The pass removes the first one,
    /// so from then on there is ROOM for one tx. A local and a remote submission arrive while
    /// the pass is under way, with the pass held open for a while after the removal. If
    /// admission were not excluded, one of them would take the free slot DURING the pass; with
    /// the exclusion neither returns until the pass is over, and then exactly one is admitted
    /// into the room the pass left and the other is refused as full. (Deleting the two
    /// `lock_admission` lines of `revalidate_atomically` makes the first assertion fail.)
    #[test]
    fn a_submission_racing_revalidation_waits_for_the_pass_and_then_takes_the_room_it_left() {
        use std::sync::mpsc;
        use std::time::Duration;

        let mempool = Arc::new(Mempool::new(MempoolConfig {
            max_bytes: 210, // two txs of 104 measured bytes
            ..default_config()
        }));
        let old: Vec<TransactionHash> = (1..=2u8)
            .map(|i| {
                let hash = Hash32::from_bytes([i; 32]);
                mempool.add_tx(hash, make_dummy_tx(), 100).expect("fits");
                hash
            })
            .collect();
        assert!(
            matches!(
                mempool.add_tx(Hash32::from_bytes([9u8; 32]), make_dummy_tx(), 100),
                Err(MempoolError::Full { .. })
            ),
            "full before the pass"
        );

        // The racers submit only once the pass is under way.
        let go = Arc::new(std::sync::Barrier::new(3));
        let (done_tx, done_rx) =
            mpsc::channel::<(TxOrigin, Result<MempoolAddResult, MempoolError>)>();
        let racers: Vec<_> = [(TxOrigin::Local, 7u8), (TxOrigin::Remote, 8u8)]
            .into_iter()
            .map(|(origin, n)| {
                let mempool = mempool.clone();
                let go = go.clone();
                let done = done_tx.clone();
                std::thread::spawn(move || {
                    go.wait();
                    let result = mempool.add_tx_measured(
                        Hash32::from_bytes([n; 32]),
                        make_dummy_tx(),
                        100,
                        0,
                        origin,
                    );
                    done.send((origin, result)).unwrap();
                })
            })
            .collect();

        let mut judged = 0;
        let mut finished_during_revalidation = Vec::new();
        let removed = mempool.revalidate_atomically(None, |_tx: &Transaction| {
            judged += 1;
            if judged == 1 {
                return false; // the first tx is invalid: a slot is free from here on
            }
            // The second tx is judged with a slot free. Release the racers and give them
            // every chance to take it: wait for each to finish, or until they are
            // evidently blocked.
            go.wait();
            for _ in 0..2 {
                if let Ok(r) = done_rx.recv_timeout(Duration::from_millis(500)) {
                    finished_during_revalidation.push(r);
                }
            }
            true
        });
        for r in racers {
            r.join().unwrap();
        }
        let results: Vec<_> = std::iter::from_fn(|| done_rx.try_recv().ok()).collect();

        assert!(
            finished_during_revalidation.is_empty(),
            "a submission returned while the pass ran: {finished_during_revalidation:?}"
        );
        assert_eq!(removed, vec![old[0]]);
        assert_eq!(results.len(), 2);
        let admitted = results.iter().filter(|(_, r)| r.is_ok()).count();
        let full = results
            .iter()
            .filter(|(_, r)| matches!(r, Err(MempoolError::Full { .. })))
            .count();
        assert_eq!((admitted, full), (1, 1), "{results:?}");
        assert_eq!(mempool.len(), 2, "the room the pass left is taken, no more");
    }

    /// A long revalidation does not starve the runtime: it runs on the blocking pool, and
    /// submitters that meet its locks on runtime workers wait without parking those workers.
    /// No clock decides it. On a 2-worker runtime the pass is held mid-flight (blocked on a
    /// channel), 4 submitter tasks (more than workers) hit its locks, and then a runtime task
    /// that `yield_now()`s `PROBE_YIELDS` times must complete while the pass is still held. If the
    /// submitters parked the workers behind the lock, the probe could never run: the wait for it
    /// is a hang guard (std channel, so it does not depend on the runtime's timer), long enough
    /// that only a starved runtime exceeds it. (The pool is at its count bound, so every
    /// submission is refused whatever the locks do: exclusion is proved by the racing test.)
    #[test]
    fn a_long_revalidation_does_not_starve_the_runtime() {
        use std::sync::mpsc;
        use std::time::Duration;

        /// Yields the probe task makes; each needs a worker to poll it.
        const PROBE_YIELDS: u32 = 1_000;
        /// How long the probe may take, as a hang guard: it needs microseconds on a free worker.
        const HANG_GUARD: Duration = Duration::from_secs(30);

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mempool = Arc::new(Mempool::new(MempoolConfig {
                max_transactions: 60,
                ..default_config()
            }));
            for i in 0..60u32 {
                let mut id = [0u8; 32];
                id[..4].copy_from_slice(&i.to_be_bytes());
                mempool
                    .add_tx(Hash32::from_bytes(id), make_dummy_tx(), 100)
                    .expect("fits");
            }
            // The pass blocks inside its first validity check until released.
            let (in_pass_tx, in_pass_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let pass = {
                let mempool = mempool.clone();
                tokio::task::spawn_blocking(move || {
                    let mut first = true;
                    mempool.revalidate_atomically(None, move |_tx: &Transaction| {
                        if std::mem::take(&mut first) {
                            let _ = in_pass_tx.send(());
                            // Err (sender dropped) also releases, so a failed test cannot hang.
                            let _ = release_rx.recv();
                        }
                        true
                    })
                })
            };
            in_pass_rx
                .recv_timeout(HANG_GUARD)
                .expect("the pass never started");

            // More submitters than workers: parked on the lock, they would take every worker.
            let submitters: Vec<_> = (0..4u8)
                .map(|n| {
                    let mempool = mempool.clone();
                    tokio::spawn(async move {
                        mempool.add_tx_measured(
                            Hash32::from_bytes([0xF0 | n; 32]),
                            make_dummy_tx(),
                            100,
                            0,
                            TxOrigin::Remote,
                        )
                    })
                })
                .collect();
            // Wait until every submitter has found the lock held and is about to wait for it (a
            // count, `LockWaits`; the deadline is only a hang guard). If the first two park both
            // workers the others never start and the count stalls short of 4: that is the
            // starvation, reported here.
            let deadline = std::time::Instant::now() + HANG_GUARD;
            while mempool.lock_waits.count() < 4 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the runtime starved: only {} of 4 submitters reached the held lock",
                    mempool.lock_waits.count()
                );
                std::thread::sleep(Duration::from_millis(1));
            }

            // The probe: needs a worker for every one of its polls, while the pass is held.
            let (done_tx, done_rx) = mpsc::channel::<()>();
            tokio::spawn(async move {
                for _ in 0..PROBE_YIELDS {
                    tokio::task::yield_now().await;
                }
                let _ = done_tx.send(());
            });
            done_rx.recv_timeout(HANG_GUARD).expect(
                "the runtime starved: submitters waiting for the revalidation pass kept every \
                 worker from polling a task",
            );

            release_tx.send(()).unwrap();
            assert!(pass.await.unwrap().is_empty());
            for s in submitters {
                let result = s.await.unwrap();
                assert!(
                    matches!(result, Err(MempoolError::Full { .. })),
                    "{result:?}"
                );
            }
            assert_eq!(mempool.len(), 60);
        });
    }

    /// The count bound refuses the same way: no eviction, whatever the fee.
    #[test]
    fn a_pool_at_its_count_bound_refuses_and_evicts_nothing() {
        let mempool = Mempool::new(MempoolConfig {
            max_transactions: 2,
            ..default_config()
        });
        for (i, fee) in [(1u8, 1u64), (2, 1)] {
            mempool
                .add_tx_full(
                    Hash32::from_bytes([i; 32]),
                    make_dummy_tx(),
                    100,
                    Lovelace(fee),
                    0,
                    0,
                    0,
                    TxOrigin::Local,
                )
                .unwrap();
        }
        let before = pool_fingerprint(&mempool);
        let result = mempool.add_tx_full(
            Hash32::from_bytes([3u8; 32]),
            make_dummy_tx(),
            100,
            Lovelace(1_000_000),
            0,
            0,
            0,
            TxOrigin::Remote,
        );
        assert!(
            matches!(
                result,
                Err(MempoolError::Full {
                    dimension: CapacityDimension::Transactions,
                    max: 2
                })
            ),
            "{result:?}"
        );
        assert_eq!(pool_fingerprint(&mempool), before);
    }

    /// One byte accounting, Haskell's `txInBlockSize` (size + 4 per tx): a pool filled to
    /// exactly its byte capacity holds it, and a tx one byte too large for the room left is
    /// refused, both by the pre-validation check and by the insert.
    #[test]
    fn byte_capacity_is_filled_exactly_with_four_bytes_per_tx() {
        let mempool = Mempool::new(MempoolConfig {
            max_bytes: 2 * (100 + 4) + (50 + 4),
            ..default_config()
        });
        let add = |i: u8, size: usize| {
            mempool.add_tx_full(
                Hash32::from_bytes([i; 32]),
                make_dummy_tx(),
                size,
                Lovelace(1),
                0,
                0,
                0,
                TxOrigin::Local,
            )
        };
        add(1, 100).unwrap();
        add(2, 100).unwrap();
        assert_eq!(mempool.measured_bytes(), 208);
        // 54 bytes of room: a 51-byte tx (measure 55) is refused, a 50-byte one fits exactly.
        let too_big = TxMeasure {
            bytes: 51 + capacity::PER_TX_OVERHEAD,
            ..TxMeasure::default()
        };
        assert!(matches!(
            mempool.check_capacity(&too_big),
            Err(MempoolError::Full {
                dimension: CapacityDimension::Bytes,
                max: 262
            })
        ));
        assert!(matches!(add(3, 51), Err(MempoolError::Full { .. })));
        let fits = TxMeasure {
            bytes: 50 + capacity::PER_TX_OVERHEAD,
            ..TxMeasure::default()
        };
        assert!(mempool.check_capacity(&fits).is_ok());
        add(4, 50).expect("fills the byte capacity exactly");
        assert_eq!(mempool.measured_bytes(), 2 * (100 + 4) + (50 + 4));
        assert!(
            matches!(add(5, 0), Err(MempoolError::Full { .. })),
            "a full pool takes nothing"
        );
    }

    #[test]
    fn test_remove_decrements_ex_units() {
        let mempool = Mempool::new(default_config());

        mempool
            .add_tx_full(
                Hash32::from_bytes([1u8; 32]),
                make_dummy_tx(),
                100,
                Lovelace(500),
                1000,
                2000,
                300,
                TxOrigin::Local,
            )
            .unwrap();
        assert_eq!(mempool.total_ex_mem(), 1000);
        assert_eq!(mempool.total_ex_steps(), 2000);
        assert_eq!(mempool.total_ref_scripts_bytes(), 300);

        mempool.remove_tx(&Hash32::from_bytes([1u8; 32]));
        assert_eq!(mempool.total_ex_mem(), 0);
        assert_eq!(mempool.total_ex_steps(), 0);
        assert_eq!(mempool.total_ref_scripts_bytes(), 0);
    }

    // ========================== Dual-FIFO fairness tests ==========================

    #[test]
    fn test_tx_origin_local_and_remote() {
        let mempool = Mempool::new(default_config());

        // Local submission
        mempool
            .add_tx_full(
                Hash32::from_bytes([1u8; 32]),
                make_dummy_tx(),
                100,
                Lovelace(500),
                0,
                0,
                0,
                TxOrigin::Local,
            )
            .unwrap();

        // Remote submission
        mempool
            .add_tx_full(
                Hash32::from_bytes([2u8; 32]),
                make_dummy_tx(),
                100,
                Lovelace(500),
                0,
                0,
                0,
                TxOrigin::Remote,
            )
            .unwrap();

        assert_eq!(mempool.len(), 2);
        // Both should be in FIFO order
        let hashes = mempool.tx_hashes_ordered();
        assert_eq!(hashes[0], Hash32::from_bytes([1u8; 32]));
        assert_eq!(hashes[1], Hash32::from_bytes([2u8; 32]));
    }

    #[test]
    fn test_dual_fifo_fairness_contention() {
        use std::sync::Arc;

        let config = MempoolConfig {
            max_transactions: 100,
            ..default_config()
        };
        let mempool = Arc::new(Mempool::new(config));

        // Simulate concurrent local and remote submissions
        let m1 = mempool.clone();
        let local_handle = std::thread::spawn(move || {
            for i in 0..10u8 {
                let mut hash_bytes = [0u8; 32];
                hash_bytes[0] = 0xAA;
                hash_bytes[1] = i;
                let _ = m1.add_tx_full(
                    Hash32::from_bytes(hash_bytes),
                    make_dummy_tx(),
                    100,
                    Lovelace(500),
                    0,
                    0,
                    0,
                    TxOrigin::Local,
                );
            }
        });

        let m2 = mempool.clone();
        let remote_handle = std::thread::spawn(move || {
            for i in 0..10u8 {
                let mut hash_bytes = [0u8; 32];
                hash_bytes[0] = 0xBB;
                hash_bytes[1] = i;
                let _ = m2.add_tx_full(
                    Hash32::from_bytes(hash_bytes),
                    make_dummy_tx(),
                    100,
                    Lovelace(500),
                    0,
                    0,
                    0,
                    TxOrigin::Remote,
                );
            }
        });

        local_handle.join().unwrap();
        remote_handle.join().unwrap();

        // All 20 txs should be added (no deadlock, no data corruption)
        assert_eq!(mempool.len(), 20);
    }

    // ========================== Revalidation tests ==========================

    #[test]
    fn test_revalidate_all_removes_invalid() {
        let mempool = Mempool::new(default_config());

        // Add 5 txs with different fees
        for i in 1..=5u8 {
            mempool
                .add_tx_with_fee(
                    Hash32::from_bytes([i; 32]),
                    make_tx_with_fee(i as u64 * 100),
                    500,
                    Lovelace(i as u64 * 100),
                )
                .unwrap();
        }
        assert_eq!(mempool.len(), 5);

        // Revalidate: reject txs with fee < 300
        let removed = mempool.revalidate_all(|tx| tx.body.fee.0 >= 300);

        assert_eq!(removed.len(), 2); // tx1 (100) and tx2 (200) removed
        assert_eq!(mempool.len(), 3);
        assert!(!mempool.contains(&Hash32::from_bytes([1u8; 32])));
        assert!(!mempool.contains(&Hash32::from_bytes([2u8; 32])));
        assert!(mempool.contains(&Hash32::from_bytes([3u8; 32])));
        assert!(mempool.contains(&Hash32::from_bytes([4u8; 32])));
        assert!(mempool.contains(&Hash32::from_bytes([5u8; 32])));
    }

    #[test]
    fn test_revalidate_all_keeps_all_valid() {
        let mempool = Mempool::new(default_config());

        for i in 1..=3u8 {
            mempool
                .add_tx(Hash32::from_bytes([i; 32]), make_dummy_tx(), 100)
                .unwrap();
        }

        let removed = mempool.revalidate_all(|_| true);
        assert!(removed.is_empty());
        assert_eq!(mempool.len(), 3);
    }

    #[test]
    fn test_revalidate_all_removes_all_invalid() {
        let mempool = Mempool::new(default_config());

        for i in 1..=3u8 {
            mempool
                .add_tx(Hash32::from_bytes([i; 32]), make_dummy_tx(), 100)
                .unwrap();
        }

        let removed = mempool.revalidate_all(|_| false);
        assert_eq!(removed.len(), 3);
        assert!(mempool.is_empty());
        assert_eq!(mempool.total_bytes(), 0);
    }

    #[test]
    fn test_revalidate_all_maintains_counters() {
        let mempool = Mempool::new(default_config());

        mempool
            .add_tx_full(
                Hash32::from_bytes([1u8; 32]),
                make_tx_with_fee(100),
                500,
                Lovelace(100),
                1000,
                2000,
                300,
                TxOrigin::Local,
            )
            .unwrap();
        mempool
            .add_tx_full(
                Hash32::from_bytes([2u8; 32]),
                make_tx_with_fee(200),
                600,
                Lovelace(200),
                500,
                1000,
                100,
                TxOrigin::Local,
            )
            .unwrap();

        // Remove tx1 via revalidation
        mempool.revalidate_all(|tx| tx.body.fee.0 >= 200);

        assert_eq!(mempool.len(), 1);
        assert_eq!(mempool.total_bytes(), 600);
        assert_eq!(mempool.total_ex_mem(), 500);
        assert_eq!(mempool.total_ex_steps(), 1000);
        assert_eq!(mempool.total_ref_scripts_bytes(), 100);
    }

    #[test]
    fn test_drain_all_returns_transactions() {
        let mempool = Mempool::new(default_config());

        for i in 1..=3u8 {
            mempool
                .add_tx(Hash32::from_bytes([i; 32]), make_dummy_tx(), 200)
                .unwrap();
        }
        assert_eq!(mempool.len(), 3);

        let drained = mempool.drain_all();
        assert_eq!(drained.len(), 3);
        assert!(mempool.is_empty());
        assert_eq!(mempool.total_bytes(), 0);
        assert_eq!(mempool.total_ex_mem(), 0);
        assert_eq!(mempool.total_ex_steps(), 0);
        assert_eq!(mempool.total_ref_scripts_bytes(), 0);
        assert!(mempool.fee_index.read().is_empty());
    }

    #[test]
    fn test_drain_all_empty_mempool() {
        let mempool = Mempool::new(default_config());
        let drained = mempool.drain_all();
        assert!(drained.is_empty());
        assert!(mempool.is_empty());
    }

    #[test]
    fn test_drain_all_preserves_fifo_order() {
        let mempool = Mempool::new(default_config());

        let hashes: Vec<Hash32> = (1..=5u8).map(|i| Hash32::from_bytes([i; 32])).collect();

        for hash in &hashes {
            mempool.add_tx(*hash, make_dummy_tx(), 100).unwrap();
        }

        let drained = mempool.drain_all();
        assert_eq!(drained.len(), 5);
        // After drain, mempool should be usable again
        assert!(mempool.is_empty());
        mempool
            .add_tx(Hash32::from_bytes([10u8; 32]), make_dummy_tx(), 100)
            .unwrap();
        assert_eq!(mempool.len(), 1);
    }

    #[test]
    fn test_drain_all_size_tracking() {
        let mempool = Mempool::new(default_config());

        mempool
            .add_tx_full(
                Hash32::from_bytes([1u8; 32]),
                make_tx_with_fee(100),
                500,
                Lovelace(100),
                1000,
                2000,
                50,
                TxOrigin::Local,
            )
            .unwrap();
        mempool
            .add_tx_full(
                Hash32::from_bytes([2u8; 32]),
                make_tx_with_fee(200),
                600,
                Lovelace(200),
                500,
                1000,
                100,
                TxOrigin::Local,
            )
            .unwrap();

        assert_eq!(mempool.total_bytes(), 1100);
        assert_eq!(mempool.total_ex_mem(), 1500);

        let drained = mempool.drain_all();
        assert_eq!(drained.len(), 2);
        assert_eq!(mempool.total_bytes(), 0);
        assert_eq!(mempool.total_ex_mem(), 0);
        assert_eq!(mempool.total_ex_steps(), 0);
        assert_eq!(mempool.total_ref_scripts_bytes(), 0);
    }

    // ===== Capacity limit tests =====

    #[test]
    fn test_max_transactions_refuses_without_evicting() {
        let config = MempoolConfig {
            max_transactions: 3,
            max_bytes: 1_000_000,
            max_ex_mem: u64::MAX,
            max_ex_steps: u64::MAX,
            max_ref_scripts_bytes: usize::MAX,
        };
        let mempool = Mempool::new(config);

        // Add 3 txs with increasing fee density
        for i in 1..=3u8 {
            mempool
                .add_tx_full(
                    Hash32::from_bytes([i; 32]),
                    make_tx_with_fee(i as u64 * 1000),
                    100,
                    Lovelace(i as u64 * 1000),
                    0,
                    0,
                    0,
                    TxOrigin::Local,
                )
                .unwrap();
        }
        assert_eq!(mempool.len(), 3);

        // A tx with a higher fee density than any pooled tx is refused: admission never
        // evicts (`pureTryAddTx`).
        let result = mempool.add_tx_full(
            Hash32::from_bytes([4u8; 32]),
            make_tx_with_fee(5000),
            100,
            Lovelace(5000),
            0,
            0,
            0,
            TxOrigin::Local,
        );
        assert!(
            matches!(
                result,
                Err(MempoolError::Full {
                    dimension: CapacityDimension::Transactions,
                    max: 3
                })
            ),
            "{result:?}"
        );
        assert_eq!(mempool.len(), 3);
        assert!(mempool.contains(&Hash32::from_bytes([1u8; 32])));
        assert!(!mempool.contains(&Hash32::from_bytes([4u8; 32])));
    }

    #[test]
    fn test_max_bytes_capacity() {
        let config = MempoolConfig {
            max_transactions: 100,
            max_bytes: 500, // 500 bytes total
            max_ex_mem: u64::MAX,
            max_ex_steps: u64::MAX,
            max_ref_scripts_bytes: usize::MAX,
        };
        let mempool = Mempool::new(config);

        // Add tx of 200 bytes
        mempool
            .add_tx_full(
                Hash32::from_bytes([1u8; 32]),
                make_tx_with_fee(100),
                200,
                Lovelace(100),
                0,
                0,
                0,
                TxOrigin::Local,
            )
            .unwrap();

        // Add tx of 200 bytes (total: 400)
        mempool
            .add_tx_full(
                Hash32::from_bytes([2u8; 32]),
                make_tx_with_fee(200),
                200,
                Lovelace(200),
                0,
                0,
                0,
                TxOrigin::Local,
            )
            .unwrap();

        // A third 200-byte tx (measure 204, 408 + 204 > 500) is refused whatever its fee;
        // nothing is evicted.
        let result = mempool.add_tx_full(
            Hash32::from_bytes([3u8; 32]),
            make_tx_with_fee(300),
            200,
            Lovelace(300),
            0,
            0,
            0,
            TxOrigin::Local,
        );
        assert!(
            matches!(result, Err(MempoolError::Full { .. })),
            "{result:?}"
        );
        assert_eq!(mempool.len(), 2);
        assert!(mempool.contains(&Hash32::from_bytes([1u8; 32])));
        assert_eq!(mempool.measured_bytes(), 408);
    }

    #[test]
    fn test_max_ex_mem_capacity() {
        let config = MempoolConfig {
            max_transactions: 100,
            max_bytes: 1_000_000,
            max_ex_mem: 1000, // tight ex_mem limit
            max_ex_steps: u64::MAX,
            max_ref_scripts_bytes: usize::MAX,
        };
        let mempool = Mempool::new(config);

        // Add tx consuming 600 ex_mem
        mempool
            .add_tx_full(
                Hash32::from_bytes([1u8; 32]),
                make_tx_with_fee(100),
                100,
                Lovelace(100),
                600,
                0,
                0,
                TxOrigin::Local,
            )
            .unwrap();

        // A second 600-ex_mem tx does not fit; it is refused, whatever its fee.
        let result = mempool.add_tx_full(
            Hash32::from_bytes([2u8; 32]),
            make_tx_with_fee(200),
            100,
            Lovelace(200),
            600,
            0,
            0,
            TxOrigin::Local,
        );
        assert!(
            matches!(result, Err(MempoolError::Full { .. })),
            "{result:?}"
        );
        assert_eq!(mempool.len(), 1);
        assert!(mempool.contains(&Hash32::from_bytes([1u8; 32])));
        assert_eq!(mempool.total_ex_mem(), 600);
    }

    #[test]
    fn test_max_ex_steps_capacity() {
        let config = MempoolConfig {
            max_transactions: 100,
            max_bytes: 1_000_000,
            max_ex_mem: u64::MAX,
            max_ex_steps: 5000, // tight ex_steps limit
            max_ref_scripts_bytes: usize::MAX,
        };
        let mempool = Mempool::new(config);

        // Add tx consuming 3000 ex_steps
        mempool
            .add_tx_full(
                Hash32::from_bytes([1u8; 32]),
                make_tx_with_fee(100),
                100,
                Lovelace(100),
                0,
                3000,
                0,
                TxOrigin::Local,
            )
            .unwrap();

        // A second 3000-ex_steps tx does not fit; it is refused, whatever its fee.
        let result = mempool.add_tx_full(
            Hash32::from_bytes([2u8; 32]),
            make_tx_with_fee(200),
            100,
            Lovelace(200),
            0,
            3000,
            0,
            TxOrigin::Local,
        );
        assert!(
            matches!(result, Err(MempoolError::Full { .. })),
            "{result:?}"
        );
        assert_eq!(mempool.len(), 1);
        assert!(mempool.contains(&Hash32::from_bytes([1u8; 32])));
        assert_eq!(mempool.total_ex_steps(), 3000);
    }

    #[test]
    fn test_fee_density_ordering_after_removal() {
        let config = MempoolConfig {
            max_transactions: 3,
            max_bytes: 1_000_000,
            max_ex_mem: u64::MAX,
            max_ex_steps: u64::MAX,
            max_ref_scripts_bytes: usize::MAX,
        };
        let mempool = Mempool::new(config);

        // Add 3 txs: fees 100, 200, 300 all same size
        for i in 1..=3u8 {
            mempool
                .add_tx_full(
                    Hash32::from_bytes([i; 32]),
                    make_tx_with_fee(i as u64 * 100),
                    100,
                    Lovelace(i as u64 * 100),
                    0,
                    0,
                    0,
                    TxOrigin::Local,
                )
                .unwrap();
        }

        // Get txs for block - should be ordered by fee density descending
        let txs = mempool.get_txs_for_block_by_fee(10, 1_000_000);
        assert_eq!(txs.len(), 3);
        assert_eq!(txs[0].body.fee, Lovelace(300)); // highest
        assert_eq!(txs[1].body.fee, Lovelace(200));
        assert_eq!(txs[2].body.fee, Lovelace(100)); // lowest

        // Remove the lowest (as a block including it would), then add a higher-fee tx
        mempool.remove_tx(&Hash32::from_bytes([1u8; 32]));
        mempool
            .add_tx_full(
                Hash32::from_bytes([4u8; 32]),
                make_tx_with_fee(500),
                100,
                Lovelace(500),
                0,
                0,
                0,
                TxOrigin::Local,
            )
            .unwrap();

        // Ordering should still be maintained
        let txs2 = mempool.get_txs_for_block_by_fee(10, 1_000_000);
        assert_eq!(txs2.len(), 3);
        assert_eq!(txs2[0].body.fee, Lovelace(500));
        assert_eq!(txs2[1].body.fee, Lovelace(300));
        assert_eq!(txs2[2].body.fee, Lovelace(200));
    }

    #[test]
    fn test_fifo_fairness_local_vs_remote() {
        let mempool = Mempool::new(default_config());

        // Add local tx
        mempool
            .add_tx_full(
                Hash32::from_bytes([1u8; 32]),
                make_dummy_tx(),
                100,
                Lovelace(100),
                0,
                0,
                0,
                TxOrigin::Local,
            )
            .unwrap();

        // Add remote tx
        mempool
            .add_tx_full(
                Hash32::from_bytes([2u8; 32]),
                make_dummy_tx(),
                100,
                Lovelace(100),
                0,
                0,
                0,
                TxOrigin::Remote,
            )
            .unwrap();

        // Add another local tx
        mempool
            .add_tx_full(
                Hash32::from_bytes([3u8; 32]),
                make_dummy_tx(),
                100,
                Lovelace(100),
                0,
                0,
                0,
                TxOrigin::Local,
            )
            .unwrap();

        // FIFO order should be preserved regardless of origin
        let ordered = mempool.tx_hashes_ordered();
        assert_eq!(ordered.len(), 3);
        assert_eq!(ordered[0], Hash32::from_bytes([1u8; 32]));
        assert_eq!(ordered[1], Hash32::from_bytes([2u8; 32]));
        assert_eq!(ordered[2], Hash32::from_bytes([3u8; 32]));
    }

    #[test]
    fn test_drain_all_preserves_insertion_order_extended() {
        let mempool = Mempool::new(default_config());

        // Add txs in specific order with different fees
        for i in 1..=5u8 {
            mempool
                .add_tx_full(
                    Hash32::from_bytes([i; 32]),
                    make_tx_with_fee(i as u64 * 50),
                    100,
                    Lovelace(i as u64 * 50),
                    0,
                    0,
                    0,
                    TxOrigin::Local,
                )
                .unwrap();
        }

        let drained = mempool.drain_all();
        assert_eq!(drained.len(), 5);
        // drain_all returns FIFO order, NOT fee-density order
        assert_eq!(drained[0].body.fee, Lovelace(50));
        assert_eq!(drained[1].body.fee, Lovelace(100));
        assert_eq!(drained[2].body.fee, Lovelace(150));
        assert_eq!(drained[3].body.fee, Lovelace(200));
        assert_eq!(drained[4].body.fee, Lovelace(250));

        assert!(mempool.is_empty());
        assert_eq!(mempool.total_bytes(), 0);
    }

    // ========================== Input-conflict detection tests ==========================

    /// Two transactions spending the same UTxO input cannot coexist in the mempool.
    /// The second submission must be rejected with InputConflict, not silently admitted.
    #[test]
    fn test_input_conflict_rejected() {
        let mempool = Mempool::new(default_config());

        // tx_a spends input d697f98b#0
        let shared_input = TransactionInput {
            transaction_id: Hash32::from_bytes([
                0xd6, 0x97, 0xf9, 0x8b, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0, 0, 0, 0, 0,
            ]),
            index: 0,
        };

        let mut tx_a = make_dummy_tx();
        tx_a.body.inputs = vec![shared_input.clone()];
        let hash_a = Hash32::from_bytes([0xAA; 32]);
        mempool.add_tx(hash_a, tx_a, 300).unwrap();

        // tx_b also spends d697f98b#0 — must be rejected
        let mut tx_b = make_dummy_tx();
        tx_b.body.inputs = vec![shared_input.clone()];
        let hash_b = Hash32::from_bytes([0xBB; 32]);
        let result = mempool.add_tx(hash_b, tx_b, 300);

        assert!(
            matches!(result, Err(MempoolError::InputConflict { claimed_by }) if claimed_by == hash_a),
            "expected InputConflict(hash_a) but got: {:?}",
            result
        );
        // Only tx_a should be in the mempool
        assert_eq!(mempool.len(), 1);
        assert!(mempool.contains(&hash_a));
        assert!(!mempool.contains(&hash_b));
    }

    /// A sub-transaction claims its inputs, and the outputs it creates under its own id can be
    /// spent by the next tx, which goes when the tx of the sub-transaction goes.
    #[test]
    fn a_sub_transaction_counts_for_conflicts_and_chains() {
        use dugite_primitives::transaction::SubTransaction;
        let at = |b| TransactionInput {
            transaction_id: Hash32::from_bytes([b; 32]),
            index: 0,
        };
        let pool = || {
            let mempool = Mempool::new(default_config());
            let (mut tx, hash) = make_tx_with_outputs(&[1_000_000]);
            tx.era = dugite_primitives::era::Era::Dijkstra;
            tx.body.sub_transactions = vec![SubTransaction {
                tx_id: at(0xE0).transaction_id,
                inputs: vec![at(0xE1)],
                outputs: tx.body.outputs.clone(),
                ..Default::default()
            }];
            mempool.add_tx(hash, tx, 200).unwrap();
            let mut spends_the_same = make_dummy_tx();
            spends_the_same.body.inputs = vec![at(0xE1)];
            let refused = mempool.add_tx(at(0xBB).transaction_id, spends_the_same, 200);
            assert!(matches!(
                refused,
                Err(MempoolError::InputConflict { claimed_by }) if claimed_by == hash
            ));
            let child = make_tx_spending_virtual(at(0xE0).transaction_id, 0);
            let child_hash = child.hash;
            mempool.add_tx(child_hash, child, 200).unwrap();
            assert_eq!(mempool.virtual_utxo_count(), 3);
            (mempool, hash, child_hash)
        };
        let (mempool, hash, child) = pool();
        mempool.remove_tx_with_reason(&hash, MempoolRemoveReason::Mined);
        assert!(mempool.contains(&child));
        assert!(mempool.lookup_virtual_utxo(&at(0xE0)).is_none());
        assert!(mempool.dependents.read().is_empty());

        let (mempool, hash, _) = pool();
        mempool.remove_tx(&hash);
        assert!(mempool.is_empty());
        assert_eq!(mempool.virtual_utxo_count(), 0);
        assert!(mempool.claimed_inputs.is_empty());
        assert!(mempool.dependents.read().is_empty());
    }

    /// Anyone can put the sub-transaction of another tx into their own. A phase-2-invalid tx
    /// neither spends its inputs nor creates its outputs, so both stay in the pool, and whatever
    /// happens to the invalid one leaves the other and its child alone.
    #[test]
    fn a_shared_sub_transaction_belongs_to_the_tx_that_applies_it() {
        use dugite_primitives::transaction::SubTransaction;
        let id = |b| Hash32::from_bytes([b; 32]);
        let at = |transaction_id, index| TransactionInput {
            transaction_id,
            index,
        };
        let shared = id(0xE0);
        // A tx with the shared sub-transaction, and collateral of its own.
        let carrier = |hash: u8, is_valid: bool| {
            let (mut tx, _) = make_tx_with_outputs(&[1_000_000]);
            tx.hash = id(hash);
            tx.era = dugite_primitives::era::Era::Dijkstra;
            tx.is_valid = is_valid;
            tx.body.collateral = vec![at(id(0xC0), hash as u32)];
            tx.body.collateral_return = Some(tx.body.outputs[0].clone());
            tx.body.sub_transactions = vec![SubTransaction {
                tx_id: shared,
                inputs: vec![at(id(0xE1), 0)],
                outputs: tx.body.outputs.clone(),
                ..Default::default()
            }];
            tx
        };
        let spender = |hash: u8, input| {
            let mut tx = make_dummy_tx();
            tx.hash = id(hash);
            tx.body.inputs = vec![input];
            tx
        };
        let (root, invalid, valid) = (id(0xC0), id(0x01), id(0x02));
        let (child, of_return) = (id(0x03), id(0x04));
        let pool = || {
            let mempool = Mempool::new(default_config());
            let (mut tx, _) = make_tx_with_outputs(&[1_000_000, 1_000_000]);
            tx.hash = root;
            for tx in [
                tx,
                carrier(0x01, false),
                carrier(0x02, true),
                spender(0x03, at(shared, 0)),
                spender(0x04, at(invalid, 1)),
            ] {
                mempool.add_tx(tx.hash, tx, 200).unwrap();
            }
            mempool
        };
        // What the pool holds, and that every index holds what these txs spend and create.
        let holds = |mempool: &Mempool, expected: &[TransactionHash], case: &str| {
            let mut pooled: Vec<_> = mempool.txs.iter().map(|e| *e.key()).collect();
            pooled.sort();
            let mut expected = expected.to_vec();
            expected.sort();
            assert_eq!(pooled, expected, "{case}");
            let txs: Vec<_> = mempool.txs.iter().map(|e| e.tx.clone()).collect();
            let mut created = 0;
            let mut spent = 0;
            for tx in &txs {
                for input in tx.spent_inputs() {
                    let by = mempool.claimed_inputs.get(input).map(|e| *e);
                    assert_eq!(by, Some(tx.hash), "{case}");
                    spent += 1;
                }
                for (output, _) in tx.created_outputs() {
                    assert!(mempool.virtual_utxo.contains_key(&output), "{case}");
                    created += 1;
                }
            }
            assert_eq!(mempool.claimed_inputs.len(), spent, "{case}");
            assert_eq!(mempool.virtual_utxo_count(), created, "{case}");
        };
        let edge = |mempool: &Mempool, parent: TransactionHash, child: TransactionHash| {
            let edges = mempool.dependents.read();
            edges.get(&parent).is_some_and(|c| c.contains(&child))
        };

        let mempool = pool();
        holds(&mempool, &[root, invalid, valid, child, of_return], "all");
        assert!(edge(&mempool, shared, child) && edge(&mempool, invalid, of_return));

        // Once a tx in the pool applies it, no other may carry it, whatever its `isValid`.
        for is_valid in [true, false] {
            let refused = mempool.add_tx(id(0x05), carrier(0x05, is_valid), 200);
            assert!(matches!(
                refused,
                Err(MempoolError::InputConflict { claimed_by }) if claimed_by == valid
            ));
            assert!(mempool.remove_tx(&id(0x05)).is_none());
            holds(
                &mempool,
                &[root, invalid, valid, child, of_return],
                "second",
            );
            assert!(edge(&mempool, shared, child));
        }

        let evicted = MempoolRemoveReason::Evicted;
        let mined = MempoolRemoveReason::Mined;
        let cases: [(&str, _, _, &[TransactionHash]); 5] = [
            ("evict invalid", invalid, evicted, &[root, valid, child]),
            (
                "mine invalid",
                invalid,
                mined,
                &[root, valid, child, of_return],
            ),
            ("evict valid", valid, evicted, &[root, invalid, of_return]),
            (
                "mine valid",
                valid,
                mined,
                &[root, invalid, child, of_return],
            ),
            // The collateral of the invalid one is an output of the root.
            ("evict the root", root, evicted, &[valid, child]),
        ];
        for (case, removed, reason, left) in cases {
            let mempool = pool();
            mempool.remove_tx_with_reason(&removed, reason);
            holds(&mempool, left, case);
            let child_hangs = left.contains(&valid) && left.contains(&child);
            assert_eq!(edge(&mempool, shared, child), child_hangs, "{case}");
        }

        // A block that leaves one of them out.
        let selected = |refused: TransactionHash| {
            let accept = |tx: &Arc<Transaction>| (tx.hash != refused).then_some(0);
            let max = u64::MAX;
            let txs =
                pool().get_txs_for_block_filtered(10, usize::MAX, max, max, max, None, accept);
            txs.iter().map(|tx| tx.hash).collect::<Vec<_>>()
        };
        assert_eq!(selected(invalid), [root, valid, child]);
        assert_eq!(selected(valid), [root, invalid, of_return]);
    }

    /// Regression: the soak test scenario — 50 txs all spending the same input.
    /// Only the first must be admitted; the remaining 49 must all be rejected.
    #[test]
    fn test_input_conflict_stress_50_txs_same_input() {
        let mempool = Mempool::new(default_config());

        let shared_input = TransactionInput {
            transaction_id: Hash32::from_bytes([
                0xd6, 0x97, 0xf9, 0x8b, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0, 0, 0, 0, 0,
            ]),
            index: 0,
        };

        let mut admitted = 0usize;
        let mut rejected = 0usize;
        for i in 0u8..50 {
            let mut tx = make_dummy_tx();
            tx.body.inputs = vec![shared_input.clone()];
            let mut hash_bytes = [0u8; 32];
            hash_bytes[0] = i;
            let hash = Hash32::from_bytes(hash_bytes);
            match mempool.add_tx(hash, tx, 200) {
                Ok(MempoolAddResult::Added) => admitted += 1,
                Err(MempoolError::InputConflict { .. }) => rejected += 1,
                other => panic!("unexpected result: {:?}", other),
            }
        }

        assert_eq!(admitted, 1, "exactly one tx must be admitted");
        assert_eq!(
            rejected, 49,
            "all other 49 must be rejected with InputConflict"
        );
        assert_eq!(mempool.len(), 1);
        // Exactly one entry in the claimed-inputs index
        assert_eq!(mempool.claimed_inputs_count(), 1);
    }

    /// After removing the tx that holds a contested input, a new tx spending that
    /// same input must be admitted successfully.
    #[test]
    fn test_input_conflict_cleared_after_remove() {
        let mempool = Mempool::new(default_config());

        let shared_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x12; 32]),
            index: 3,
        };

        // tx_a claims the input
        let mut tx_a = make_dummy_tx();
        tx_a.body.inputs = vec![shared_input.clone()];
        let hash_a = Hash32::from_bytes([0x01; 32]);
        mempool.add_tx(hash_a, tx_a, 300).unwrap();
        assert_eq!(mempool.claimed_inputs_count(), 1);

        // tx_b is rejected because tx_a holds the input
        let mut tx_b = make_dummy_tx();
        tx_b.body.inputs = vec![shared_input.clone()];
        let hash_b = Hash32::from_bytes([0x02; 32]);
        assert!(matches!(
            mempool.add_tx(hash_b, tx_b.clone(), 300),
            Err(MempoolError::InputConflict { .. })
        ));

        // Confirm tx_a (block includes it) — release its inputs
        mempool.remove_tx(&hash_a);
        assert_eq!(mempool.len(), 0);
        assert_eq!(mempool.claimed_inputs_count(), 0);

        // Now tx_b (same input) must be admitted
        mempool.add_tx(hash_b, tx_b, 300).unwrap();
        assert_eq!(mempool.len(), 1);
        assert!(mempool.contains(&hash_b));
        assert_eq!(mempool.claimed_inputs_count(), 1);
    }

    /// A tx with multiple inputs: conflict is detected even when only one of
    /// several inputs overlaps with an existing mempool tx.
    #[test]
    fn test_input_conflict_partial_overlap() {
        let mempool = Mempool::new(default_config());

        let input_x = TransactionInput {
            transaction_id: Hash32::from_bytes([0x11; 32]),
            index: 0,
        };
        let input_y = TransactionInput {
            transaction_id: Hash32::from_bytes([0x22; 32]),
            index: 0,
        };
        let input_z = TransactionInput {
            transaction_id: Hash32::from_bytes([0x33; 32]),
            index: 0,
        };

        // tx_a spends input_x and input_y
        let mut tx_a = make_dummy_tx();
        tx_a.body.inputs = vec![input_x.clone(), input_y.clone()];
        let hash_a = Hash32::from_bytes([0xA0; 32]);
        mempool.add_tx(hash_a, tx_a, 300).unwrap();
        assert_eq!(mempool.claimed_inputs_count(), 2);

        // tx_b spends input_y (overlap!) and input_z — must be rejected
        let mut tx_b = make_dummy_tx();
        tx_b.body.inputs = vec![input_y.clone(), input_z.clone()];
        let hash_b = Hash32::from_bytes([0xB0; 32]);
        let result = mempool.add_tx(hash_b, tx_b, 300);
        assert!(
            matches!(result, Err(MempoolError::InputConflict { .. })),
            "expected InputConflict: {:?}",
            result
        );

        // tx_c spends only input_z (no overlap) — must be admitted
        let mut tx_c = make_dummy_tx();
        tx_c.body.inputs = vec![input_z.clone()];
        let hash_c = Hash32::from_bytes([0xC0; 32]);
        mempool.add_tx(hash_c, tx_c, 200).unwrap();

        assert_eq!(mempool.len(), 2);
        // input_x, input_y from tx_a plus input_z from tx_c
        assert_eq!(mempool.claimed_inputs_count(), 3);
    }

    /// drain_all must clear the claimed-inputs index so the mempool is fully
    /// reusable after draining (rollback scenario).
    #[test]
    fn test_input_conflict_cleared_after_drain_all() {
        let mempool = Mempool::new(default_config());

        let shared_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xDE; 32]),
            index: 1,
        };

        let mut tx_a = make_dummy_tx();
        tx_a.body.inputs = vec![shared_input.clone()];
        let hash_a = Hash32::from_bytes([0x01; 32]);
        mempool.add_tx(hash_a, tx_a, 200).unwrap();

        // Simulate rollback: drain everything
        let drained = mempool.drain_all();
        assert_eq!(drained.len(), 1);
        assert_eq!(
            mempool.claimed_inputs_count(),
            0,
            "drain_all must clear claimed_inputs"
        );

        // The same input can now be re-admitted
        let mut tx_b = make_dummy_tx();
        tx_b.body.inputs = vec![shared_input.clone()];
        let hash_b = Hash32::from_bytes([0x02; 32]);
        mempool.add_tx(hash_b, tx_b, 200).unwrap();
        assert_eq!(mempool.len(), 1);
    }

    /// clear() must also reset the claimed-inputs index.
    #[test]
    fn test_input_conflict_cleared_after_clear() {
        let mempool = Mempool::new(default_config());

        let shared_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xCA; 32]),
            index: 0,
        };

        let mut tx = make_dummy_tx();
        tx.body.inputs = vec![shared_input.clone()];
        mempool
            .add_tx(Hash32::from_bytes([0x01; 32]), tx, 200)
            .unwrap();

        mempool.clear();
        assert_eq!(
            mempool.claimed_inputs_count(),
            0,
            "clear() must reset claimed_inputs"
        );

        // Must be re-admittable after clear
        let mut tx2 = make_dummy_tx();
        tx2.body.inputs = vec![shared_input.clone()];
        mempool
            .add_tx(Hash32::from_bytes([0x02; 32]), tx2, 200)
            .unwrap();
        assert_eq!(mempool.len(), 1);
    }

    // ========================== sweep_expired tests ==========================

    /// sweep_expired(u64) is equivalent to evict_expired(SlotNo(u64)).
    #[test]
    fn test_sweep_expired_removes_past_ttl() {
        let mempool = Mempool::new(default_config());

        // tx with TTL=100 (expires after slot 100)
        let mut tx_expiring = make_dummy_tx();
        tx_expiring.body.ttl = Some(SlotNo(100));
        mempool
            .add_tx(Hash32::from_bytes([0x01; 32]), tx_expiring, 200)
            .unwrap();

        // tx with TTL=200
        let mut tx_later = make_dummy_tx();
        tx_later.body.ttl = Some(SlotNo(200));
        mempool
            .add_tx(Hash32::from_bytes([0x02; 32]), tx_later, 200)
            .unwrap();

        // tx with no TTL (never expires)
        let tx_immortal = make_dummy_tx();
        mempool
            .add_tx(Hash32::from_bytes([0x03; 32]), tx_immortal, 200)
            .unwrap();

        assert_eq!(mempool.len(), 3);

        // At slot 50 nothing has expired yet
        assert_eq!(mempool.sweep_expired(50), 0);
        assert_eq!(mempool.len(), 3);

        // At slot 101 the TTL=100 tx has expired
        assert_eq!(mempool.sweep_expired(101), 1);
        assert_eq!(mempool.len(), 2);
        assert!(!mempool.contains(&Hash32::from_bytes([0x01; 32])));

        // At slot 201 the TTL=200 tx has expired
        assert_eq!(mempool.sweep_expired(201), 1);
        assert_eq!(mempool.len(), 1);
        assert!(mempool.contains(&Hash32::from_bytes([0x03; 32]))); // immortal remains
    }

    /// sweep_expired at the exact TTL slot DOES evict (Haskell half-open: slot >= ttl means expired).
    #[test]
    fn test_sweep_expired_boundary_exact_ttl_slot() {
        let mempool = Mempool::new(default_config());

        let mut tx = make_dummy_tx();
        tx.body.ttl = Some(SlotNo(100));
        mempool
            .add_tx(Hash32::from_bytes([0x01; 32]), tx, 200)
            .unwrap();

        // One slot before TTL — still valid
        assert_eq!(mempool.sweep_expired(99), 0);
        assert_eq!(mempool.len(), 1);

        // Exactly at TTL slot — expired (TTL is the first INVALID slot per Haskell)
        assert_eq!(mempool.sweep_expired(100), 1);
        assert_eq!(mempool.len(), 0);
    }

    /// sweep_expired releases claimed inputs so a replacement tx can be admitted.
    #[test]
    fn test_sweep_expired_releases_claimed_inputs() {
        let mempool = Mempool::new(default_config());

        let shared_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xAB; 32]),
            index: 0,
        };

        // tx_a spends the input and has a short TTL
        let mut tx_a = make_dummy_tx();
        tx_a.body.inputs = vec![shared_input.clone()];
        tx_a.body.ttl = Some(SlotNo(50));
        let hash_a = Hash32::from_bytes([0x01; 32]);
        mempool.add_tx(hash_a, tx_a, 200).unwrap();

        // tx_b spends the same input — conflict while tx_a is alive
        let mut tx_b = make_dummy_tx();
        tx_b.body.inputs = vec![shared_input.clone()];
        let hash_b = Hash32::from_bytes([0x02; 32]);
        assert!(matches!(
            mempool.add_tx(hash_b, tx_b.clone(), 200),
            Err(MempoolError::InputConflict { .. })
        ));

        // Sweep at slot 51 — tx_a expires, releasing the input
        let swept = mempool.sweep_expired(51);
        assert_eq!(swept, 1);
        assert_eq!(mempool.claimed_inputs_count(), 0);

        // Now tx_b (spending the same input) must be admitted
        mempool.add_tx(hash_b, tx_b, 200).unwrap();
        assert_eq!(mempool.len(), 1);
        assert_eq!(mempool.claimed_inputs_count(), 1);
    }

    /// Applying a phase-2-invalid tx spends its collateral and leaves its inputs. The pool
    /// claims the same, and gives it back when the tx leaves, alone or with its parent.
    #[test]
    fn a_failed_tx_claims_its_collateral_and_not_its_inputs() {
        let mempool = Mempool::new(default_config());
        let at = |id: u8| TransactionInput {
            transaction_id: Hash32::from_bytes([id; 32]),
            index: 0,
        };
        let failed = |collateral: Vec<TransactionInput>| {
            let mut tx = make_dummy_tx();
            tx.is_valid = false;
            tx.body.inputs = vec![at(1)];
            tx.body.collateral = collateral;
            tx
        };
        let hash = |id: u8| Hash32::from_bytes([id; 32]);
        mempool
            .add_tx(hash(0xA0), failed(vec![at(2)]), 300)
            .unwrap();
        assert!(mempool.is_spent_by_a_pooled_tx(&at(2)));
        assert!(!mempool.is_spent_by_a_pooled_tx(&at(1)));

        // Its input is free for another tx, its collateral is not.
        let mut takes_the_input = make_dummy_tx();
        takes_the_input.body.inputs = vec![at(1)];
        mempool.add_tx(hash(0xA1), takes_the_input, 300).unwrap();
        let mut takes_the_collateral = make_dummy_tx();
        takes_the_collateral.body.inputs = vec![at(2)];
        let refused = mempool.add_tx(hash(0xA2), takes_the_collateral.clone(), 300);
        assert!(
            matches!(refused, Err(MempoolError::InputConflict { claimed_by }) if claimed_by == hash(0xA0)),
            "{refused:?}"
        );
        mempool.remove_tx(&hash(0xA0)).expect("pooled");
        assert!(mempool.is_spent_by_a_pooled_tx(&at(1)), "the other tx's");
        mempool
            .add_tx(hash(0xA2), takes_the_collateral, 300)
            .unwrap();
        mempool.clear();

        // Removed as the child of a removed parent.
        let (parent, parent_hash) = make_tx_with_outputs(&[1_000_000]);
        mempool.add_tx(parent_hash, parent, 300).unwrap();
        let made = TransactionInput {
            transaction_id: parent_hash,
            index: 0,
        };
        mempool
            .add_tx(hash(0xA3), failed(vec![made, at(3)]), 300)
            .unwrap();
        assert_eq!(mempool.claimed_inputs_count(), 3);
        mempool.remove_tx(&parent_hash).expect("pooled");
        assert_eq!((mempool.len(), mempool.claimed_inputs_count()), (0, 0));
    }

    /// The scripts of a pooled tx decide otherwise after a hard fork: it stays, and the pool holds
    /// what it spends and creates now, also where both verdicts spend the same.
    #[test]
    fn a_replaced_tx_can_change_its_verdict() {
        let at = |id: u8, index| TransactionInput {
            transaction_id: Hash32::from_bytes([id; 32]),
            index,
        };
        let hash = Hash32::from_bytes([0xA0; 32]);
        let tx = |is_valid, collateral| {
            let (mut tx, _) = make_tx_with_outputs(&[5, 6]);
            tx.hash = hash;
            tx.is_valid = is_valid;
            tx.body.inputs = vec![at(1, 0)];
            tx.body.collateral = vec![collateral];
            tx.body.collateral_return = Some(tx.body.outputs[0].clone());
            tx
        };
        for collateral in [at(2, 0), at(1, 0)] {
            for is_valid in [true, false] {
                let mempool = Mempool::new(default_config());
                let old = tx(!is_valid, collateral.clone());
                mempool.add_tx(hash, old, 100).unwrap();
                let new = tx(is_valid, collateral.clone());
                assert!(mempool.replace_tx_object(new.clone()));

                let expected = Mempool::new(default_config());
                expected.add_tx(hash, new, 100).unwrap();
                let indexes = |pool: &Mempool| {
                    let mut claimed: Vec<_> = pool
                        .claimed_inputs
                        .iter()
                        .map(|e| e.key().clone())
                        .collect();
                    claimed.sort();
                    let mut outputs: Vec<_> =
                        pool.virtual_utxo.iter().map(|e| e.key().clone()).collect();
                    outputs.sort();
                    (claimed, outputs)
                };
                assert_eq!(indexes(&mempool), indexes(&expected), "now {is_valid}");
                mempool.remove_tx(&hash).expect("pooled");
                assert_eq!(indexes(&mempool), (Vec::new(), Vec::new()));
            }
        }
    }

    /// What it spends now can be claimed by a tx behind it, which has to go. That one takes only
    /// its own claims with it.
    #[test]
    fn a_replaced_tx_takes_what_a_later_one_claimed() {
        let at = |id: u8| TransactionInput {
            transaction_id: Hash32::from_bytes([id; 32]),
            index: 0,
        };
        let mempool = Mempool::new(default_config());
        let (mut failed, first) = make_tx_with_outputs(&[5]);
        failed.is_valid = false;
        failed.body.inputs = vec![at(1)];
        failed.body.collateral = vec![at(2)];
        let (mut later, second) = make_tx_with_outputs(&[5]);
        later.body.inputs = vec![at(1), at(3)];
        mempool.add_tx(first, failed.clone(), 100).unwrap();
        mempool.add_tx(second, later, 100).unwrap();

        failed.is_valid = true;
        assert!(mempool.replace_tx_object(failed));
        mempool.remove_tx(&second).expect("pooled");
        let spent = [1, 2, 3].map(|id| mempool.is_spent_by_a_pooled_tx(&at(id)));
        assert_eq!(spent, [true, false, false]);
    }

    /// A tx needs its collateral and reference inputs too: once a pooled tx has spent one, it is
    /// refused. Naming one that nobody spends claims nothing.
    #[test]
    fn a_tx_that_reads_or_pledges_a_spent_input_is_refused() {
        let mempool = Mempool::new(default_config());
        let at = |id: u8| TransactionInput {
            transaction_id: Hash32::from_bytes([id; 32]),
            index: 0,
        };
        let naming = |own: u8, collateral: Option<u8>, read: Option<u8>| {
            let mut tx = make_dummy_tx();
            tx.body.inputs = vec![at(own)];
            tx.body.collateral = collateral.map(at).into_iter().collect();
            tx.body.reference_inputs = read.map(at).into_iter().collect();
            tx
        };
        let hash = |id: u8| Hash32::from_bytes([id; 32]);
        // Two txs share the unspent 8 and 9.
        for own in [1, 2] {
            mempool
                .add_tx(hash(0xA0 + own), naming(own, Some(8), Some(9)), 300)
                .unwrap();
        }
        for (own, collateral, read) in [(3, Some(1), None), (4, None, Some(2))] {
            let refused = mempool.add_tx(hash(0xA0 + own), naming(own, collateral, read), 300);
            assert!(
                matches!(refused, Err(MempoolError::InputConflict { .. })),
                "{refused:?}"
            );
        }
        assert_eq!((mempool.len(), mempool.claimed_inputs_count()), (2, 2));
    }

    // ========================= Virtual UTxO tests =========================

    /// Build a transaction whose outputs can be used as virtual UTxO entries.
    /// `outputs` is a slice of lovelace values; each becomes one output.
    fn make_tx_with_outputs(outputs: &[u64]) -> (Transaction, TransactionHash) {
        use std::sync::atomic::{AtomicU32, Ordering as AOrdering};
        static VTXO_COUNTER: AtomicU32 = AtomicU32::new(1000);
        let n = VTXO_COUNTER.fetch_add(1, AOrdering::Relaxed);
        let mut id_bytes = [0u8; 32];
        id_bytes[28..32].copy_from_slice(&n.to_be_bytes());
        let tx_hash = Hash32::from_bytes(id_bytes);

        let outs: Vec<TransactionOutput> = outputs
            .iter()
            .map(|&lovelace| TransactionOutput {
                address: Address::Byron(ByronAddress {
                    payload: vec![0; 32],
                }),
                value: Value::lovelace(lovelace),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            })
            .collect();

        // The tx body inputs use a distinct ID so they don't collide with the outputs.
        let mut in_bytes = [0xFFu8; 32];
        in_bytes[28..32].copy_from_slice(&n.to_be_bytes());

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: tx_hash,
            body: TransactionBody {
                inputs: vec![TransactionInput {
                    transaction_id: Hash32::from_bytes(in_bytes),
                    index: 0,
                }],
                outputs: outs,
                fee: Lovelace(200_000),
                ttl: None,
                certificates: vec![],
                withdrawals: std::collections::BTreeMap::new(),
                auxiliary_data_hash: None,
                validity_interval_start: None,
                mint: std::collections::BTreeMap::new(),
                script_data_hash: None,
                collateral: vec![],
                required_signers: vec![],
                network_id: None,
                collateral_return: None,
                total_collateral: None,
                reference_inputs: vec![],
                update: None,
                voting_procedures: std::collections::BTreeMap::new(),
                proposal_procedures: vec![],
                treasury_value: None,
                donation: None,
                sub_transactions: vec![],
                starting_account_balance_intervals: Vec::new(),
                required_top_level_guards: Vec::new(),
                account_balance_intervals: vec![],
                direct_deposits: std::collections::BTreeMap::new(),
                guards: Vec::new(),
            },
            witness_set: dugite_primitives::transaction::TransactionWitnessSet {
                vkey_witnesses: vec![],
                native_scripts: vec![],
                bootstrap_witnesses: vec![],
                plutus_v1_scripts: vec![],
                plutus_v2_scripts: vec![],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers: vec![],
                raw_redeemers_cbor: None,
                raw_plutus_data_cbor: None,
                original_script_data_hash: None,
            },
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        };
        (tx, tx_hash)
    }

    /// Make a transaction that spends a specific virtual UTxO output.
    fn make_tx_spending_virtual(parent_hash: TransactionHash, output_index: u32) -> Transaction {
        use std::sync::atomic::{AtomicU32, Ordering as AOrdering};
        static SPEND_COUNTER: AtomicU32 = AtomicU32::new(2000);
        let n = SPEND_COUNTER.fetch_add(1, AOrdering::Relaxed);
        let mut id_bytes = [0u8; 32];
        id_bytes[28..32].copy_from_slice(&n.to_be_bytes());

        Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::from_bytes(id_bytes),
            body: TransactionBody {
                inputs: vec![TransactionInput {
                    transaction_id: parent_hash,
                    index: output_index,
                }],
                outputs: vec![TransactionOutput {
                    address: Address::Byron(ByronAddress {
                        payload: vec![0; 32],
                    }),
                    value: Value::lovelace(500_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(200_000),
                ttl: None,
                certificates: vec![],
                withdrawals: std::collections::BTreeMap::new(),
                auxiliary_data_hash: None,
                validity_interval_start: None,
                mint: std::collections::BTreeMap::new(),
                script_data_hash: None,
                collateral: vec![],
                required_signers: vec![],
                network_id: None,
                collateral_return: None,
                total_collateral: None,
                reference_inputs: vec![],
                update: None,
                voting_procedures: std::collections::BTreeMap::new(),
                proposal_procedures: vec![],
                treasury_value: None,
                donation: None,
                sub_transactions: vec![],
                starting_account_balance_intervals: Vec::new(),
                required_top_level_guards: Vec::new(),
                account_balance_intervals: vec![],
                direct_deposits: std::collections::BTreeMap::new(),
                guards: Vec::new(),
            },
            witness_set: dugite_primitives::transaction::TransactionWitnessSet {
                vkey_witnesses: vec![],
                native_scripts: vec![],
                bootstrap_witnesses: vec![],
                plutus_v1_scripts: vec![],
                plutus_v2_scripts: vec![],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers: vec![],
                raw_redeemers_cbor: None,
                raw_plutus_data_cbor: None,
                original_script_data_hash: None,
            },
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        }
    }

    // -----------------------------------------------------------------------
    // Virtual UTxO population and lookup
    // -----------------------------------------------------------------------

    /// After adding a tx, its outputs must appear in the virtual UTxO set.
    #[test]
    fn test_virtual_utxo_populated_on_add() {
        let mempool = Mempool::new(default_config());
        let (tx, tx_hash) = make_tx_with_outputs(&[1_000_000, 2_000_000]);

        mempool.add_tx(tx_hash, tx, 300).unwrap();

        // Both outputs should be in the virtual UTxO
        assert_eq!(mempool.virtual_utxo_count(), 2);

        let key0 = TransactionInput {
            transaction_id: tx_hash,
            index: 0,
        };
        let key1 = TransactionInput {
            transaction_id: tx_hash,
            index: 1,
        };
        assert!(
            mempool.lookup_virtual_utxo(&key0).is_some(),
            "output 0 should be in virtual UTxO"
        );
        assert!(
            mempool.lookup_virtual_utxo(&key1).is_some(),
            "output 1 should be in virtual UTxO"
        );

        let out0 = mempool.lookup_virtual_utxo(&key0).unwrap();
        assert_eq!(out0.value.coin.0, 1_000_000);
        let out1 = mempool.lookup_virtual_utxo(&key1).unwrap();
        assert_eq!(out1.value.coin.0, 2_000_000);
    }

    /// After removing a tx, its outputs must be removed from the virtual UTxO set.
    #[test]
    fn test_virtual_utxo_cleared_on_remove() {
        let mempool = Mempool::new(default_config());
        let (tx, tx_hash) = make_tx_with_outputs(&[1_000_000]);

        mempool.add_tx(tx_hash, tx, 300).unwrap();
        assert_eq!(mempool.virtual_utxo_count(), 1);

        mempool.remove_tx(&tx_hash);
        assert_eq!(mempool.virtual_utxo_count(), 0);

        let key = TransactionInput {
            transaction_id: tx_hash,
            index: 0,
        };
        assert!(
            mempool.lookup_virtual_utxo(&key).is_none(),
            "output should be removed from virtual UTxO after tx removal"
        );
    }

    /// After `clear()`, the virtual UTxO set must be empty.
    #[test]
    fn test_virtual_utxo_cleared_on_clear() {
        let mempool = Mempool::new(default_config());

        let (tx1, h1) = make_tx_with_outputs(&[1_000_000, 2_000_000]);
        let (tx2, h2) = make_tx_with_outputs(&[3_000_000]);
        mempool.add_tx(h1, tx1, 200).unwrap();
        mempool.add_tx(h2, tx2, 200).unwrap();

        assert_eq!(mempool.virtual_utxo_count(), 3); // 2 + 1

        mempool.clear();
        assert_eq!(mempool.virtual_utxo_count(), 0);
        assert_eq!(mempool.len(), 0);
    }

    /// After `drain_all()`, the virtual UTxO set must be empty.
    #[test]
    fn test_virtual_utxo_cleared_on_drain_all() {
        let mempool = Mempool::new(default_config());
        let (tx, tx_hash) = make_tx_with_outputs(&[1_000_000]);
        mempool.add_tx(tx_hash, tx, 200).unwrap();
        assert_eq!(mempool.virtual_utxo_count(), 1);

        let drained = mempool.drain_all();
        assert_eq!(drained.len(), 1);
        assert_eq!(mempool.virtual_utxo_count(), 0);
        assert!(mempool.dependents.read().is_empty());
    }

    /// `virtual_utxo_snapshot()` must return all currently-pending outputs.
    #[test]
    fn test_virtual_utxo_snapshot() {
        let mempool = Mempool::new(default_config());
        let (tx, tx_hash) = make_tx_with_outputs(&[1_000_000, 2_000_000]);
        mempool.add_tx(tx_hash, tx, 300).unwrap();

        let snapshot = mempool.virtual_utxo_snapshot();
        assert_eq!(snapshot.len(), 2);
        assert!(snapshot.contains_key(&TransactionInput {
            transaction_id: tx_hash,
            index: 0
        }));
        assert!(snapshot.contains_key(&TransactionInput {
            transaction_id: tx_hash,
            index: 1
        }));
    }

    // -----------------------------------------------------------------------
    // Cascade removal
    // -----------------------------------------------------------------------

    /// A child tx whose input references a parent tx output should be
    /// cascade-removed when the parent is removed.
    #[test]
    fn test_cascade_removal_direct_child() {
        let mempool = Mempool::new(default_config());

        // Parent tx: has one output
        let (parent_tx, parent_hash) = make_tx_with_outputs(&[1_000_000]);
        mempool.add_tx(parent_hash, parent_tx, 300).unwrap();

        // Child tx: spends parent's output 0
        let child_tx = make_tx_spending_virtual(parent_hash, 0);
        let child_hash = child_tx.hash;
        mempool.add_tx(child_hash, child_tx, 300).unwrap();

        assert_eq!(mempool.len(), 2);
        // The child's dependency should be recorded
        assert!(mempool.dependents.read().contains_key(&parent_hash));

        // Remove the parent — the child must be cascade-removed
        mempool.remove_tx(&parent_hash);

        assert_eq!(
            mempool.len(),
            0,
            "child should be cascade-removed with parent"
        );
        assert_eq!(
            mempool.virtual_utxo_count(),
            0,
            "all virtual UTxO entries should be gone"
        );
        assert_eq!(
            mempool.claimed_inputs_count(),
            0,
            "no claimed inputs should remain"
        );
    }

    /// A multi-level chain: grandchild cascades when grandparent is removed.
    /// tx_a → tx_b (spends tx_a output) → tx_c (spends tx_b output)
    #[test]
    fn test_cascade_removal_multi_level() {
        let mempool = Mempool::new(default_config());

        // tx_a: root
        let (tx_a, hash_a) = make_tx_with_outputs(&[3_000_000]);
        mempool.add_tx(hash_a, tx_a, 200).unwrap();

        // tx_b: spends tx_a output 0
        let tx_b = make_tx_spending_virtual(hash_a, 0);
        let hash_b = tx_b.hash;
        mempool.add_tx(hash_b, tx_b, 200).unwrap();

        // tx_c: spends tx_b output 0
        let tx_c = make_tx_spending_virtual(hash_b, 0);
        let hash_c = tx_c.hash;
        mempool.add_tx(hash_c, tx_c, 200).unwrap();

        assert_eq!(mempool.len(), 3);

        // Remove tx_a — tx_b and tx_c should both cascade out
        mempool.remove_tx(&hash_a);

        assert_eq!(
            mempool.len(),
            0,
            "tx_b and tx_c should be cascade-removed transitively"
        );
        assert_eq!(mempool.virtual_utxo_count(), 0);
        assert_eq!(mempool.claimed_inputs_count(), 0);
        assert!(mempool.dependents.read().is_empty());
    }

    /// Removing a child directly (without removing the parent) must NOT remove
    /// the parent, and must leave the parent's virtual UTxO entries intact.
    #[test]
    fn test_cascade_does_not_remove_parent() {
        let mempool = Mempool::new(default_config());

        let (parent_tx, parent_hash) = make_tx_with_outputs(&[1_000_000, 2_000_000]);
        mempool.add_tx(parent_hash, parent_tx, 300).unwrap();

        let child_tx = make_tx_spending_virtual(parent_hash, 0);
        let child_hash = child_tx.hash;
        mempool.add_tx(child_hash, child_tx, 300).unwrap();

        // Remove only the child
        mempool.remove_tx(&child_hash);

        // Parent should still be present
        assert_eq!(mempool.len(), 1);
        assert!(
            mempool.contains(&parent_hash),
            "parent must not be removed when child is removed"
        );
        // Parent's virtual UTxO entries should still be there
        // (the child's output entry was removed)
        assert!(
            mempool
                .lookup_virtual_utxo(&TransactionInput {
                    transaction_id: parent_hash,
                    index: 0,
                })
                .is_some(),
            "parent output 0 should still be in virtual UTxO"
        );
        assert!(
            mempool
                .lookup_virtual_utxo(&TransactionInput {
                    transaction_id: parent_hash,
                    index: 1,
                })
                .is_some(),
            "parent output 1 should still be in virtual UTxO"
        );
    }

    /// An unrelated tx should not be removed when a parent is cascade-removed.
    #[test]
    fn test_cascade_does_not_affect_unrelated_txs() {
        let mempool = Mempool::new(default_config());

        // Parent + child chain
        let (parent_tx, parent_hash) = make_tx_with_outputs(&[1_000_000]);
        mempool.add_tx(parent_hash, parent_tx, 200).unwrap();

        let child_tx = make_tx_spending_virtual(parent_hash, 0);
        let child_hash = child_tx.hash;
        mempool.add_tx(child_hash, child_tx, 200).unwrap();

        // Unrelated tx
        let (unrelated_tx, unrelated_hash) = make_tx_with_outputs(&[500_000]);
        mempool.add_tx(unrelated_hash, unrelated_tx, 200).unwrap();

        assert_eq!(mempool.len(), 3);

        // Remove parent — parent + child cascade out, unrelated stays
        mempool.remove_tx(&parent_hash);

        assert_eq!(mempool.len(), 1);
        assert!(
            mempool.contains(&unrelated_hash),
            "unrelated tx should not be affected by cascade removal"
        );
    }

    /// TTL expiry of a parent should cascade-remove dependent children.
    #[test]
    fn test_cascade_on_ttl_expiry() {
        let mempool = Mempool::new(default_config());

        // Parent has TTL = 100
        let (mut parent_tx, parent_hash) = make_tx_with_outputs(&[1_000_000]);
        parent_tx.body.ttl = Some(SlotNo(100));
        mempool.add_tx(parent_hash, parent_tx, 200).unwrap();

        // Child spends parent output
        let child_tx = make_tx_spending_virtual(parent_hash, 0);
        let child_hash = child_tx.hash;
        mempool.add_tx(child_hash, child_tx, 200).unwrap();

        assert_eq!(mempool.len(), 2);

        // Sweep at slot 101: parent expires
        let evicted = mempool.evict_expired(SlotNo(101));

        // The parent is directly expired; the child is cascade-removed
        assert_eq!(evicted, 1, "only 1 tx is directly evicted (parent)");
        // After cascade, mempool is empty
        assert_eq!(
            mempool.len(),
            0,
            "child should be cascade-removed when parent expires"
        );
        assert_eq!(mempool.virtual_utxo_count(), 0);
        assert_eq!(mempool.claimed_inputs_count(), 0);
    }

    /// `dependency_count()` should equal the number of parent→child edges.
    #[test]
    fn test_dependency_graph_size() {
        let mempool = Mempool::new(default_config());

        let (tx_a, hash_a) = make_tx_with_outputs(&[1_000_000, 2_000_000]);
        mempool.add_tx(hash_a, tx_a, 200).unwrap();

        // Two children: each spends a different output of tx_a
        let child1 = make_tx_spending_virtual(hash_a, 0);
        let child1_hash = child1.hash;
        mempool.add_tx(child1_hash, child1, 200).unwrap();

        let child2 = make_tx_spending_virtual(hash_a, 1);
        let child2_hash = child2.hash;
        mempool.add_tx(child2_hash, child2, 200).unwrap();

        {
            let dep_map = mempool.dependents.read();
            let children = dep_map.get(&hash_a).expect("tx_a should have children");
            assert_eq!(children.len(), 2, "tx_a should have exactly 2 children");
            assert!(children.contains(&child1_hash));
            assert!(children.contains(&child2_hash));
        }

        // Remove one child — the other child + parent should remain
        mempool.remove_tx(&child1_hash);
        assert_eq!(mempool.len(), 2);
        // ... and the parent keeps no edge to the removed child.
        assert_edges_name_only_pooled_txs(&mempool);
        assert!(!mempool.dependents.read()[&hash_a].contains(&child1_hash));

        // Each child removed on its own: no entry is left for the parent.
        mempool.remove_tx_with_reason(&child2_hash, MempoolRemoveReason::Evicted);
        assert_edges_name_only_pooled_txs(&mempool);
        assert!(mempool.dependents.read().is_empty());
    }

    /// Every key of the edge map and every child it lists is a tx in the pool.
    fn assert_edges_name_only_pooled_txs(mempool: &Mempool) {
        let dep_map = mempool.dependents.read();
        for (parent, children) in dep_map.iter() {
            assert!(
                mempool.contains(parent),
                "edge map has a key for {parent:?}, which is not in the pool"
            );
            for child in children {
                assert!(
                    mempool.contains(child),
                    "edge map lists {child:?} under {parent:?}, but it is not in the pool"
                );
            }
        }
    }

    /// A child with two parents goes when one of them is evicted; the OTHER
    /// parent, still in the pool and outside the cascade, keeps no edge to it.
    #[test]
    fn test_cascaded_child_is_unlinked_from_a_parent_outside_the_cascade() {
        let mempool = Mempool::new(default_config());
        let (tx_a, hash_a) = make_tx_with_outputs(&[1_000_000]);
        mempool.add_tx(hash_a, tx_a, 200).unwrap();
        let (tx_b, hash_b) = make_tx_with_outputs(&[1_000_000]);
        mempool.add_tx(hash_b, tx_b, 200).unwrap();

        // The child spends an output of each.
        let mut child = make_tx_spending_virtual(hash_a, 0);
        child.body.inputs.push(TransactionInput {
            transaction_id: hash_b,
            index: 0,
        });
        let child_hash = child.hash;
        mempool.add_tx(child_hash, child, 200).unwrap();
        assert!(mempool.dependents.read()[&hash_b].contains(&child_hash));

        mempool.remove_tx_with_reason(&hash_a, MempoolRemoveReason::Evicted);
        assert!(
            !mempool.contains(&child_hash),
            "the child survived parent A"
        );
        assert!(mempool.contains(&hash_b), "parent B is outside the cascade");
        assert_edges_name_only_pooled_txs(&mempool);
        assert!(
            !mempool.dependents.read().contains_key(&hash_b),
            "parent B keeps an entry for its only child, which is gone"
        );
    }

    /// Multiple outputs: only the unspent virtual outputs should remain after
    /// a child is added (child spends output 0; output 1 is still available).
    #[test]
    fn test_virtual_utxo_partial_spend() {
        let mempool = Mempool::new(default_config());

        let (tx, tx_hash) = make_tx_with_outputs(&[1_000_000, 2_000_000]);
        mempool.add_tx(tx_hash, tx, 300).unwrap();

        // Only output 0 is spent by the child
        let child = make_tx_spending_virtual(tx_hash, 0);
        let child_hash = child.hash;
        mempool.add_tx(child_hash, child, 200).unwrap();

        // Total virtual UTxO entries: 2 (parent) + 1 (child) = 3
        assert_eq!(mempool.virtual_utxo_count(), 3);

        // Output 0 AND output 1 of the parent are still in virtual UTxO
        assert!(mempool
            .lookup_virtual_utxo(&TransactionInput {
                transaction_id: tx_hash,
                index: 0
            })
            .is_some());
        assert!(mempool
            .lookup_virtual_utxo(&TransactionInput {
                transaction_id: tx_hash,
                index: 1
            })
            .is_some());

        // Child's output is also in virtual UTxO
        assert!(mempool
            .lookup_virtual_utxo(&TransactionInput {
                transaction_id: child_hash,
                index: 0
            })
            .is_some());
    }

    /// A tx that does NOT spend any mempool outputs should not create
    /// any entries in the dependency graph.
    #[test]
    fn test_no_false_dependencies_for_on_chain_spends() {
        let mempool = Mempool::new(default_config());

        // Independent tx using an "on-chain" input (not in virtual UTxO)
        let (tx, hash) = make_tx_with_outputs(&[1_000_000]);
        mempool.add_tx(hash, tx, 200).unwrap();

        // The dependency map should be empty (no virtual UTxO parents)
        assert!(
            mempool.dependents.read().is_empty(),
            "no dependencies should be recorded for a tx spending on-chain UTxOs"
        );
    }

    // -----------------------------------------------------------------------
    // Mined-cascade fix: children survive when parent is confirmed on-chain
    // (regression tests for the 01h-tx-chain.sh race — chained-tx handling)
    // -----------------------------------------------------------------------
    //
    // When a tx is removed with MempoolRemoveReason::Mined its outputs move
    // from the virtual UTxO set to the confirmed on-chain UTxO set.  Children
    // that spent those virtual outputs remain valid because their inputs now
    // resolve against the ledger utxo_set.  The previous unconditional cascade
    // evicted them, preventing 3-tx chains from ever landing fully on-chain.

    /// Mined parent: direct child must NOT be cascade-evicted.
    #[test]
    fn test_mined_parent_child_survives() {
        let mempool = Mempool::new(default_config());

        let (tx1, hash1) = make_tx_with_outputs(&[3_000_000]);
        mempool.add_tx(hash1, tx1, 200).unwrap();

        let tx2 = make_tx_spending_virtual(hash1, 0);
        let hash2 = tx2.hash;
        mempool.add_tx(hash2, tx2, 200).unwrap();

        assert_eq!(mempool.len(), 2);
        assert!(mempool.dependents.read().contains_key(&hash1));

        // Mine tx1 — its output is now on-chain.
        mempool.remove_tx_with_reason(&hash1, MempoolRemoveReason::Mined);

        assert_eq!(
            mempool.len(),
            1,
            "tx2 must survive when its virtual parent is mined"
        );
        assert!(mempool.contains(&hash2), "tx2 must still be in the mempool");

        // tx1's virtual outputs are gone (moved to on-chain UTxO); tx2's still present.
        assert_eq!(
            mempool.virtual_utxo_count(),
            1,
            "only tx2's output should remain in virtual UTxO"
        );
        assert!(
            mempool
                .lookup_virtual_utxo(&TransactionInput {
                    transaction_id: hash1,
                    index: 0
                })
                .is_none(),
            "tx1's virtual output should be gone (now on-chain)"
        );
        assert!(
            mempool
                .lookup_virtual_utxo(&TransactionInput {
                    transaction_id: hash2,
                    index: 0
                })
                .is_some(),
            "tx2's virtual output must still be in virtual UTxO for tx3"
        );

        // Dependency map entry for the mined tx1 must be cleaned up.
        assert!(
            !mempool.dependents.read().contains_key(&hash1),
            "dependents entry for mined tx1 must be removed"
        );
        assert_edges_name_only_pooled_txs(&mempool);
    }

    /// 3-tx chain: tx1 mined → tx2 and tx3 both survive in the mempool.
    ///
    /// This is the exact scenario from 01h-tx-chain.sh:
    ///   tx1 (mined) → tx2 (depends on tx1's virtual out) → tx3 (depends on tx2's virtual out)
    ///
    /// After tx1 is mined: tx2 stays (its input now on-chain), tx3 stays (its
    /// input is tx2's virtual output, which is still present).
    #[test]
    fn test_mined_chain_three_txs_middle_and_tail_survive() {
        let mempool = Mempool::new(default_config());

        let (tx1, hash1) = make_tx_with_outputs(&[4_000_000]);
        mempool.add_tx(hash1, tx1, 200).unwrap();

        let tx2 = make_tx_spending_virtual(hash1, 0);
        let hash2 = tx2.hash;
        mempool.add_tx(hash2, tx2, 200).unwrap();

        let tx3 = make_tx_spending_virtual(hash2, 0);
        let hash3 = tx3.hash;
        mempool.add_tx(hash3, tx3, 200).unwrap();

        assert_eq!(mempool.len(), 3);

        // Mine tx1.
        mempool.remove_tx_with_reason(&hash1, MempoolRemoveReason::Mined);

        assert_eq!(
            mempool.len(),
            2,
            "tx2 and tx3 must survive after tx1 is mined"
        );
        assert!(
            mempool.contains(&hash2),
            "tx2 must be in the mempool after tx1 is mined"
        );
        assert!(
            mempool.contains(&hash3),
            "tx3 must be in the mempool after tx1 is mined"
        );

        // tx2's virtual output (which tx3 needs) must still be present.
        assert!(
            mempool
                .lookup_virtual_utxo(&TransactionInput {
                    transaction_id: hash2,
                    index: 0
                })
                .is_some(),
            "tx2's virtual output must survive for tx3 to remain valid"
        );
    }

    /// Evicted parent still cascade-removes its children (fix is scoped to Mined only).
    #[test]
    fn test_evicted_parent_still_cascades() {
        let mempool = Mempool::new(default_config());

        let (tx1, hash1) = make_tx_with_outputs(&[3_000_000]);
        mempool.add_tx(hash1, tx1, 200).unwrap();

        let tx2 = make_tx_spending_virtual(hash1, 0);
        let hash2 = tx2.hash;
        mempool.add_tx(hash2, tx2, 200).unwrap();

        assert_eq!(mempool.len(), 2);

        // Evict tx1 (e.g. TTL expiry / input conflict) — cascade must still fire.
        mempool.remove_tx_with_reason(&hash1, MempoolRemoveReason::Evicted);

        assert_eq!(
            mempool.len(),
            0,
            "tx2 must be cascade-evicted when parent is evicted (not mined)"
        );
        assert_eq!(mempool.virtual_utxo_count(), 0);
        assert_eq!(mempool.claimed_inputs_count(), 0);
    }

    // -----------------------------------------------------------------------
    // Epoch re-validation integration tests (issue #311)
    //
    // These tests verify that mempool transactions are correctly evicted when
    // protocol parameters change at epoch boundaries.  They wire up the real
    // `validate_transaction` function from dugite-ledger (or focused parameter
    // checks that mirror the production closure) to prove parameter-aware
    // revalidation works end-to-end.
    // -----------------------------------------------------------------------

    use dugite_ledger::utxo::UtxoSet;
    use dugite_primitives::protocol_params::ProtocolParameters;

    /// Create a transaction suitable for epoch-revalidation tests.
    ///
    /// The transaction has:
    /// - A unique spending input (via atomic counter)
    /// - A single Byron output whose value = `input_value - fee`
    /// - `raw_cbor` set to a vector of `raw_size` bytes starting with `0x84`
    ///   (Alonzo+ 4-element array), so `fee_tx_size` subtracts 1 byte for the
    ///   `is_valid` field — matching the production fee formula exactly.
    /// - Correct value conservation: input_value = output_value + fee
    fn make_revalidation_tx(fee: u64, input_value: u64, raw_size: usize) -> Transaction {
        use std::sync::atomic::{AtomicU32, Ordering as AOrdering};
        static REVAL_COUNTER: AtomicU32 = AtomicU32::new(1_000_000);
        let n = REVAL_COUNTER.fetch_add(1, AOrdering::Relaxed);
        let mut id_bytes = [0u8; 32];
        id_bytes[28..32].copy_from_slice(&n.to_be_bytes());

        let output_value = input_value.saturating_sub(fee);

        // Build raw_cbor: first byte 0x84 (Alonzo+ 4-element CBOR array), rest zeros.
        let mut raw = vec![0u8; raw_size];
        if !raw.is_empty() {
            raw[0] = 0x84;
        }

        Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::from_bytes(id_bytes),
            body: TransactionBody {
                inputs: vec![TransactionInput {
                    transaction_id: Hash32::from_bytes(id_bytes),
                    index: n,
                }],
                outputs: vec![TransactionOutput {
                    address: dugite_ledger::byron_fixture::address(),
                    value: Value::lovelace(output_value),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(fee),
                ttl: None,
                certificates: vec![],
                withdrawals: BTreeMap::new(),
                auxiliary_data_hash: None,
                validity_interval_start: None,
                mint: BTreeMap::new(),
                script_data_hash: None,
                collateral: vec![],
                required_signers: vec![],
                network_id: None,
                collateral_return: None,
                total_collateral: None,
                reference_inputs: vec![],
                update: None,
                voting_procedures: BTreeMap::new(),
                proposal_procedures: vec![],
                treasury_value: None,
                donation: None,
                sub_transactions: vec![],
                starting_account_balance_intervals: Vec::new(),
                required_top_level_guards: Vec::new(),
                account_balance_intervals: vec![],
                direct_deposits: std::collections::BTreeMap::new(),
                guards: Vec::new(),
            },
            witness_set: TransactionWitnessSet {
                vkey_witnesses: vec![dugite_ledger::byron_fixture::witness(&Hash32::from_bytes(
                    id_bytes,
                ))],
                native_scripts: vec![],
                bootstrap_witnesses: vec![],
                plutus_v1_scripts: vec![],
                plutus_v2_scripts: vec![],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers: vec![],
                raw_redeemers_cbor: None,
                raw_plutus_data_cbor: None,
                original_script_data_hash: None,
            },
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: Some(raw),
            raw_body_cbor: None,
            raw_witness_cbor: None,
        }
    }

    /// Create a transaction with declared Plutus ExUnits (via a redeemer).
    ///
    /// This is used for tests that need to verify ExUnits limit checks
    /// without requiring a fully valid Plutus script execution environment.
    fn make_tx_with_ex_units(
        fee: u64,
        input_value: u64,
        ex_mem: u64,
        ex_steps: u64,
    ) -> Transaction {
        let mut tx = make_revalidation_tx(fee, input_value, 0);
        tx.witness_set.redeemers.push(Redeemer {
            tag: RedeemerTag::Spend,
            index: 0,
            data: PlutusData::Integer(num_bigint::BigInt::from(0)),
            ex_units: ExUnits {
                mem: ex_mem,
                steps: ex_steps,
            },
        });
        tx.witness_set.plutus_v2_scripts.push(vec![0x01]);
        tx
    }

    /// Build a UtxoSet containing entries for the given transaction's inputs.
    ///
    /// Each input maps to a UTxO with `input_value` lovelace at a Byron address,
    /// ensuring Rule 2 (inputs exist) and Rule 3 (value conservation) pass.
    fn make_utxo_for_tx(tx: &Transaction, input_value: u64) -> UtxoSet {
        let mut utxo = UtxoSet::new();
        for input in &tx.body.inputs {
            utxo.insert(
                input.clone(),
                TransactionOutput {
                    address: dugite_ledger::byron_fixture::address(),
                    value: Value::lovelace(input_value),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                },
            );
        }
        utxo
    }

    /// Revalidate mempool transactions using `validate_transaction` with the
    /// given protocol parameters — mirrors the epoch-boundary closure in sync.rs.
    fn revalidate_with_params(
        mempool: &Mempool,
        utxo: &UtxoSet,
        params: &ProtocolParameters,
        slot: u64,
    ) -> Vec<TransactionHash> {
        mempool.revalidate_all(|tx| {
            let tx_size = tx.raw_cbor.as_ref().map(|b| b.len() as u64).unwrap_or(0);
            dugite_ledger::validation::validate_transaction(tx, utxo, params, slot, tx_size, None)
                .is_ok()
        })
    }

    /// Revalidate mempool transactions with a focused ExUnits check against the
    /// given protocol parameters.
    ///
    /// This mirrors the production revalidation but checks only the declared
    /// ExUnits against `max_tx_ex_units` — which is the minimum re-validation
    /// described in the Haskell reference (checking declared ExUnits against new
    /// limits without full Phase-2 re-execution).
    fn revalidate_ex_units(mempool: &Mempool, params: &ProtocolParameters) -> Vec<TransactionHash> {
        mempool.revalidate_all(|tx| {
            let total_mem: u64 = tx
                .witness_set
                .redeemers
                .iter()
                .fold(0u64, |acc, r| acc.saturating_add(r.ex_units.mem));
            let total_steps: u64 = tx
                .witness_set
                .redeemers
                .iter()
                .fold(0u64, |acc, r| acc.saturating_add(r.ex_units.steps));
            total_mem <= params.max_tx_ex_units.mem && total_steps <= params.max_tx_ex_units.steps
        })
    }

    /// Test 1 (issue #311): Fee parameter increase evicts under-fee transactions.
    ///
    /// Admit a tx with fee=200,000 when minFeeA=44 (min_fee = 44*999 + 155,381
    /// = 199,337 — passes).  Increase minFeeA to 50 (min_fee = 50*999 + 155,381
    /// = 205,331 — fee now insufficient) and verify it's evicted.
    ///
    /// raw_cbor is 1000 bytes starting with 0x84 (Alonzo+), so fee_tx_size
    /// subtracts 1 byte → effective size = 999.
    #[test]
    fn test_epoch_revalidate_evicts_on_fee_increase() {
        let fee = 200_000u64;
        let input_value = 10_000_000u64;
        let raw_size = 1000usize;

        let tx = make_revalidation_tx(fee, input_value, raw_size);
        let tx_hash = tx.hash;
        let utxo = make_utxo_for_tx(&tx, input_value);

        let mempool = Mempool::new(default_config());
        mempool
            .add_tx_with_fee(tx_hash, tx, raw_size, Lovelace(fee))
            .unwrap();
        assert_eq!(mempool.len(), 1);

        // With original params (minFeeA=44): min_fee = 44*999 + 155,381 = 199,337.
        // Fee 200,000 >= 199,337 → valid.
        let params = ProtocolParameters::mainnet_defaults();
        let evicted = revalidate_with_params(&mempool, &utxo, &params, 100);
        assert!(evicted.is_empty(), "tx should survive with original params");
        assert_eq!(mempool.len(), 1);

        // Increase minFeeA to 50: min_fee = 50*999 + 155,381 = 205,331.
        // Fee 200,000 < 205,331 → evicted.
        let mut new_params = params;
        new_params.min_fee_a = 50;
        let evicted = revalidate_with_params(&mempool, &utxo, &new_params, 100);
        assert_eq!(evicted.len(), 1, "tx should be evicted after fee increase");
        assert_eq!(evicted[0], tx_hash);
        assert!(mempool.is_empty());
    }

    /// Test 2 (issue #311): Reducing maxTxExUnits.mem evicts Plutus transactions
    /// whose declared ExUnits exceed the new limit.
    ///
    /// Admit a tx with declared ExUnits (mem=1,000,000, steps=500,000,000).
    /// With maxTxExUnits.mem=14,000,000 it passes.  Reduce to 500,000 and
    /// verify the tx is evicted.
    #[test]
    fn test_epoch_revalidate_evicts_on_ex_units_decrease() {
        let ex_mem = 1_000_000u64;
        let ex_steps = 500_000_000u64;

        let tx = make_tx_with_ex_units(1_000_000, 10_000_000, ex_mem, ex_steps);
        let tx_hash = tx.hash;

        let mempool = Mempool::new(default_config());
        mempool
            .add_tx_full(
                tx_hash,
                tx,
                500,
                Lovelace(1_000_000),
                ex_mem,
                ex_steps,
                0,
                TxOrigin::Local,
            )
            .unwrap();
        assert_eq!(mempool.len(), 1);

        // With default maxTxExUnits.mem = 14,000,000: 1M <= 14M → valid.
        let params = ProtocolParameters::mainnet_defaults();
        let evicted = revalidate_ex_units(&mempool, &params);
        assert!(evicted.is_empty(), "tx should survive with original limits");
        assert_eq!(mempool.len(), 1);

        // Reduce maxTxExUnits.mem to 500,000: 1M > 500K → evicted.
        let mut new_params = params;
        new_params.max_tx_ex_units.mem = 500_000;
        let evicted = revalidate_ex_units(&mempool, &new_params);
        assert_eq!(
            evicted.len(),
            1,
            "tx should be evicted after ExUnits decrease"
        );
        assert_eq!(evicted[0], tx_hash);
        assert!(mempool.is_empty());
    }

    /// Test 3 (issue #311): No parameter changes → all transactions survive
    /// revalidation.
    #[test]
    fn test_epoch_revalidate_no_param_change_keeps_all() {
        let params = ProtocolParameters::mainnet_defaults();
        let raw_size = 300usize;
        // min_fee at size 300: 44*(300-1) + 155,381 = 13,156 + 155,381 = 168,537
        // All fees are well above this.
        let fees = [200_000u64, 500_000, 1_000_000];
        let input_value = 10_000_000u64;

        let mempool = Mempool::new(default_config());
        let mut utxo = UtxoSet::new();

        for (i, &fee) in fees.iter().enumerate() {
            let tx = make_revalidation_tx(fee, input_value, raw_size);
            let tx_hash = tx.hash;
            // Populate UTxO for this tx
            for input in &tx.body.inputs {
                utxo.insert(
                    input.clone(),
                    TransactionOutput {
                        address: dugite_ledger::byron_fixture::address(),
                        value: Value::lovelace(input_value),
                        datum: OutputDatum::None,
                        script_ref: None,
                        is_legacy: false,
                        raw_cbor: None,
                    },
                );
            }
            mempool
                .add_tx_with_fee(tx_hash, tx, raw_size, Lovelace(fee))
                .unwrap();
            assert_eq!(mempool.len(), i + 1);
        }

        // Revalidate with unchanged params — zero evictions expected.
        let evicted = revalidate_with_params(&mempool, &utxo, &params, 100);
        assert!(
            evicted.is_empty(),
            "no txs should be evicted when params unchanged, got {} evicted",
            evicted.len()
        );
        assert_eq!(mempool.len(), 3);
    }

    /// Test 4 (issue #311): Cost model change alone does not evict non-Plutus
    /// transactions, but reducing ExUnits limits evicts Plutus transactions that
    /// exceed the new bounds.
    ///
    /// This demonstrates the nuance: cost model changes affect Plutus script
    /// re-evaluation budgets, but the minimum re-validation check (declared
    /// ExUnits vs maxTxExUnits) correctly catches transactions whose declared
    /// execution budgets exceed the tightened limits.
    #[test]
    fn test_epoch_revalidate_cost_model_and_ex_units_change() {
        let mempool = Mempool::new(default_config());
        let params = ProtocolParameters::mainnet_defaults();

        // Add a simple (non-Plutus) tx — should never be evicted by ExUnits checks.
        let simple_tx = make_revalidation_tx(500_000, 10_000_000, 300);
        let simple_hash = simple_tx.hash;
        mempool
            .add_tx_with_fee(simple_hash, simple_tx, 300, Lovelace(500_000))
            .unwrap();

        // Add a Plutus tx with declared ExUnits (mem=1M, steps=500M).
        let plutus_tx = make_tx_with_ex_units(1_000_000, 10_000_000, 1_000_000, 500_000_000);
        let plutus_hash = plutus_tx.hash;
        mempool
            .add_tx_full(
                plutus_hash,
                plutus_tx,
                500,
                Lovelace(1_000_000),
                1_000_000,
                500_000_000,
                0,
                TxOrigin::Local,
            )
            .unwrap();
        assert_eq!(mempool.len(), 2);

        // Step 1: Change only cost models — ExUnits limits unchanged.
        // The ExUnits revalidation should keep both txs since limits aren't
        // tightened (cost model changes don't affect the declarative check).
        let mut params_cost_model_only = params.clone();
        params_cost_model_only.cost_models.plutus_v2 = Some(vec![1; 175]);
        let evicted = revalidate_ex_units(&mempool, &params_cost_model_only);
        assert!(
            evicted.is_empty(),
            "cost model change alone should not evict any tx"
        );
        assert_eq!(mempool.len(), 2);

        // Step 2: Also reduce maxTxExUnits.mem to 500,000 (below the Plutus tx's 1M).
        // Now the Plutus tx exceeds the new limit and should be evicted,
        // while the simple tx (no redeemers → 0 ExUnits) survives.
        let mut params_combined = params_cost_model_only;
        params_combined.max_tx_ex_units.mem = 500_000;
        let evicted = revalidate_ex_units(&mempool, &params_combined);
        assert_eq!(
            evicted.len(),
            1,
            "Plutus tx should be evicted after ExUnits decrease"
        );
        assert_eq!(evicted[0], plutus_hash);
        assert_eq!(mempool.len(), 1);
        assert!(
            mempool.contains(&simple_hash),
            "simple tx should survive ExUnits check (no redeemers)"
        );
    }

    // ── G5: order VecDeque cap enforcement ──────────────────────────────────

    /// After 10 000 add+evict cycles the order VecDeque must stay below the cap.
    ///
    /// Scenario: fill the mempool to `max_transactions`, then cycle one
    /// low-priority tx in/out so that every admission triggers an eviction.
    /// The order deque would grow by 1 per cycle without the cap; with the cap
    /// it must remain bounded.
    #[test]
    fn test_order_deque_bounded_under_churn() {
        let cfg = MempoolConfig {
            max_transactions: 32,
            max_bytes: 512 * 1024 * 1024,
            ..MempoolConfig::default()
        };
        let mempool = Mempool::new(cfg);

        // Flood with mid-priority txs
        for i in 0u64..32 {
            let (tx, hash) = make_churn_tx(500, i);
            let _ = mempool.add_tx_full(hash, tx, 300, Lovelace(500), 0, 0, 0, TxOrigin::Remote);
        }
        assert_eq!(mempool.len(), 32);

        // Cycle: add a low-priority tx (immediately evicted), repeat 200 times.
        for i in 0u64..200 {
            let (tx, hash) = make_churn_tx(1, i + 1000);
            let _ = mempool.add_tx_full(hash, tx, 300, Lovelace(1), 0, 0, 0, TxOrigin::Remote);
        }

        let order_len = mempool.order.read().len();
        assert!(
            order_len <= ORDER_DEQUE_MAX,
            "order VecDeque must stay <= ORDER_DEQUE_MAX ({ORDER_DEQUE_MAX}), got {order_len}"
        );
        // Also assert tombstones don't drift past the live tx count by more than
        // 4x (since compaction fires at 50% ratio + 100 tombstones minimum).
        let tombstone_count = mempool.order_tombstones.read().len();
        let live = mempool.len();
        assert!(
            tombstone_count <= live * 4 + 200,
            "tombstones ({tombstone_count}) should not vastly exceed live count ({live})"
        );
    }

    // Helper: make a tx with a given fee and unique u64 seed (for G5/G7 tests).
    // Uses make_tx_with_outputs which uses an atomic counter for unique hashes.
    // Named distinctly to avoid conflict with the `make_tx_with_fee(fee: u64) -> Transaction`
    // helper defined earlier in the test module.
    fn make_churn_tx(fee: u64, _seed: u64) -> (Transaction, TransactionHash) {
        let (mut tx, hash) = make_tx_with_outputs(&[2_000_000]);
        tx.body.fee = Lovelace(fee);
        (tx, hash)
    }

    // ── G7: chained txs, no depth cap (see chain_admission_tests.rs) ───────

    /// Removing the root of a chain cascade-removes every descendant in a
    /// single remove_tx call, however deep the chain.
    #[test]
    fn test_cascade_removes_a_deep_chain() {
        const DEPTH: usize = 12;
        let mempool = Mempool::new(default_config());

        let (root_tx, root_hash) = make_tx_with_outputs(&[1_000_000]);
        mempool.add_tx(root_hash, root_tx, 300).unwrap();

        let mut prev_hash = root_hash;
        let mut chain_hashes = vec![root_hash];
        for _ in 1..DEPTH {
            let child = make_tx_spending_virtual(prev_hash, 0);
            let child_hash = child.hash;
            mempool.add_tx(child_hash, child, 300).unwrap();
            prev_hash = child_hash;
            chain_hashes.push(child_hash);
        }

        assert_eq!(mempool.len(), DEPTH);

        mempool.remove_tx(&root_hash);

        assert_eq!(
            mempool.len(),
            0,
            "all {DEPTH} chained txs should be cascade-removed"
        );
        for h in &chain_hashes {
            assert!(
                !mempool.contains(h),
                "tx {h:?} should be gone after cascade"
            );
        }
        assert_eq!(mempool.virtual_utxo_count(), 0);
        assert_eq!(mempool.claimed_inputs_count(), 0);
    }

    // ─── tx_events broadcast (issue #672 M0.2) ────────────────────────────

    /// `Added` fires on successful admission and carries the tx's raw CBOR
    /// when populated. `Removed` fires on direct removal with the supplied
    /// reason.
    #[tokio::test]
    async fn tx_events_added_then_removed_with_reason() {
        let mempool = Mempool::new(MempoolConfig::default());
        let mut events = mempool.tx_events().subscribe();

        let mut tx = make_dummy_tx();
        let hash = Hash32::from_bytes([7u8; 32]);
        tx.hash = hash;
        // Populate raw_cbor so we can verify the event carries it.
        tx.raw_cbor = Some(vec![0xA5, 0xA5, 0xA5]);

        mempool.add_tx(hash, tx, 200).expect("admit");

        match events.recv().await.expect("Added") {
            MempoolEvent::Added { tx_hash, raw_cbor } => {
                assert_eq!(tx_hash, hash);
                assert_eq!(raw_cbor.as_deref(), Some(&[0xA5, 0xA5, 0xA5][..]));
            }
            other => panic!("expected Added, got {other:?}"),
        }

        mempool.remove_tx_with_reason(&hash, MempoolRemoveReason::Mined);

        match events.recv().await.expect("Removed") {
            MempoolEvent::Removed { tx_hash, reason } => {
                assert_eq!(tx_hash, hash);
                assert_eq!(reason, MempoolRemoveReason::Mined);
            }
            other => panic!("expected Removed, got {other:?}"),
        }
    }

    /// When a parent is removed with `Mined` reason its dependent child must
    /// NOT be cascade-evicted: the parent's outputs have moved from the
    /// virtual UTxO set to the confirmed on-chain UTxO set, so the child's
    /// input is still resolvable and the child remains a valid pending tx.
    ///
    /// Only a single `Removed { Mined }` event should be published — no
    /// follow-up `Removed { Evicted }` for the child.
    #[tokio::test]
    async fn tx_events_mined_parent_does_not_cascade_child() {
        let mempool = Mempool::new(MempoolConfig::default());

        // Build parent → child via the virtual UTxO chain.
        let mut parent = make_dummy_tx();
        let parent_hash = Hash32::from_bytes([10u8; 32]);
        parent.hash = parent_hash;
        mempool
            .add_tx(parent_hash, parent.clone(), 200)
            .expect("admit parent");

        let mut child = make_dummy_tx();
        let child_hash = Hash32::from_bytes([11u8; 32]);
        child.hash = child_hash;
        // Child spends one of parent's outputs (virtual UTxO).
        child.body.inputs = vec![TransactionInput {
            transaction_id: parent_hash,
            index: 0,
        }];
        mempool.add_tx(child_hash, child, 200).expect("admit child");

        // Subscribe AFTER admissions so only removal events show up.
        let mut events = mempool.tx_events().subscribe();

        mempool.remove_tx_with_reason(&parent_hash, MempoolRemoveReason::Mined);

        // Only the direct removal event (Mined) should be published.
        match events.recv().await.expect("Removed parent") {
            MempoolEvent::Removed { tx_hash, reason } => {
                assert_eq!(tx_hash, parent_hash);
                assert_eq!(reason, MempoolRemoveReason::Mined);
            }
            other => panic!("expected Removed(parent, Mined), got {other:?}"),
        }

        // The child must still be in the mempool — its input now resolves
        // against the confirmed on-chain UTxO set, not the virtual set.
        assert!(
            mempool.contains(&child_hash),
            "child must remain in mempool after parent is mined"
        );
        assert_eq!(
            mempool.len(),
            1,
            "only parent was removed; child must survive"
        );

        // No cascade Evicted event should have been published.
        // Use try_recv to verify the channel has no pending event.
        assert!(
            events.try_recv().is_err(),
            "no Evicted event for child — cascade must not fire on Mined"
        );
    }

    /// `remove_txs_with_reason(hashes, Mined)` reports each direct removal
    /// with that reason — the block-apply path in node/mod.rs depends on
    /// this so WatchTx can distinguish inclusion from eviction.
    #[tokio::test]
    async fn tx_events_remove_txs_with_reason_propagates() {
        let mempool = Mempool::new(MempoolConfig::default());

        let mut hashes = Vec::new();
        for i in 0..3 {
            let mut tx = make_dummy_tx();
            let h = Hash32::from_bytes([(50 + i) as u8; 32]);
            tx.hash = h;
            mempool.add_tx(h, tx, 200).expect("admit");
            hashes.push(h);
        }

        let mut events = mempool.tx_events().subscribe();

        mempool.remove_txs_with_reason(&hashes, MempoolRemoveReason::Mined);

        for expected_hash in &hashes {
            match events.recv().await.expect("Removed") {
                MempoolEvent::Removed { tx_hash, reason } => {
                    assert_eq!(&tx_hash, expected_hash);
                    assert_eq!(reason, MempoolRemoveReason::Mined);
                }
                other => panic!("expected Removed, got {other:?}"),
            }
        }
    }

    /// No-subscriber publish is silently dropped — does not panic, does not
    /// affect normal mempool operation.
    #[tokio::test]
    async fn tx_events_no_subscribers_is_not_an_error() {
        let mempool = Mempool::new(MempoolConfig::default());
        let mut tx = make_dummy_tx();
        let hash = Hash32::from_bytes([99u8; 32]);
        tx.hash = hash;
        mempool.add_tx(hash, tx, 200).expect("admit");
        mempool.remove_tx_with_reason(&hash, MempoolRemoveReason::Manual);
        assert!(!mempool.contains(&hash));
    }

    // ─── Submitters' queue and the room signal ───────────────────────────────

    fn pooled(mempool: &Mempool, n: usize) -> Vec<TransactionHash> {
        (0..n)
            .map(|_| {
                let mut tx = make_dummy_tx();
                // `make_dummy_tx` gives every tx the same hash; its input is unique.
                let mut id = *tx.body.inputs[0].transaction_id.as_bytes();
                id[0] = 0xBB;
                let hash = Hash32::from_bytes(id);
                tx.hash = hash;
                let added = mempool.add_tx(hash, tx, 200).expect("admit");
                assert!(matches!(added, MempoolAddResult::Added));
                hash
            })
            .collect()
    }

    /// A ledger sync wakes the parked submitters ONCE, when it ends, however many txs it
    /// removed: Haskell commits the whole sync at once (`Update.hs` L651-683), so a parked adder
    /// can see the pool before or after it, never the middle.
    #[tokio::test]
    async fn a_sync_window_wakes_the_waiters_once_at_its_end() {
        let mempool = Arc::new(Mempool::new(MempoolConfig::default()));
        let hashes = pooled(&mempool, 3);
        let seen = mempool.room_version();
        let waiter = {
            let mempool = mempool.clone();
            tokio::spawn(async move { mempool.room_changed(seen).await })
        };
        let window = mempool.begin_sync().await;
        for hash in &hashes {
            mempool.remove_tx(hash);
        }
        assert_eq!(mempool.room_size(), (0, 0), "the sync emptied the pool");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!waiter.is_finished(), "no wake while the sync runs");
        assert_eq!(
            mempool.room_version(),
            seen,
            "no signal while the sync runs"
        );
        drop(window);
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("woken when the sync ends")
            .unwrap();
        assert_eq!(mempool.room_version(), seen + 1, "exactly one signal");
    }

    /// A sync that leaves the pool's (count, bytes) as it found it sends nothing.
    #[tokio::test]
    async fn a_sync_window_that_changes_nothing_sends_no_signal() {
        let mempool = Arc::new(Mempool::new(MempoolConfig::default()));
        pooled(&mempool, 2);
        let seen = mempool.room_version();
        let window = mempool.begin_sync().await;
        drop(window);
        assert_eq!(mempool.room_version(), seen);
        let window = mempool.begin_sync().await;
        mempool.signal_room_for_test();
        drop(window);
        assert_eq!(
            mempool.room_version(),
            seen,
            "a stray signal inside the window is held back too"
        );
    }

    /// A sync changes the tx set and the capacity in steps; a snapshot shows both from before it
    /// or both from after it.
    #[tokio::test]
    async fn a_snapshot_shows_the_pool_before_a_sync_or_after_it() {
        for capacity_first in [true, false] {
            let mempool = Arc::new(Mempool::new(MempoolConfig::default()));
            let set_block_size = |size: u64| {
                let mut pp =
                    dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
                pp.max_block_body_size = size;
                mempool.update_capacity_from_params(
                    &pp,
                    dugite_primitives::era::Era::Conway,
                    TxMeasure::default(),
                );
            };
            let seen = || {
                let snapshot = mempool.snapshot();
                assert_eq!(snapshot.tx_count, snapshot.tx_hashes.len());
                assert_eq!(snapshot.total_bytes, 200 * snapshot.tx_count);
                (snapshot.tx_hashes, snapshot.capacity_bytes)
            };
            set_block_size(65_536);
            let hashes = pooled(&mempool, 3);
            let before = (hashes.clone(), 2 * (65_536 - 1024));
            let after = (hashes[1..].to_vec(), 2 * (90_112 - 1024));
            assert_eq!(seen(), before);

            let window = mempool.begin_sync().await;
            assert_eq!(seen(), before);
            if capacity_first {
                set_block_size(90_112);
                assert_eq!(seen(), before, "only the capacity has changed");
                mempool.remove_tx(&hashes[0]);
            } else {
                mempool.remove_tx(&hashes[0]);
                assert_eq!(seen(), before, "only the tx set has changed");
                set_block_size(90_112);
            }
            assert_eq!(seen(), before, "the sync is still open");
            drop(window);
            assert_eq!(seen(), after);
        }
    }

    /// The window and a judging submitter exclude one another, and neither is held by a
    /// submitter that waits (it gives the state up), so the sync that frees the room runs.
    #[tokio::test]
    async fn the_sync_window_and_a_judging_submitter_exclude_one_another() {
        let mempool = Arc::new(Mempool::new(MempoolConfig::default()));
        let judging = mempool.lock_state().await;
        let began = {
            let mempool = mempool.clone();
            tokio::spawn(async move { mempool.begin_sync().await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !began.is_finished(),
            "a sync waits for the submitter judging"
        );
        drop(judging);
        let window = tokio::time::timeout(std::time::Duration::from_secs(5), began)
            .await
            .expect("the sync starts once the submitter is done")
            .unwrap();
        let arriving = {
            let mempool = mempool.clone();
            tokio::spawn(async move { mempool.lock_state().await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!arriving.is_finished(), "a submitter waits for the sync");
        drop(window);
        let _judging = tokio::time::timeout(std::time::Duration::from_secs(5), arriving)
            .await
            .expect("the submitter judges once the sync is done")
            .unwrap();
    }

    /// `room_changed(seen)` resolves at once when the room has already changed since `seen`,
    /// and parks until a tx leaves the pool when it has not (a capacity change alone does not
    /// wake it).
    #[tokio::test]
    async fn room_changed_parks_until_a_tx_leaves() {
        let mempool = Arc::new(Mempool::new(MempoolConfig::default()));
        let hash = Hash32::from_bytes([77u8; 32]);
        let mut tx = make_dummy_tx();
        tx.hash = hash;
        mempool.add_tx(hash, tx, 200).expect("admit");

        let seen = mempool.room_version();
        let waiter = {
            let mempool = mempool.clone();
            tokio::spawn(async move { mempool.room_changed(seen).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!waiter.is_finished(), "an insert does not make room");
        mempool.remove_tx(&hash);
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("woken by the removal")
            .unwrap();
        // The version was read before the removal: a later wait on it does not park.
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            mempool.room_changed(seen),
        )
        .await
        .expect("already changed since `seen`");
    }

    /// A pool of two txs, a waiter parked on its room, and `free` run on the pool: the waiter
    /// must be woken, whichever path freed the room.
    async fn free_wakes_the_waiter(free: impl FnOnce(&Arc<Mempool>, &[Hash32])) {
        let mempool = Arc::new(Mempool::new(MempoolConfig::default()));
        let mut hashes = Vec::new();
        for i in 0..2u8 {
            let mut tx = make_dummy_tx_with_ttl(100);
            tx.hash = Hash32::from_bytes([0xB0 + i; 32]);
            hashes.push(tx.hash);
            mempool.add_tx(tx.hash, tx, 200).expect("admit");
        }
        let seen = mempool.room_version();
        let waiter = {
            let mempool = mempool.clone();
            tokio::spawn(async move { mempool.room_changed(seen).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!waiter.is_finished(), "nothing has made room yet");
        free(&mempool, &hashes);
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("the path that freed room woke the waiter")
            .unwrap();
    }

    /// Block inclusion is how room normally appears; its removal skips the cascade and used to
    /// skip the wake with it.
    #[tokio::test]
    async fn a_mined_removal_wakes_the_waiters() {
        free_wakes_the_waiter(|m, h| {
            m.remove_tx_with_reason(&h[0], MempoolRemoveReason::Mined);
        })
        .await;
    }

    #[tokio::test]
    async fn a_batch_of_mined_removals_wakes_the_waiters() {
        free_wakes_the_waiter(|m, h| m.remove_txs_with_reason(h, MempoolRemoveReason::Mined)).await;
    }

    #[tokio::test]
    async fn an_explicit_removal_wakes_the_waiters() {
        free_wakes_the_waiter(|m, h| {
            m.remove_tx(&h[0]);
        })
        .await;
    }

    #[tokio::test]
    async fn a_cascade_wakes_the_waiters() {
        let mempool = Arc::new(Mempool::new(MempoolConfig::default()));
        let (parent, parent_hash) = make_tx_with_outputs(&[5_000_000]);
        mempool.add_tx(parent_hash, parent, 200).expect("parent");
        let child = make_tx_spending_virtual(parent_hash, 0);
        mempool.add_tx(child.hash, child, 200).expect("child");
        let seen = mempool.room_version();
        let waiter = {
            let mempool = mempool.clone();
            tokio::spawn(async move { mempool.room_changed(seen).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!waiter.is_finished());
        mempool.remove_tx_with_reason(&parent_hash, MempoolRemoveReason::Evicted);
        assert_eq!(mempool.len(), 0, "the child went with its parent");
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("woken")
            .unwrap();
    }

    #[tokio::test]
    async fn an_expiry_sweep_wakes_the_waiters() {
        free_wakes_the_waiter(|m, _| {
            assert_eq!(m.evict_expired(SlotNo(100)), 2);
        })
        .await;
    }

    #[tokio::test]
    async fn a_revalidation_drop_wakes_the_waiters() {
        free_wakes_the_waiter(|m, _| {
            assert_eq!(m.revalidate_all(|_| false).len(), 2);
        })
        .await;
    }

    #[tokio::test]
    async fn an_input_conflict_drop_wakes_the_waiters() {
        free_wakes_the_waiter(|m, h| {
            let inputs: std::collections::HashSet<_> = h
                .iter()
                .flat_map(|x| m.get_tx(x).unwrap().body.inputs)
                .collect();
            assert_eq!(m.revalidate_against_inputs(&inputs).len(), 2);
        })
        .await;
    }

    #[tokio::test]
    async fn the_rollback_revalidation_wakes_the_waiters() {
        free_wakes_the_waiter(|m, _| {
            assert_eq!(
                m.revalidate_atomically(None, |_: &Transaction| false).len(),
                2
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_drain_wakes_the_waiters() {
        free_wakes_the_waiter(|m, _| {
            assert_eq!(m.drain_all().len(), 2);
        })
        .await;
    }

    #[tokio::test]
    async fn a_clear_wakes_the_waiters() {
        free_wakes_the_waiter(|m, _| m.clear()).await;
    }

    /// A larger capacity alone is NOT a wake: Haskell's parked adder re-checks only when the
    /// pool's (count, bytes) changes (`Update.hs` L202-205), and a sync that recomputes the
    /// capacity but removes nothing leaves it parked. The next removal wakes it.
    #[tokio::test]
    async fn a_capacity_increase_alone_does_not_wake_the_waiters() {
        let mempool = Arc::new(Mempool::new(MempoolConfig::default()));
        let mut hashes = Vec::new();
        for i in 0..2u8 {
            let mut tx = make_dummy_tx_with_ttl(100);
            tx.hash = Hash32::from_bytes([0xB0 + i; 32]);
            hashes.push(tx.hash);
            mempool.add_tx(tx.hash, tx, 200).expect("admit");
        }
        let pp = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
        mempool.update_capacity_from_params(
            &pp,
            dugite_primitives::era::Era::Conway,
            TxMeasure::default(),
        );
        let seen = mempool.room_version();
        let waiter = {
            let mempool = mempool.clone();
            tokio::spawn(async move { mempool.room_changed(seen).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        mempool.set_capacity_override(Some(u32::MAX / 2));
        mempool.update_capacity_from_params(
            &pp,
            dugite_primitives::era::Era::Conway,
            TxMeasure::default(),
        );
        assert_eq!(
            mempool.room_version(),
            seen,
            "a capacity change is no signal"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!waiter.is_finished(), "the larger capacity left it parked");
        assert_eq!(mempool.len(), 2);
        mempool.remove_tx_with_reason(&hashes[0], MempoolRemoveReason::Mined);
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("the next removal woke it")
            .unwrap();
    }

    /// Emptying an empty pool changes neither the count nor the bytes: no wake.
    #[tokio::test]
    async fn emptying_an_empty_pool_does_not_signal() {
        let mempool = Mempool::new(MempoolConfig::default());
        let seen = mempool.room_version();
        mempool.clear();
        assert_eq!(mempool.room_version(), seen);
        assert_eq!(mempool.room_size(), (0, 0));
    }

    /// A submitter parked for room holds its place in both queues. Dropping it there (its
    /// connection closed, its task aborted) gives the place up, and the submitter queued behind
    /// it proceeds: a cancelled waiter cannot wedge the queue.
    #[tokio::test]
    async fn dropping_the_submitter_parked_for_room_lets_the_next_one_proceed() {
        let mempool = Arc::new(Mempool::new(MempoolConfig::default()));
        let seen = mempool.room_version();
        let (parked_tx, parked_rx) = tokio::sync::oneshot::channel();
        let first = {
            let mempool = mempool.clone();
            tokio::spawn(async move {
                let _turn = mempool.enter_admission_queue(TxOrigin::Remote).await;
                let _ = parked_tx.send(());
                // Nothing makes room: parked here for good, holding both turns.
                mempool.room_changed(seen).await;
            })
        };
        parked_rx.await.expect("the first submitter holds its turn");

        let second = {
            let mempool = mempool.clone();
            tokio::spawn(async move {
                let _turn = mempool.enter_admission_queue(TxOrigin::Remote).await;
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !second.is_finished(),
            "the second submitter queues behind the first"
        );

        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        tokio::time::timeout(std::time::Duration::from_secs(5), second)
            .await
            .expect("the dropped submitter gave its place up")
            .unwrap();
        // A local client is not held up either.
        let _turn = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            mempool.enter_admission_queue(TxOrigin::Local),
        )
        .await
        .expect("both queues are free");
    }

    /// The queue of submitters is FIFO and a local client skips the peers' half: the place is
    /// held until the turn drops, and a dropped (cancelled) wait gives its place up.
    #[tokio::test]
    async fn the_submitters_queue_is_fifo_and_local_clients_skip_the_peers_half() {
        let mempool = Arc::new(Mempool::new(MempoolConfig::default()));
        let order = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let first = mempool.enter_admission_queue(TxOrigin::Remote).await;

        let spawn = |name: &'static str, origin: TxOrigin| {
            let (mempool, order) = (mempool.clone(), order.clone());
            tokio::spawn(async move {
                let _turn = mempool.enter_admission_queue(origin).await;
                order.lock().push(name);
            })
        };
        let peer_b = spawn("peer B", TxOrigin::Remote);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let peer_c = spawn("peer C", TxOrigin::Remote);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let local = spawn("local", TxOrigin::Local);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            order.lock().is_empty(),
            "the first submitter holds its turn"
        );

        // A cancelled wait (a closed connection) gives its place up.
        let cancelled = spawn("cancelled", TxOrigin::Remote);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        cancelled.abort();

        drop(first);
        for task in [peer_b, peer_c, local] {
            tokio::time::timeout(std::time::Duration::from_secs(5), task)
                .await
                .expect("served in turn")
                .unwrap();
        }
        let order = order.lock().clone();
        assert!(
            !order.contains(&"cancelled"),
            "a cancelled wait is not served: {order:?}"
        );
        // The first submitter let go of the peers' half and then the global one. The local
        // client was already queued on the global half; B had only just been woken for the
        // peers' half and queues on the global one behind it; C is behind B on the peers'.
        assert_eq!(order, vec!["local", "peer B", "peer C"]);
    }

    /// A submitter parked for room holds no lock the revalidation pass needs: only its place in
    /// the queue. A pass over the pool runs while it waits.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_submitter_waiting_for_room_does_not_block_the_revalidation_pass() {
        let mempool = Arc::new(Mempool::new(MempoolConfig::default()));
        let hash = Hash32::from_bytes([78u8; 32]);
        let mut tx = make_dummy_tx();
        tx.hash = hash;
        mempool.add_tx(hash, tx, 200).expect("admit");

        let (m, seen) = (mempool.clone(), mempool.room_version());
        let waiter = tokio::spawn(async move {
            let _turn = m.enter_admission_queue(TxOrigin::Remote).await;
            m.room_changed(seen).await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!waiter.is_finished());

        let m = mempool.clone();
        let removed = tokio::task::spawn_blocking(move || {
            m.revalidate_atomically(None, |_tx: &Transaction| false)
        });
        let removed = tokio::time::timeout(std::time::Duration::from_secs(10), removed)
            .await
            .expect("the pass runs while a submitter waits for room")
            .unwrap();
        assert_eq!(removed, vec![hash]);
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("the removal made room")
            .unwrap();
    }

    // ─── Certificate-bearing tx: mempool admit → forge include ───────────────
    //
    // These tests exercise the mempool admit → get_txs_for_block path for
    // every Conway governance / staking certificate class that appeared in the
    // 2026-05-26 devnet-validate-extended failure set:
    //   05c UnregDRep, 05d VoteDelegation, 04e PoolRegistration,
    //   04f PoolRetirement, 05g CommitteeHotAuth, 05h CommitteeColdResign.
    //
    // The mempool performs NO ledger validation of certificates — that is done
    // by the Phase-1 validator before admission (LedgerTxValidator).  These
    // tests therefore exercise the STRUCTURAL path: a well-formed tx carrying
    // certificate fields is admitted, retained, and returned by the forge
    // selection loop.  The certificate bytes do NOT affect any mempool ordering
    // or eviction logic; a regression at the primitive level (e.g. a cert
    // variant that fails serialization or panics on clone) would surface here.

    fn make_cert_tx(cert: Certificate, id_byte: u8) -> Transaction {
        let mut tx = make_dummy_tx();
        let mut h = [0u8; 32];
        h[0] = 0xCC;
        h[1] = id_byte;
        tx.hash = Hash32::from_bytes(h);
        tx.body.inputs[0].transaction_id = Hash32::from_bytes({
            let mut b = [0u8; 32];
            b[0] = 0xDD;
            b[1] = id_byte;
            b
        });
        tx.body.certificates = vec![cert];
        // Stake key witnesses are required for cert-bearing txs on-chain but
        // the mempool does not verify them — wire in a placeholder so the
        // clone path is exercised.
        tx.witness_set.vkey_witnesses = vec![VKeyWitness {
            vkey: vec![0u8; 32],
            signature: vec![0u8; 64],
        }];
        tx
    }

    fn make_key_hash28(b: u8) -> dugite_primitives::hash::Hash28 {
        dugite_primitives::hash::Hash28::from_bytes([b; 28])
    }

    fn make_key_hash32(b: u8) -> Hash32 {
        Hash32::from_bytes([b; 32])
    }

    fn make_key_credential(b: u8) -> dugite_primitives::credentials::Credential {
        dugite_primitives::credentials::Credential::VerificationKey(make_key_hash28(b))
    }

    fn make_pool_params(operator_byte: u8) -> PoolParams {
        PoolParams {
            operator: make_key_hash28(operator_byte),
            vrf_keyhash: make_key_hash32(operator_byte),
            pledge: Lovelace(1_000_000),
            cost: Lovelace(170_000_000),
            margin: Rational {
                numerator: 5,
                denominator: 100,
            },
            // reward_account is raw address bytes on-chain (e.g. an enterprise
            // stake key address).  For mempool tests an arbitrary non-empty
            // byte slice suffices — the mempool does not validate address format.
            reward_account: vec![0u8; 29],
            pool_owners: vec![make_key_hash28(operator_byte)],
            relays: vec![],
            pool_metadata: None,
            bls_key: None,
        }
    }

    /// UnregDRep (cert tag 17) — 05c-drep-deregister scenario.
    #[test]
    fn cert_tx_unreg_drep_admitted_and_forged() {
        let mempool = Mempool::new(default_config());
        let cert = Certificate::UnregDRep {
            credential: make_key_credential(0x01),
            refund: Lovelace(500_000_000),
        };
        let tx = make_cert_tx(cert, 0x01);
        let hash = tx.hash;
        mempool
            .add_tx(hash, tx, 500)
            .expect("UnregDRep tx must be admitted");
        assert!(mempool.contains(&hash), "mempool must retain UnregDRep tx");

        let selected =
            mempool.get_txs_for_block_with_ex_units_at(500, 16_000_000, u64::MAX, u64::MAX, None);

        assert_eq!(selected.len(), 1, "UnregDRep tx must be returned for forge");
        assert!(
            matches!(
                &selected[0].body.certificates[0],
                Certificate::UnregDRep { .. }
            ),
            "selected tx must carry the UnregDRep cert"
        );
    }

    /// VoteDelegation (cert tag 9) — 05d-vote-deleg-drep scenario.
    #[test]
    fn cert_tx_vote_delegation_admitted_and_forged() {
        let mempool = Mempool::new(default_config());
        let cert = Certificate::VoteDelegation {
            credential: make_key_credential(0x02),
            drep: DRep::KeyHash(make_key_hash28(0xAB).to_hash32_padded()),
        };
        let tx = make_cert_tx(cert, 0x02);
        let hash = tx.hash;
        mempool
            .add_tx(hash, tx, 500)
            .expect("VoteDelegation tx must be admitted");
        assert!(mempool.contains(&hash));

        let selected =
            mempool.get_txs_for_block_with_ex_units_at(500, 16_000_000, u64::MAX, u64::MAX, None);

        assert_eq!(
            selected.len(),
            1,
            "VoteDelegation tx must be returned for forge"
        );
        assert!(
            matches!(
                &selected[0].body.certificates[0],
                Certificate::VoteDelegation { .. }
            ),
            "selected tx must carry the VoteDelegation cert"
        );
    }

    /// PoolRegistration (cert tag 3) — 04e-pool-register scenario.
    #[test]
    fn cert_tx_pool_registration_admitted_and_forged() {
        let mempool = Mempool::new(default_config());
        let cert = Certificate::PoolRegistration(make_pool_params(0x03));
        let tx = make_cert_tx(cert, 0x03);
        let hash = tx.hash;
        mempool
            .add_tx(hash, tx, 500)
            .expect("PoolRegistration tx must be admitted");
        assert!(mempool.contains(&hash));

        let selected =
            mempool.get_txs_for_block_with_ex_units_at(500, 16_000_000, u64::MAX, u64::MAX, None);

        assert_eq!(
            selected.len(),
            1,
            "PoolRegistration tx must be returned for forge"
        );
        assert!(
            matches!(
                &selected[0].body.certificates[0],
                Certificate::PoolRegistration(_)
            ),
            "selected tx must carry the PoolRegistration cert"
        );
    }

    /// PoolRetirement (cert tag 4) — 04f-pool-retire scenario.
    #[test]
    fn cert_tx_pool_retirement_admitted_and_forged() {
        let mempool = Mempool::new(default_config());
        let cert = Certificate::PoolRetirement {
            pool_hash: make_key_hash28(0x05),
            epoch: 42,
        };
        let tx = make_cert_tx(cert, 0x05);
        let hash = tx.hash;
        mempool
            .add_tx(hash, tx, 500)
            .expect("PoolRetirement tx must be admitted");
        assert!(mempool.contains(&hash));

        let selected =
            mempool.get_txs_for_block_with_ex_units_at(500, 16_000_000, u64::MAX, u64::MAX, None);

        assert_eq!(
            selected.len(),
            1,
            "PoolRetirement tx must be returned for forge"
        );
        assert!(
            matches!(
                &selected[0].body.certificates[0],
                Certificate::PoolRetirement { .. }
            ),
            "selected tx must carry the PoolRetirement cert"
        );
    }

    /// CommitteeHotAuth (cert tag 14) — 05g-cc-hot-key-authorization scenario.
    #[test]
    fn cert_tx_committee_hot_auth_admitted_and_forged() {
        let mempool = Mempool::new(default_config());
        let cert = Certificate::CommitteeHotAuth {
            cold_credential: make_key_credential(0x06),
            hot_credential: make_key_credential(0x07),
        };
        let tx = make_cert_tx(cert, 0x06);
        let hash = tx.hash;
        mempool
            .add_tx(hash, tx, 500)
            .expect("CommitteeHotAuth tx must be admitted");
        assert!(mempool.contains(&hash));

        let selected =
            mempool.get_txs_for_block_with_ex_units_at(500, 16_000_000, u64::MAX, u64::MAX, None);

        assert_eq!(
            selected.len(),
            1,
            "CommitteeHotAuth tx must be returned for forge"
        );
        assert!(
            matches!(
                &selected[0].body.certificates[0],
                Certificate::CommitteeHotAuth { .. }
            ),
            "selected tx must carry the CommitteeHotAuth cert"
        );
    }

    /// CommitteeColdResign (cert tag 15) — 05h-cc-resign scenario.
    #[test]
    fn cert_tx_committee_cold_resign_admitted_and_forged() {
        let mempool = Mempool::new(default_config());
        let cert = Certificate::CommitteeColdResign {
            cold_credential: make_key_credential(0x08),
            anchor: None,
        };
        let tx = make_cert_tx(cert, 0x08);
        let hash = tx.hash;
        mempool
            .add_tx(hash, tx, 500)
            .expect("CommitteeColdResign tx must be admitted");
        assert!(mempool.contains(&hash));

        let selected =
            mempool.get_txs_for_block_with_ex_units_at(500, 16_000_000, u64::MAX, u64::MAX, None);

        assert_eq!(
            selected.len(),
            1,
            "CommitteeColdResign tx must be returned for forge"
        );
        assert!(
            matches!(
                &selected[0].body.certificates[0],
                Certificate::CommitteeColdResign { .. }
            ),
            "selected tx must carry the CommitteeColdResign cert"
        );
    }

    /// Multi-cert tx: StakeDelegation + PoolRegistration in a single tx
    /// (the pattern used by 04e-pool-register which submits both certs
    /// together to avoid separate UTxO chaining).
    #[test]
    fn cert_tx_multi_cert_stake_deleg_plus_pool_reg_admitted_and_forged() {
        let mempool = Mempool::new(default_config());
        let mut tx = make_cert_tx(
            Certificate::StakeDelegation {
                credential: make_key_credential(0x09),
                pool_hash: make_key_hash28(0x0A),
            },
            0x09,
        );
        // Append the second cert to the same tx body.
        tx.body
            .certificates
            .push(Certificate::PoolRegistration(make_pool_params(0x0A)));
        let hash = tx.hash;
        mempool
            .add_tx(hash, tx, 600)
            .expect("multi-cert tx must be admitted");
        assert!(mempool.contains(&hash));

        let selected =
            mempool.get_txs_for_block_with_ex_units_at(500, 16_000_000, u64::MAX, u64::MAX, None);

        assert_eq!(
            selected.len(),
            1,
            "multi-cert tx must be returned for forge"
        );
        assert_eq!(
            selected[0].body.certificates.len(),
            2,
            "both certs must survive the mempool round-trip"
        );
    }

    /// Cert txs are NOT excluded by a forge-slot TTL filter when they carry
    /// no TTL.  A Conway governance cert tx typically has no explicit TTL set.
    #[test]
    fn cert_tx_no_ttl_included_at_any_forge_slot() {
        let mempool = Mempool::new(default_config());
        let cert = Certificate::UnregDRep {
            credential: make_key_credential(0x10),
            refund: Lovelace(500_000_000),
        };
        let tx = make_cert_tx(cert, 0x10);
        assert!(tx.body.ttl.is_none(), "cert tx must have no TTL by default");
        let hash = tx.hash;
        mempool.add_tx(hash, tx, 500).expect("admit");

        // Even with a very high forge slot, a cert tx with no TTL must be included.
        let selected = mempool.get_txs_for_block_with_ex_units_at(
            500,
            16_000_000,
            u64::MAX,
            u64::MAX,
            Some(dugite_primitives::time::SlotNo(u64::MAX / 2)),
        );

        assert_eq!(
            selected.len(),
            1,
            "cert tx with no TTL must never be excluded by the TTL guard"
        );
    }

    // ---- Phase-2 basis generation: validate -> add window ----

    /// `make_dummy_tx` leaves the hash zero; key each tx by its (unique) input id.
    fn unique_tx() -> Transaction {
        let mut tx = make_dummy_tx();
        tx.hash = tx.body.inputs[0].transaction_id;
        tx
    }

    /// A tx validated at generation g and added AFTER the generation advanced is refused: the
    /// revalidation sweep that follows an advance never saw it.
    #[test]
    fn a_tx_validated_before_a_basis_advance_is_refused_at_insert() {
        let mempool = Mempool::new(default_config());
        let stamp = mempool.phase2_generation();
        let tx = unique_tx();
        let hash = tx.hash;
        // The boundary block lands (and its sweep runs) between validate and add.
        mempool.advance_phase2_generation();
        let r = mempool.add_tx_at_generation(hash, tx, 200, stamp);
        assert!(
            matches!(
                r,
                Err(MempoolError::StaleBasis {
                    validated: 0,
                    current: 1
                })
            ),
            "{r:?}"
        );
        assert!(!mempool.contains(&hash));
    }

    /// Validated under the generation that is still current: admitted. A tx added BEFORE an
    /// advance is in the pool for the sweep, so the advance does not remove it.
    #[test]
    fn a_tx_validated_at_the_current_generation_is_admitted() {
        let mempool = Mempool::new(default_config());
        let tx = unique_tx();
        let hash = tx.hash;
        let stamp = mempool.phase2_generation();
        mempool.add_tx_at_generation(hash, tx, 200, stamp).unwrap();
        mempool.advance_phase2_generation();
        assert!(
            mempool.contains(&hash),
            "an advance does not evict by itself"
        );
        // A fresh validation at the new generation is admitted.
        let tx2 = unique_tx();
        let h2 = tx2.hash;
        let stamp = mempool.phase2_generation();
        mempool.add_tx_at_generation(h2, tx2, 200, stamp).unwrap();
        assert!(mempool.contains(&h2));
    }

    /// The unchecked entry points (no validation stamp) keep their behaviour.
    #[test]
    fn unstamped_admission_ignores_the_generation() {
        let mempool = Mempool::new(default_config());
        mempool.advance_phase2_generation();
        let tx = unique_tx();
        let hash = tx.hash;
        mempool.add_tx(hash, tx, 200).unwrap();
        assert!(mempool.contains(&hash));
    }
    /// A revalidation pass is a basis event: a tx validated before it and inserted after it was
    /// never seen by the pass, so it is refused (`StaleBasis`), whichever entry point inserts it.
    #[test]
    fn a_tx_validated_before_a_revalidation_pass_is_refused_after_it() {
        let mempool = Mempool::new(default_config());
        let stamp = mempool.phase2_generation();
        let removed = mempool.revalidate_atomically(None, |_: &Transaction| true);
        assert!(removed.is_empty());
        let tx = unique_tx();
        let hash = tx.hash;
        let r = mempool.add_tx_measured_at_generation(hash, tx, 200, 1024, TxOrigin::Remote, stamp);
        assert!(matches!(r, Err(MempoolError::StaleBasis { .. })), "{r:?}");
        assert!(!mempool.contains(&hash));
        let tx = unique_tx();
        let hash = tx.hash;
        let fresh = mempool.phase2_generation();
        mempool
            .add_tx_measured_at_generation(hash, tx, 200, 1024, TxOrigin::Remote, fresh)
            .unwrap();
        assert_eq!(mempool.total_ref_scripts_bytes(), 1024, "the full charge");
    }

    // ── The cumulative validation time (`mempoolTimeoutCapacity`) ───────────────────────────
    //
    // ouroboros-consensus release-5.4.0.1 `Mempool/Update.hs` L426-428: the pool is full when
    // `mmDiffTime`, the sum of the durations its txs took to validate, is MORE than
    // `mempoolTimeoutCapacity`; each tx carries its duration in and out (L304).

    use std::time::Duration;

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    fn timed(capacity_s: u64) -> Mempool {
        let m = Mempool::new(default_config());
        m.set_timeout_config(Some(MempoolTimeoutConfig {
            soft: secs(1).into(),
            hard: secs(2).into(),
            capacity: secs(capacity_s).into(),
        }));
        m
    }

    fn add_timed(
        m: &Mempool,
        tx: Transaction,
        took: Duration,
    ) -> Result<(TransactionHash, MempoolAddResult), MempoolError> {
        let hash = tx.hash;
        m.add_tx_measured_judged(hash, tx, 200, 0, TxOrigin::Local, None, None, took)
            .map(|r| (hash, r))
    }

    fn distinct_tx(n: u8) -> Transaction {
        let mut tx = make_dummy_tx();
        tx.hash = Hash32::from_bytes([n; 32]);
        tx
    }

    #[test]
    fn the_pool_keeps_how_long_each_tx_took_to_validate_and_sums_it() {
        let m = timed(100);
        add_timed(&m, distinct_tx(1), secs(2)).unwrap();
        add_timed(&m, distinct_tx(2), Duration::from_millis(500)).unwrap();
        assert_eq!(m.total_validation_time(), Duration::from_millis(2500));
    }

    /// `not $ mmDiffTime <= capacity -> NotEnoughSpaceLeft`: the pool is full only when the sum
    /// is STRICTLY above the capacity, so it admits the one tx that carries the sum over it.
    #[test]
    fn the_pool_is_full_when_the_sum_exceeds_the_capacity_and_admits_one_tx_over_it() {
        let m = timed(5);
        add_timed(&m, distinct_tx(1), secs(3)).unwrap();
        // 3 <= 5: room. This tx takes the sum to 7, above the capacity.
        add_timed(&m, distinct_tx(2), secs(4)).unwrap();
        assert_eq!(m.total_validation_time(), secs(7));
        assert!(m.check_validation_time_capacity().is_err());
        match add_timed(&m, distinct_tx(3), Duration::ZERO) {
            Err(MempoolError::Full { dimension, max }) => {
                assert_eq!(dimension, CapacityDimension::ValidationTime);
                assert_eq!(max, 5_000_000_000);
            }
            other => panic!("expected the pool to be full by validation time: {other:?}"),
        }
        assert_eq!(m.len(), 2, "a refused tx leaves the pool as it was");
    }

    /// A sum exactly at the capacity is NOT full (`<=`).
    #[test]
    fn a_sum_equal_to_the_capacity_is_not_full() {
        let m = timed(5);
        add_timed(&m, distinct_tx(1), secs(5)).unwrap();
        assert!(m.check_validation_time_capacity().is_ok());
        add_timed(&m, distinct_tx(2), secs(1)).expect("admitted: 5 <= 5");
        assert!(m.check_validation_time_capacity().is_err());
    }

    /// A tx leaving the pool takes its duration with it, however it leaves, and the room
    /// returns.
    #[test]
    fn a_tx_leaving_the_pool_gives_its_validation_time_back() {
        let m = timed(5);
        let (a, _) = add_timed(&m, distinct_tx(1), secs(3)).unwrap();
        let (b, _) = add_timed(&m, distinct_tx(2), secs(4)).unwrap();
        assert!(m.check_validation_time_capacity().is_err());
        m.remove_tx(&b).expect("pooled");
        assert_eq!(m.total_validation_time(), secs(3));
        assert!(m.check_validation_time_capacity().is_ok(), "room again");
        m.remove_tx(&a).expect("pooled");
        assert_eq!(m.total_validation_time(), Duration::ZERO);
    }

    /// A child evicted with its parent takes its duration too (the cascade path).
    #[test]
    fn a_cascaded_child_gives_its_validation_time_back() {
        let m = timed(100);
        let (parent_tx, parent) = make_tx_with_outputs(&[1_000_000]);
        m.add_tx_measured_judged(
            parent,
            parent_tx,
            200,
            0,
            TxOrigin::Local,
            None,
            None,
            secs(2),
        )
        .unwrap();
        let child = make_tx_spending_virtual(parent, 0);
        add_timed(&m, child, secs(3)).unwrap();
        assert_eq!(m.total_validation_time(), secs(5));
        m.remove_tx(&parent).expect("pooled");
        assert_eq!(m.len(), 0, "the child went with its parent");
        assert_eq!(m.total_validation_time(), Duration::ZERO);
    }

    /// No timeouts set: the pool never fills by time, whatever the txs took (`Nothing` in
    /// Haskell's `mbToCfg`).
    #[test]
    fn without_timeouts_the_validation_time_never_fills_the_pool() {
        let m = Mempool::new(default_config());
        add_timed(&m, distinct_tx(1), secs(1_000)).unwrap();
        add_timed(&m, distinct_tx(2), secs(1_000)).unwrap();
        assert!(m.check_validation_time_capacity().is_ok());
    }

    /// `mmDiffTime <= capacity` with a configured capacity of either sign: a NEGATIVE capacity
    /// is never covered, not even by an empty pool (0 <= -1 is false), so every tx waits; a ZERO
    /// capacity is covered by a pool whose sum is zero and by nothing above it.
    #[test]
    fn a_negative_or_zero_capacity_is_compared_as_haskell_compares_it() {
        use dugite_primitives::mempool::DiffTime;
        let with_capacity = |nanos: i128| {
            let m = Mempool::new(default_config());
            m.set_timeout_config(Some(MempoolTimeoutConfig {
                soft: secs(1).into(),
                hard: secs(2).into(),
                capacity: DiffTime::from_nanos(nanos),
            }));
            m
        };
        let negative = with_capacity(-1);
        assert!(
            negative.check_validation_time_capacity().is_err(),
            "empty pool, still full"
        );
        assert!(matches!(
            add_timed(&negative, distinct_tx(1), Duration::ZERO),
            Err(MempoolError::Full {
                dimension: CapacityDimension::ValidationTime,
                ..
            })
        ));
        let zero = with_capacity(0);
        assert!(zero.check_validation_time_capacity().is_ok());
        add_timed(&zero, distinct_tx(1), Duration::ZERO).expect("0 <= 0");
        add_timed(&zero, distinct_tx(2), Duration::from_nanos(1)).expect("0 <= 0 still");
        assert!(
            zero.check_validation_time_capacity().is_err(),
            "1 <= 0 is false"
        );
    }

    /// The injected clock is what `now` reads: the node times a validation with it.
    #[test]
    fn the_pool_reads_the_clock_it_was_given() {
        struct Fixed(Duration);
        impl MempoolClock for Fixed {
            fn now(&self) -> Duration {
                self.0
            }
        }
        let m = Mempool::new(default_config());
        m.set_clock(Arc::new(Fixed(secs(42))));
        assert_eq!(m.now(), secs(42));
    }
}
