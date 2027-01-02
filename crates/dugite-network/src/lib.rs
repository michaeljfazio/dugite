//! Ouroboros network protocol implementation for the Dugite Cardano node.
//!
//! Four-layer architecture:
//! - Layer 1: Bearer (TCP, Unix socket transport)
//! - Layer 2: Multiplexer (SDU framing, fairness, demux)
//! - Layer 3: Mini-protocols (ChainSync, BlockFetch, TxSubmission2, etc.)
//! - Layer 4: Connection Manager (lifecycle, peer management)

pub mod accept;
pub mod address;
pub mod cbor_limits;
pub mod codec;
pub mod error;

#[cfg(test)]
mod admission_timeout_tests;

pub mod bearer;

pub mod mux;

pub mod handshake;

pub mod protocol;

pub mod peer;

pub mod connection;

pub mod metrics;
pub mod n2c_client;
pub mod pparams_json;

pub use error::*;

// Re-export MempoolProvider from primitives (used by TxSubmission2, LocalTxSubmission, LocalTxMonitor).
pub use dugite_primitives::mempool::{MempoolProvider, MempoolTimeoutConfig};

// ─── Public Traits ───
// These are the integration boundary with dugite-node.
// The node crate implements these traits and passes them to the network layer.

/// A block to serve: slot, header hash, CBOR.
pub type ServedBlock = (u64, [u8; 32], Vec<u8>);

/// A range of blocks that is being read (Haskell's `Iterator`).
pub trait BlockRange: Send {
    /// The next blocks in chain order, at most `limit`; none after the last. A block that is
    /// not stored any more is an error.
    fn next_blocks(&mut self, limit: usize) -> Result<Vec<ServedBlock>, BlockLookupError>;
}

/// Provides block data from ChainDB for N2N server protocols.
///
/// The node crate implements this trait over its ChainDB instance so that
/// the network layer can serve blocks to peers without depending on storage internals.
///
/// The successor lookups and ranges tell "there is no such block" (`Ok(None)`,
/// the end of the chain) from "it cannot be read" ([`BlockLookupError`]). A
/// server ends the session on the latter: waiting at the tip, or going on with
/// a later block, would tell the peer that the chain has no block there.
/// cardano-node's followers and iterators throw as well (ouroboros-consensus
/// 5.5.0.0 `ImmutableDB/Impl/Iterator.hs`, `extractBlockComponent`), which ends
/// the connection.
///
/// All of it is about one chain, which the peers and clients are served: a block that is stored
/// but not on it is as good as unknown.
pub trait BlockProvider: Send + Sync + 'static {
    /// A new follower of the chain, for one client of a ChainSync server.
    fn new_follower(&self) -> Box<dyn ChainFollower>;

    /// Get raw block CBOR by its 32-byte header hash.
    fn get_block(&self, hash: &[u8; 32]) -> Option<Vec<u8>>;

    /// What a node-to-client client gets for `block`, which this provider returned. Peers get
    /// `block` itself.
    ///
    /// They differ for a block that certifies a Leios endorser block. A provider of such blocks
    /// overrides this. The server ends the client's session on an error.
    fn for_clients(&self, block: Vec<u8>) -> Result<Vec<u8>, BlockLookupError> {
        Ok(block)
    }

    /// Whether the block with this header hash is on the chain.
    fn has_block(&self, hash: &[u8; 32]) -> bool;

    /// Get current chain tip information (slot, hash, block number).
    fn get_tip(&self) -> TipInfo;

    /// Get the next block after a given slot. Returns `(slot, hash, cbor)` if found.
    ///
    /// Uses strict `>` comparison: only returns blocks with `slot > after_slot`.
    fn get_next_block_after_slot(
        &self,
        after_slot: u64,
    ) -> Result<Option<ServedBlock>, BlockLookupError>;

    /// Get the chain-order successor of the block identified by `(slot, hash)`.
    ///
    /// A Byron Epoch Boundary Block (EBB) shares its absolute slot with the
    /// first main block of the epoch, so a slot-only cursor cannot step from
    /// the EBB to the same-slot main block — it would serve the peer a chain
    /// with a hole in it.  Cursor-driven servers (ChainSync, LocalChainSync)
    /// and range iteration MUST advance by point, mirroring cardano-node,
    /// whose followers and iterators are keyed by `Point` with same-slot
    /// EBB/main pairs disambiguated by header hash.
    ///
    /// Default implementation: fall back to the slot-based lookup, which is
    /// correct for chains without same-slot blocks (Shelley+).  Providers
    /// backed by real chain storage SHOULD override this.
    fn get_next_block_after_point(
        &self,
        slot: u64,
        hash: &[u8; 32],
    ) -> Result<Option<ServedBlock>, BlockLookupError> {
        let _ = hash;
        self.get_next_block_after_slot(slot)
    }

    /// The slot of the block `hash` if it is on the chain, else `None`.
    ///
    /// An error is not "not on our chain": the server ends the session.
    fn canonical_point_slot(&self, hash: &[u8; 32]) -> Result<Option<u64>, BlockLookupError>;

    /// Get the first block at or after a given slot. Returns `(slot, hash, cbor)`.
    ///
    /// Uses `>=` comparison, so `get_block_at_or_after_slot(0)` includes blocks
    /// at slot 0 (e.g. Byron genesis EBB).  Used by ChainSync when the cursor is
    /// at Origin and we must serve the very first block on the chain.
    fn get_block_at_or_after_slot(
        &self,
        slot: u64,
    ) -> Result<Option<ServedBlock>, BlockLookupError> {
        // Default: fall back to strict-after lookup.  This is correct when
        // slot > 0, but misses slot-0 blocks.  Implementations should override.
        if slot == 0 {
            self.get_next_block_after_slot(0)
        } else {
            self.get_next_block_after_slot(slot.saturating_sub(1))
        }
    }

    /// The blocks from `from` to `to`, both included. `None` if one of the two is not on the
    /// chain, or `to` comes first.
    ///
    /// The range is what it is now, whatever happens to the chain while it is read.
    fn range(
        &self,
        from: &codec::Point,
        to: &codec::Point,
    ) -> Result<Option<Box<dyn BlockRange>>, BlockLookupError>;
}

/// What a [`ChainFollower`]'s client is to do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChainUpdate {
    /// Go back to this point, which the client has.
    RollBack(codec::Point),
    /// Add this block to the last one.
    AddBlock(ServedBlock),
}

/// The answer to one point of a `MsgFindIntersect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intersection {
    /// The point is on the chain, and the follower goes on from it.
    Found,
    /// It is not, and the follower stays where it was.
    NotOnChain,
    /// The same: the block is on the chain, but in this slot and not in the point's.
    InAnotherSlot(u64),
}

/// The place of one client on the chain of a [`BlockProvider`].
///
/// Haskell's `Follower` (ouroboros-consensus 12.0.1 `ChainDB/API.hs`). Whoever changes the chain
/// moves the followers with it: one that stands on a block that is dropped is sent back to the
/// last block that both chains have, however long its client asks for nothing. A new one is to
/// roll back to genesis first.
pub trait ChainFollower: Send {
    /// What the client is to do next, with the tip of the chain, or `None` at its end. What is
    /// returned counts as done.
    fn instruction(&mut self) -> Result<Option<(ChainUpdate, TipInfo)>, BlockLookupError>;

    /// Go on from `point` if it is on the chain: the next instruction is a rollback to it.
    fn follow_from(&mut self, point: &codec::Point) -> Result<Intersection, BlockLookupError>;

    /// Marked as changed whenever the chain is, once however many blocks a switch changes.
    fn changes(&self) -> tokio::sync::watch::Receiver<()>;
}

/// Chain tip information returned by [`BlockProvider::get_tip`].
#[derive(Debug, Clone)]
pub struct TipInfo {
    /// Slot number of the tip block.
    pub slot: u64,
    /// 32-byte header hash of the tip block.
    pub hash: [u8; 32],
    /// Block number (height) of the tip block.
    pub block_number: u64,
}

/// Why the mempool refused a transaction the validator accepted.
#[derive(Debug, Clone)]
pub enum AdmitError {
    /// What the tx was validated on changed before the insert, so the verdict may not hold: the
    /// mempool's Phase-2 basis, or the pool, which took this tx or one of its inputs. Not a
    /// verdict on the transaction: [`admit_when_room`] validates it again, however often, and
    /// never returns this.
    StaleBasis,
    /// The pool has no room for the tx now. Not a verdict on the transaction: the submitter
    /// waits until the pool's room changes and then validates it again against the ledger as
    /// it is then (Haskell's `doAddTx` loop, ouroboros-consensus release-5.4.0.1
    /// `Mempool/Update.hs` L196-205, L317-318).
    NoRoom,
    /// Any other refusal, as the error the submitter is told (boxed: `TxValidationError` is large).
    Other(Box<TxValidationError>),
    /// Validating the tx took longer than the mempool's HARD timeout and the submitter gets no
    /// rejection to be told: Haskell's `ExnMempoolTimeout`, thrown out of `addTx` (a remote
    /// peer's submitter, or a local client's before Conway; ouroboros-consensus
    /// release-5.4.0.1 `Mempool/Update.hs` L286-293). The tx is not admitted. It ends the
    /// submitter's mini-protocol, and with it the connection (`Network/Mux.hs`
    /// `EventJobResult (MiniProtocolException ..)`), so the caller must tear it down rather than
    /// answer.
    TimedOut {
        /// The measured validation time (`MkExnMempoolTimeout dur tx`).
        elapsed: std::time::Duration,
    },
}

impl std::fmt::Display for AdmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AdmitError::TimedOut { elapsed } => write!(
                f,
                "validating the transaction took {} (mempool hard timeout)",
                haskell_diff_time(*elapsed)
            ),
            AdmitError::StaleBasis => f.write_str(
                "the ledger or the mempool changed between the validation and the insert",
            ),
            AdmitError::NoRoom => f.write_str("the mempool has no room for the transaction yet"),
            AdmitError::Other(e) => write!(f, "{e}"),
        }
    }
}

/// How many times in a row a submission is validated AGAIN at once when what it was validated
/// on moved before its insert (`AdmitError::StaleBasis`) without a word at warn level. Past
/// this the submitter yields to the other tasks before each further validation and warns: a
/// bound on the work, not on the verdict. The tx is never refused for this reason, as Haskell never refuses one: `doAddTx`
/// judges the tx against the mempool's own state and adds it to that state under one lock
/// (`withTMVarAnd istate`, ouroboros-consensus 5.5.0.0 `Mempool/Update.hs` L207-317), and a
/// ledger that moved on is the business of the next `implSyncWithLedger`, which is the side
/// that retries (`goSync`, L573-599).
///
/// In the node every change of the basis waits for the submitter that is judging (the sync
/// window, and the rollback's own advance, take the pool's state), so a second validation is
/// needed only when the pool took the tx or one of its inputs in between, and then gives the
/// ledger's verdict.
pub const MAX_STALE_BASIS_RETRIES: usize = 2;

/// Haskell's `show` of a `DiffTime`: seconds as a fixed-point number with trailing zeros (and a
/// then-bare point) chopped, and an `s` (the `time` package's `showFixed True` over `Pico`).
/// Nanoseconds are the clock's resolution, so nine fractional digits at most.
pub fn haskell_diff_time(d: std::time::Duration) -> String {
    let (secs, nanos) = (d.as_secs(), d.subsec_nanos());
    if nanos == 0 {
        return format!("{secs}s");
    }
    let frac = format!("{nanos:09}");
    format!("{secs}.{}s", frac.trim_end_matches('0'))
}

/// The text of the rejection Haskell gives a tx whose validation took longer than the soft
/// timeout, `mbTimeoutSoftTxErr` (ouroboros-consensus release-5.4.0.1 `Mempool/Update.hs`
/// L278-284):
///
/// ```text
/// T.pack $ "MempoolTxTooSlow (" <> show dur <> ") " <> show (txId tx)
/// ```
///
/// `show (txId tx)` is the `Show` of the Cardano block's `GenTxId`, a stock-derived record
/// newtype (`HardFork/Combinator/Mempool.hs` L559-562, ouroboros-consensus 5.5.0.0):
///
/// ```text
/// HardForkGenTxId {getHardForkGenTxId = <NS>}
/// ```
///
/// where `<NS>` is sop-core's stock-derived `NS` over the tx's OWN era (`txId` maps over the
/// `GenTx`'s own `NS`, L567-573): `S` applied to the rest once per era before it, then `Z`
/// around the `WrapGenTxId` record (`TypeFamilyWrappers.hs` L318), whose payload is the Shelley
/// `GenTxId`'s `"txid: " <> show i` (`Shelley/Ledger/Mempool.hs` L299-306) of the ledger's
/// `TxId {unTxId = SafeHash "<hex>"}`. `era_index` is the tx's HFC era index (a Babbage-tagged
/// tx shows five `S`, a Conway one six).
pub fn tx_too_slow_text(elapsed: std::time::Duration, tx_id: &[u8; 32], era_index: u16) -> String {
    let hex: String = tx_id.iter().map(|b| format!("{b:02x}")).collect();
    let mut ns =
        format!("Z (WrapGenTxId {{unwrapGenTxId = txid: TxId {{unTxId = SafeHash \"{hex}\"}}}})");
    for _ in 0..era_index {
        ns = format!("S ({ns})");
    }
    format!(
        "MempoolTxTooSlow ({}) HardForkGenTxId {{getHardForkGenTxId = {ns}}}",
        haskell_diff_time(elapsed)
    )
}

/// The HFC era index of Conway: the first era whose ledger can carry a rejection of the mempool's
/// own (`mkEraMkMempoolApplyTxError` of ouroboros-consensus-cardano 12.0.1, `Shelley/Eras.hs`
/// L309-310: `ConwayMempoolFailure`, and L323-324: Dijkstra's `MempoolFailure`; `Nothing` for every
/// earlier era).
pub const CONWAY_ERA_INDEX: u16 = 6;

/// What one timed judgement of a tx took, and whose tx it was.
#[derive(Debug, Clone, Copy)]
pub struct JudgementTiming {
    /// How long the validation took, by the mempool's clock: Haskell's `dur`, the monotonic
    /// time from before `pureTryAddTx` to after it (`Mempool/Update.hs` L243, L264-266). The
    /// wait for the queue, the pool's state and the ledger is not part of it.
    pub elapsed: std::time::Duration,
    /// The tx's id (`txId tx`), for the soft rejection's text.
    pub tx_id: [u8; 32],
}

/// The verdict of [`TxValidator::judge_for_admission`] with its timing.
pub struct TimedJudgement {
    pub verdict: Result<MempoolCharge, AdmissionBlock>,
    /// `None`: the validator does not time its validations, so no timeout applies.
    pub timing: Option<JudgementTiming>,
    /// The HFC index of the era the tx was judged in: the era whose decoder read it and whose
    /// rules gave `verdict`. A rejection is sent under this index, whatever era the ledger is
    /// in when the reply is written: consensus injects the error at the index of the era it
    /// applied the tx in (`applyHelper`, ouroboros-consensus 5.5.0.0
    /// `HardFork/Combinator/Mempool.hs` L477-558). `None`: the validator knows no era.
    pub judged_era: Option<u16>,
}

/// Blocks the thread until a judgement is worth another try, see [`AdmissionBlock::Busy`].
#[derive(Clone)]
pub struct Wait(std::sync::Arc<dyn Fn(std::time::Duration) -> bool + Send + Sync>);

impl Wait {
    pub fn new(wait: impl Fn(std::time::Duration) -> bool + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(wait))
    }

    /// Wait for `limit` at most. Whether it is worth another try.
    pub fn up_to(&self, limit: std::time::Duration) -> bool {
        (self.0)(limit)
    }
}

impl std::fmt::Debug for Wait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Wait")
    }
}

/// Why a tx judged for admission is not admitted yet.
#[derive(Debug, Clone)]
pub enum AdmissionBlock {
    /// The tx does not fit the pool's capacity now. The submitter waits for room and judges it
    /// again.
    NoRoom,
    /// The tx is refused, with the error the submitter is told.
    Rejected(TxValidationError),
    /// Nothing was judged: the judgement needs something that another thread of the process has
    /// for a while, or the pool is about to be synced with a new ledger. The submitter gives the
    /// pool's state back, calls this function, which
    /// blocks the thread until it is worth another try, and judges the tx again. It blocks for
    /// the given time at most, and says whether it is worth another try by then; if not, it is
    /// to be called again.
    ///
    /// The wait comes with the answer, and is not made inside the judgement, because a ledger
    /// sync waits for the state that the judging submitter holds.
    Busy(Wait),
}

impl From<TxValidationError> for AdmissionBlock {
    fn from(e: TxValidationError) -> Self {
        AdmissionBlock::Rejected(e)
    }
}

/// A submitter's place in the mempool's queue of submitters, kept for as long as it lives. A
/// validator with no queue hands out an empty one.
#[derive(Default)]
pub struct AdmissionTurn(
    // Kept only to be dropped with the turn.
    #[allow(dead_code)] Option<Box<dyn std::any::Any + Send>>,
);

impl AdmissionTurn {
    /// Wrap whatever keeps the place (a guard).
    pub fn holding(place: impl std::any::Any + Send) -> Self {
        AdmissionTurn(Some(Box::new(place)))
    }
}

/// The mempool's state exclusion, held for one judgement-and-insert of a submitter (Haskell's
/// state `TMVar` held by `doAddTx`, `Mempool/Update.hs` L207, L431) and never while it waits for
/// room. A validator with no pool hands out an empty one.
#[derive(Default)]
pub struct AdmissionState(
    // Kept only to be dropped with the guard.
    #[allow(dead_code)] Option<Box<dyn std::any::Any + Send>>,
);

impl AdmissionState {
    /// Wrap whatever holds the exclusion (a guard).
    pub fn holding(guard: impl std::any::Any + Send) -> Self {
        AdmissionState(Some(Box::new(guard)))
    }
}

/// A boxed future, the shape of an async [`TxValidator`] method.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// Submitters inside [`admit_when_room`] (queued for their turn, judging, or parked), and those
/// of them parked for room. Process-wide, for the node's metrics.
static SUBMITTERS_QUEUED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static SUBMITTERS_PARKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// How many submissions are in [`admit_when_room`] now: waiting for their turn in the queues,
/// being judged, or parked for room.
pub fn submitters_queued() -> usize {
    SUBMITTERS_QUEUED.load(std::sync::atomic::Ordering::Relaxed)
}

/// How many of those are parked for room (at most one holds the head of the queue: the rest
/// wait behind it).
pub fn submitters_parked() -> usize {
    SUBMITTERS_PARKED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Counts a submitter in one of the gauges for as long as it lives, on every exit (a return, a
/// cancelled future).
struct Counted(&'static std::sync::atomic::AtomicUsize);

impl Counted {
    fn new(gauge: &'static std::sync::atomic::AtomicUsize) -> Self {
        gauge.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Counted(gauge)
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A submitter parked for room this long is logged (and again every such interval): it holds
/// the head of the queue, so every submission behind it waits too.
pub const PARKED_LONG: std::time::Duration = std::time::Duration::from_secs(60);

/// How long a submitter has waited for what a judgement needs ([`AdmissionBlock::Busy`]), over
/// all the judgements in a row that could not be made.
#[derive(Default)]
struct BusyWait {
    waited: std::time::Duration,
    /// What `waited` was when it was last logged.
    logged: std::time::Duration,
}

impl BusyWait {
    /// Wait until it is worth another try. The wait is logged after every [`PARKED_LONG`] of
    /// it: the submitter holds the head of the queue all the while.
    fn wait(&mut self, path: &'static str, wait: Wait) {
        loop {
            let limit = (self.logged + PARKED_LONG).saturating_sub(self.waited);
            let from = std::time::Instant::now();
            let free = wait.up_to(limit);
            self.waited += if free { from.elapsed() } else { limit };
            if self.waited >= self.logged + PARKED_LONG {
                self.logged = self.waited;
                tracing::info!(
                    path,
                    waited_secs = self.waited.as_secs(),
                    "a submitter has been waiting for a long time, because another thread is \
                     decoding or running a very large script, or because the mempool is not in \
                     step with the ledger; the submissions queued behind it wait too"
                );
            }
            if free {
                return;
            }
        }
    }
}

fn hex_id(id: &[u8; 32]) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

/// What the mempool's timeouts make of a judgement that took `timing.elapsed`.
enum TimeoutOutcome {
    /// Within the soft timeout, or no soft rejection exists in this era: judged as it
    /// concluded.
    InTime,
    /// `rejectBecauseOfTimeoutSoft`: the tx is refused with this error, and the pool is as it
    /// was.
    SoftRejected(TxValidationError),
    /// `throwIO (MkExnMempoolTimeout dur tx)`.
    HardExceeded,
}

/// `doAddTx`'s decision on a judgement's duration (ouroboros-consensus release-5.4.0.1
/// `Mempool/Update.hs` L267-297, quoted in full on [`MempoolTimeoutConfig`]'s users):
///
/// ```text
/// case mbX of
///   Nothing -> case (wti, mbTimeoutSoftTxErr) of            -- the hard timeout fired
///     (Intervene, Just txerr) -> rejectBecauseOfTimeoutSoft txerr
///     _ -> throwIO $ MkExnMempoolTimeout dur tx
///   Just _ | Just toCfg <- mbToCfg, dur > mempoolTimeoutSoft toCfg, Just txerr <- mbTimeoutSoftTxErr ->
///     rejectBecauseOfTimeoutSoft txerr
/// ```
///
/// `Intervene` is a local client (`AddTxForLocalClient`), `DoNotIntervene` a remote peer.
/// `mbTimeoutSoftTxErr` is `Just` in Conway only. Haskell interrupts the validation when the
/// hard timeout passes; a validation here cannot be interrupted, so one that returned after
/// `hard` is the one `timeout` would have interrupted.
///
/// One disclosed difference: for a local Conway client beyond `hard`, Haskell's `dur` is the
/// time up to the interrupt (just over `hard`), so its `MempoolTxTooSlow (dur)` shows about
/// `hard`; here `dur` is however long the validation ran to completion. Which tx is refused,
/// and what happens to the connection, are the same. (A `hard` under one microsecond makes
/// `timeout` return at once without running the validation; there `dur` is about zero in
/// Haskell and the measured time here, for the same reason.)
fn timeout_outcome<V: TxValidator + ?Sized>(
    validator: &V,
    cfg: &MempoolTimeoutConfig,
    timing: &JudgementTiming,
    remote: bool,
    tx_era: u16,
) -> TimeoutOutcome {
    // `timeout hard` is `System.Timeout.timeout` over whole microseconds
    // (`diffTimeToMicrosecondsAsInt`, rounded down): a negative number means no timeout at all
    // (the action just runs, `Just`), zero returns `Nothing` without running it, and a positive
    // one interrupts the action once that many microseconds have passed.
    let hard_micros = cfg.hard.timeout_micros();
    let hard_exceeded = match hard_micros {
        m if m < 0 => false,
        0 => true,
        m => (timing.elapsed.as_nanos() as i128) > m * 1_000,
    };
    let soft_exceeded = cfg.soft.exceeded_by(timing.elapsed);
    if !hard_exceeded && !soft_exceeded {
        return TimeoutOutcome::InTime;
    }
    // A ledger before Conway cannot phrase the soft rejection.
    let soft_error = || {
        let era = validator.ledger_era_id();
        era.is_some_and(|era| era >= CONWAY_ERA_INDEX).then(|| {
            TxValidationError::ConwayMempoolFailure {
                text: tx_too_slow_text(timing.elapsed, &timing.tx_id, tx_era),
            }
        })
    };
    if hard_exceeded {
        match (!remote, soft_error()) {
            (true, Some(e)) => TimeoutOutcome::SoftRejected(e),
            _ => TimeoutOutcome::HardExceeded,
        }
    } else {
        match soft_error() {
            Some(e) => TimeoutOutcome::SoftRejected(e),
            None => TimeoutOutcome::InTime,
        }
    }
}

/// Admit a tx the way Haskell's `addTx` does: queue behind the other submitters, then judge the
/// tx and insert it, and when the pool has no room wait until it changes and judge the tx AGAIN,
/// against the ledger as it is then (`implAddTx`, `doAddTx`, ouroboros-consensus
/// release-5.4.0.1 `Mempool/Update.hs` L81-132, L196-205, L317-318). Never refuses a tx for
/// lack of room.
///
/// `remote` is a peer's submitter (it queues on both fairness queues), otherwise a local
/// client's. `admit` is the insert: it receives what [`TxValidator::validate_tx_for_admission`]
/// measured and the stamp read before it, and reports [`AdmitError::StaleBasis`] (judge again)
/// or [`AdmitError::NoRoom`] (wait) as well as its result. The outer `Err` is the validator's
/// rejection, typed.
///
/// Two things are held, as in Haskell. The submitter's PLACE in the queues
/// ([`TxValidator::admission_turn`]) for the whole call, the wait for room included. The pool's
/// STATE ([`TxValidator::admission_state`]) only from before it reads the ledger and the pool
/// to judge the tx until the insert, and never while it waits: a ledger sync takes the state
/// and is what frees the room the submitter waits for, so a sync that finds the submitter
/// judging waits for it, and one that is running is waited for. The judgement is therefore
/// always of the pool as it stands before a sync or after it, never in the middle of one.
///
/// The same holds for a judgement that cannot be made now ([`AdmissionBlock::Busy`]): the state
/// is given back before the wait, so a ledger sync never waits for more than one judgement.
///
/// Waiting holds nothing the ledger's writers or the revalidation pass need, only the
/// submitter's place in the queue, and dropping the returned future (a closed connection)
/// gives the place up.
///
/// A submission that ends without the tx admitted is reported once to
/// [`TxValidator::submission_refused`], however often the tx was judged.
pub async fn admit_when_room<V, T>(
    path: &'static str,
    validator: &V,
    remote: bool,
    era_id: u16,
    tx_bytes: &[u8],
    admit: impl FnMut(MempoolCharge, Option<u64>) -> Result<T, AdmitError>,
) -> Result<Result<T, AdmitError>, TxValidationError>
where
    V: TxValidator + ?Sized,
{
    admit_when_room_in_era(path, validator, remote, era_id, tx_bytes, admit)
        .await
        .0
}

/// [`admit_when_room`], with the era the tx was judged in by the judgement that decided the
/// submission ([`TimedJudgement::judged_era`]). LocalTxSubmission sends a rejection under it.
pub async fn admit_when_room_in_era<V, T>(
    path: &'static str,
    validator: &V,
    remote: bool,
    era_id: u16,
    tx_bytes: &[u8],
    admit: impl FnMut(MempoolCharge, Option<u64>) -> Result<T, AdmitError>,
) -> (
    Result<Result<T, AdmitError>, TxValidationError>,
    Option<u16>,
)
where
    V: TxValidator + ?Sized,
{
    let mut judged_era = None;
    let outcome = judge_until_decided(
        path,
        validator,
        remote,
        era_id,
        tx_bytes,
        admit,
        &mut judged_era,
    )
    .await;
    if !matches!(outcome, Ok(Ok(_))) {
        validator.submission_refused();
    }
    (outcome, judged_era)
}

/// The loop of [`admit_when_room`].
async fn judge_until_decided<V, T>(
    path: &'static str,
    validator: &V,
    remote: bool,
    era_id: u16,
    tx_bytes: &[u8],
    mut admit: impl FnMut(MempoolCharge, Option<u64>) -> Result<T, AdmitError>,
    judged_era: &mut Option<u16>,
) -> Result<Result<T, AdmitError>, TxValidationError>
where
    V: TxValidator + ?Sized,
{
    let _queued = Counted::new(&SUBMITTERS_QUEUED);
    let _turn = validator.admission_turn(remote).await;
    // Judgements in a row that found the Phase-2 basis or the pool moved before the insert.
    // Haskell has no budget and neither has this loop: the count only decides when the
    // submitter starts to pause between judgements.
    let mut stale = 0usize;
    let mut waited = false;
    let mut busy = BusyWait::default();
    loop {
        // The state is held from before the pool and the ledger are read for the judgement
        // to the insert (or the verdict that the tx does not fit), and no longer.
        let state = validator.admission_state().await;
        // Read BEFORE the attempt: a change after this wakes the wait below at once.
        let seen = validator.room_version();
        let parked_size = validator.room_size();
        // The stamp is read before the validator reads the ledger.
        let stamp = validator.admission_stamp();
        let TimedJudgement {
            verdict,
            timing,
            judged_era: era,
        } = if remote {
            validator.judge_from_peer(era_id, tx_bytes)
        } else {
            validator.judge_for_admission(era_id, tx_bytes)
        };
        // Of the last judgement: the one whose verdict the submitter is told.
        *judged_era = era;
        // The mempool's timeouts (`doAddTx`, `Update.hs` L244, L267-297), decided before the
        // verdict is looked at: a validation that took too long is judged by its duration, not
        // by what it concluded.
        let mut verdict = verdict;
        if let Ok(charge) = verdict.as_mut() {
            charge.judged_era = era;
        }
        if let (Some(cfg), Some(timing)) = (validator.mempool_timeouts(), timing) {
            match timeout_outcome(validator, &cfg, &timing, remote, era_id) {
                TimeoutOutcome::InTime => {
                    // `mkResult (FiniteDiffTimeMeasure dur)` (L304): the pool keeps how long
                    // the tx took.
                    if let Ok(charge) = verdict.as_mut() {
                        charge.validation_time = timing.elapsed;
                    }
                }
                TimeoutOutcome::SoftRejected(e) => {
                    crate::log_for_peer!(
                        WARN,
                        stranger = remote,
                        path,
                        tx_id = %hex_id(&timing.tx_id),
                        elapsed = %haskell_diff_time(timing.elapsed),
                        "tx rejected: validating it took longer than the mempool's soft timeout"
                    );
                    return Err(e);
                }
                TimeoutOutcome::HardExceeded => {
                    crate::log_for_peer!(
                        WARN,
                        stranger = remote,
                        path,
                        tx_id = %hex_id(&timing.tx_id),
                        elapsed = %haskell_diff_time(timing.elapsed),
                        "tx not admitted: validating it took longer than the mempool's hard \
                         timeout; the submitter's connection ends"
                    );
                    return Ok(Err(AdmitError::TimedOut {
                        elapsed: timing.elapsed,
                    }));
                }
            }
        }
        let outcome = match verdict {
            Err(AdmissionBlock::Rejected(e)) => return Err(e),
            Err(AdmissionBlock::NoRoom) => Err(AdmitError::NoRoom),
            Err(AdmissionBlock::Busy(wait)) => {
                // The state first, then the wait. The state goes to whoever asked for it
                // first, so a ledger sync that came during the judgement is next, and one that
                // comes during the wait finds the state free.
                drop(state);
                busy.wait(path, wait);
                continue;
            }
            Ok(charge) => admit(charge, stamp),
        };
        // The tx was judged: a later wait is another one.
        busy = BusyWait::default();
        // The wait is Haskell's `retry`: it gives the state up.
        drop(state);
        match outcome {
            Err(AdmitError::NoRoom) => {
                if !waited {
                    waited = true;
                    tracing::debug!(
                        path,
                        "tx does not fit the mempool: waiting for room, then judging it again"
                    );
                }
                let _parked = Counted::new(&SUBMITTERS_PARKED);
                let parked_at = std::time::Instant::now();
                // Haskell's STM retry (`Update.hs` L202-205): the adder re-checks only when
                // the pool's (count, bytes) differs from what it parked on. A wake that
                // leaves the pair as it was (a capacity change, a stray notify) parks it
                // again WITHOUT judging the tx, so a tx that fits only a grown capacity
                // stays parked until the pool's size moves. A wake from the middle of a
                // ledger sync cannot happen (the signal is sent when the sync ends), and the
                // pair is compared under the state, so it is the pool after the sync.
                let mut seen = seen;
                loop {
                    let mut changed = std::pin::pin!(validator.room_changed(seen));
                    loop {
                        match tokio::time::timeout(PARKED_LONG, &mut changed).await {
                            Ok(()) => break,
                            Err(_) => crate::log_for_peer!(
                                INFO,
                                stranger = remote,
                                path,
                                parked_secs = parked_at.elapsed().as_secs(),
                                "a submitter has been waiting for mempool room for a long time; \
                                 the submissions queued behind it wait too"
                            ),
                        }
                    }
                    let state = validator.admission_state().await;
                    seen = validator.room_version();
                    if validator.room_size() != parked_size {
                        drop(state);
                        break;
                    }
                }
                stale = 0;
            }
            Err(AdmitError::StaleBasis) => {
                stale += 1;
                // Never a refusal: the tx is judged again, against the ledger and the pool as
                // they are now. A ledger sync, a rollback's change of the basis and another
                // submitter's insert all wait for the state this submitter held, so in the
                // node this is the pool having taken the tx or one of its inputs by another
                // way, and the next judgement says so in the ledger's words.
                if stale <= MAX_STALE_BASIS_RETRIES {
                    crate::log_for_peer!(
                        INFO,
                        stranger = remote,
                        path,
                        retries = stale,
                        "the ledger or the mempool changed while the tx was validated — validating it again"
                    );
                } else {
                    crate::log_for_peer!(
                        WARN,
                        stranger = remote,
                        path,
                        retries = stale,
                        "the ledger or the mempool keeps changing under the validation of a tx \
                         — validating it again"
                    );
                    // The state is not held here: the other tasks run before the next
                    // judgement. A yield and no sleep: a caller's runtime may have no timer
                    // (`sleep` panics there), or be none at all.
                    tokio::task::yield_now().await;
                }
            }
            done => return Ok(done),
        }
    }
}

/// Validates transactions before mempool admission.
///
/// The node crate implements this over its ledger state to perform Phase-1 and Phase-2
/// validation. Called by N2C LocalTxSubmission and N2N TxSubmission2 protocols.
pub trait TxValidator: Send + Sync + 'static {
    /// Validate a transaction given its era identifier and raw CBOR bytes.
    fn validate_tx(&self, era_id: u16, tx_bytes: &[u8]) -> Result<(), TxValidationError>;

    /// The HFC era index of the era the ledger is in, when the validator knows it.
    ///
    /// N2N TxSubmission2 uses it to apply consensus's `matchTx`: a `GenTx` tagged for another
    /// era is re-decoded with the LEDGER era's decoder and applied there if that succeeds. A
    /// validator with no ledger returns `None` and the tagged era is used as is.
    fn ledger_era_id(&self) -> Option<u16> {
        None
    }

    /// Judge a transaction for admission to the mempool, for the submission paths that wait for
    /// room: Haskell's `doAddTx`/`pureTryAddTx` (ouroboros-consensus release-5.4.0.1
    /// `Mempool/Update.hs` L196-236, L338-431), i.e. the tx's mempool measure and the mempool's
    /// capacity BEFORE [`validate_tx`]. A tx that does not fit is [`AdmissionBlock::NoRoom`]
    /// (the submitter waits, see [`admit_when_room`]); any other refusal is
    /// [`AdmissionBlock::Rejected`]. There is no judgement that refuses a tx for want of room.
    ///
    /// A validator whose judgement can have to wait for another thread answers
    /// [`judge_for_admission`](Self::judge_for_admission) with [`AdmissionBlock::Busy`]
    /// instead of waiting: the pool's state is held around that call.
    ///
    /// On success returns what the tx is charged beyond its own bytes and redeemers, for the
    /// insert that follows. The default is [`validate_tx`] with no capacity check and no charge.
    ///
    /// [`validate_tx`]: Self::validate_tx
    // `TxValidationError` is returned unboxed across the whole trait (see `validate_tx`).
    #[allow(clippy::result_large_err)]
    fn validate_tx_for_admission(
        &self,
        era_id: u16,
        tx_bytes: &[u8],
    ) -> Result<MempoolCharge, AdmissionBlock> {
        self.validate_tx(era_id, tx_bytes)
            .map(|()| MempoolCharge::default())
            .map_err(AdmissionBlock::Rejected)
    }

    /// The mempool's validation timeouts (Haskell's `mpEnvTimeoutConfig`, `Mempool/Update.hs`
    /// L193): `None` applies none, and then no judgement is timed. A validator over a real
    /// mempool answers with the mempool's own.
    fn mempool_timeouts(&self) -> Option<MempoolTimeoutConfig> {
        None
    }

    /// [`judge_for_admission`](Self::judge_for_admission) of a transaction that a peer sent. A
    /// client's transaction whose script fails is refused, to protect its author; a peer's is
    /// admitted, and its author pays the collateral (`WhetherToIntervene`, ouroboros-consensus
    /// 11.2.4 `Ledger/SupportsMempool.hs` L73-97). [`MempoolCharge::is_valid`] says which it is.
    fn judge_from_peer(&self, era_id: u16, tx_bytes: &[u8]) -> TimedJudgement {
        self.judge_for_admission(era_id, tx_bytes)
    }

    /// [`validate_tx_for_admission`](Self::validate_tx_for_admission) and how long it took
    /// (`doAddTx`, `Update.hs` L241-266). A validator that has timeouts times the part Haskell
    /// times: the validation itself, from after the ledger and the pool are read (not the wait
    /// for them) to its verdict. The default is untimed.
    ///
    /// It also names the era the tx was judged in ([`TimedJudgement::judged_era`]). A validator
    /// over a real ledger takes it from the read its judgement itself makes; the default can
    /// only ask [`ledger_era_id`](Self::ledger_era_id) before it validates.
    fn judge_for_admission(&self, era_id: u16, tx_bytes: &[u8]) -> TimedJudgement {
        let judged_era = self.ledger_era_id();
        TimedJudgement {
            verdict: self.validate_tx_for_admission(era_id, tx_bytes),
            timing: None,
            judged_era,
        }
    }

    /// A submission has ended and its tx was not admitted: [`admit_when_room`] says so once per
    /// submission. The node counts it; a judgement alone is not counted.
    fn submission_refused(&self) {}

    /// Queue behind the other submitters (see [`admit_when_room`]); the place is kept until the
    /// result drops. Required, like `room_changed`: an implementor that forgot the queue would
    /// silently lose the FIFO the waiting relies on. A validator over no mempool returns
    /// `AdmissionTurn::default()` explicitly.
    fn admission_turn(&self, remote: bool) -> BoxFuture<'_, AdmissionTurn>;

    /// The pool's state exclusion (see [`AdmissionState`], [`admit_when_room`]): taken for one
    /// judgement-and-insert, after the place in the queue and before the ledger and the pool
    /// are read, and given up before the submitter waits for room. Required, like
    /// `admission_turn`: an implementor that forgot it would let a submitter judge a tx against
    /// a pool a ledger sync is half-way through. A validator over no pool returns
    /// `AdmissionState::default()` explicitly.
    fn admission_state(&self) -> BoxFuture<'_, AdmissionState>;

    /// A counter that moves whenever the mempool's (count, bytes) can have changed by a removal.
    /// A capacity change alone does not move it. Read BEFORE a tx is
    /// judged for admission and handed to [`room_changed`](Self::room_changed). Required, with
    /// `room_changed`: a submitter parked for room is woken only by the mempool's signal, so
    /// every implementor says where its signal comes from (a validator over no mempool never
    /// reports no room and returns `0` and `std::future::pending()`).
    fn room_version(&self) -> u64;

    /// The pool's (tx count, total bytes), read with [`room_version`](Self::room_version): a
    /// parked submitter judges its tx again only when this differs from what it parked on.
    /// Required, with `room_changed`: a validator over a real pool must return the pool's own
    /// pair, since a constant would park a submitter for good.
    fn room_size(&self) -> (usize, usize);

    /// Resolves once the mempool's room has changed since `seen`. See
    /// [`room_version`](Self::room_version).
    fn room_changed(&self, seen: u64) -> BoxFuture<'_, ()>;

    /// The mempool's Phase-2 basis generation, to be read BEFORE `validate_tx` and handed to
    /// the admission that follows it. A mempool refuses a tx validated under a generation that
    /// has since advanced (the protocol version or cost models may have changed between the
    /// validation and the insert). A validator with no mempool returns `None`: no check.
    fn admission_stamp(&self) -> Option<u64> {
        None
    }
}

/// What [`TxValidator::validate_tx_for_admission`] measured for a tx that needs the ledger to
/// measure: its reference-script bytes (`txNonDistinctRefScriptsSize`, Conway on).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MempoolCharge {
    pub ref_scripts_bytes: u64,
    /// How long the tx took to validate, which the pool keeps with it (`mmDiffTime`) and sums
    /// against `mempoolTimeoutCapacity`. Set by [`admit_when_room`] from the judgement's
    /// timing; zero when the validation was not timed.
    pub validation_time: std::time::Duration,
    /// The mempool capacity of the ledger parameters the tx was judged under (`bytes`, ex-mem,
    /// ex-steps, reference-script bytes), when the validator checked room. The insert checks
    /// the pool against it, so the tx is admitted or refused against the snapshot it was
    /// measured under and never against a capacity from other parameters.
    pub capacity: Option<JudgedCapacity>,
    /// The HFC index of the era the tx was judged in, set by [`admit_when_room`] from the
    /// judgement. The insert decodes the tx for the pool in this era and reads no era of its
    /// own: a hard fork between the judgement and the insert would otherwise put into the pool
    /// another object than the one that was judged. `None`: the validator named no era.
    pub judged_era: Option<u16>,
    /// Whether the scripts of a peer's transaction pass. The insert gives the transaction this
    /// flag, whatever it claimed. `None`: as claimed.
    pub is_valid: Option<bool>,
}

/// A mempool capacity, as [`MempoolCharge::capacity`] carries it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JudgedCapacity {
    pub bytes: u64,
    pub ex_mem: u64,
    pub ex_steps: u64,
    pub ref_scripts_bytes: u64,
}

/// The text of the `ConwayMempoolFailure` that the node's non-waiting, test-only judgement
/// (`LedgerTxValidator::validate_tx_for_mempool`) refuses a tx with when the mempool has no room. No submission
/// path sends it: cardano-node has no such rejection, it blocks the submitter until the tx fits
/// (`Mempool/Update.hs` L60-64), and the node's paths do the same ([`admit_when_room`]). Haskell
/// refuses a local client's tx with a `ConwayMempoolFailure` only for its own soft timeout
/// (L267-297, `mkMempoolApplyTxError`); that carrier, LEDGER tag 7, is the one Haskell itself
/// uses for a mempool-level refusal.
pub const MEMPOOL_FULL_TEXT: &str = "MempoolFull: the transaction does not fit in the mempool";

/// Conway's text for [`TxValidationError::AllInputsAreSpent`] (cardano-ledger 12.0.1
/// `Conway/Rules/Mempool.hs`).
pub const ALL_INPUTS_SPENT_TEXT: &str =
    "All inputs are spent. Transaction has probably already been included";

/// Transaction validation errors returned to N2C/N2N clients.
///
/// Each variant maps to a specific failure reason from the ledger validation
/// pipeline, encoded in protocol responses to inform the submitting peer.
/// This enum mirrors the full set of `dugite_ledger::validation::ValidationError`
/// variants to enable lossless error propagation from ledger → network → client.
/// Haskell's `TxOutSource`: which output a script-context translation error names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextTxOutSource {
    /// `TxOutFromInput txIn` (a spending or reference input).
    FromInput { tx_id: [u8; 32], index: u32 },
    /// `TxOutFromOutput txIx` (the n-th created output).
    FromOutput { index: u32 },
}

/// The `ConwayContextError` carried by `CollectErrors [BadTranslation ..]` (UTXOS tag 1,
/// `CollectError` tag 3), apart from `ByronTxOutInContext` and
/// `ReferenceInputsNotDisjointFromInputs`, which have their own carriers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextTranslationError {
    /// `BabbageContextError (InlineDatumsNotSupported source)`.
    InlineDatumsNotSupported(ContextTxOutSource),
    /// `CurrentTreasuryFieldNotSupported Coin`.
    CurrentTreasuryFieldNotSupported(u64),
    /// `VotingProceduresFieldNotSupported (VotingProcedures era)`; `cbor` is the
    /// transaction's own `voting_procedures` encoding.
    VotingProceduresFieldNotSupported { cbor: Vec<u8> },
    /// `ProposalProceduresFieldNotSupported (OSet (ProposalProcedure era))`; `cbor`
    /// is the transaction's own `proposal_procedures` encoding.
    ProposalProceduresFieldNotSupported { cbor: Vec<u8> },
    /// `TreasuryDonationFieldNotSupported Coin`.
    TreasuryDonationFieldNotSupported(u64),
    /// `AlonzoContextError (TimeTranslationPastHorizon Text)`. The text is a
    /// diagnostic: Haskell's wording (the rendered `PastHorizon` exception) is not
    /// reproduced.
    TimeTranslationPastHorizon(String),
    /// `BabbageContextError (ByronTxOutInContext source)`, in a sub-transaction. That of the top
    /// level is [`TxValidationError::ByronTxOutInContext`].
    ByronTxOutInContext(ContextTxOutSource),
    /// `ReferenceInputsNotDisjointFromInputs (NonEmpty TxIn)`, in a sub-transaction. That of the top
    /// level is [`TxValidationError::ReferenceInputsNotDisjointFromInputs`].
    ReferenceInputsNotDisjointFromInputs(Vec<([u8; 32], u32)>),
    /// The first of those that only Dijkstra has: `SubTxContextError TxId error`.
    SubTx { tx_id: [u8; 32], error: Box<Self> },
    /// `PointerPresentInOutput TxOutSource`.
    PointerPresentInOutput(ContextTxOutSource),
    /// `UnsupportedScriptInSubTx Language TxId`; 1 is PlutusV1.
    UnsupportedScriptInSubTx { language: u8, tx_id: [u8; 32] },
    /// `DirectDepositsNotSupported DirectDeposits`; `cbor` is the transaction's own encoding.
    DirectDepositsNotSupported { cbor: Vec<u8> },
    /// `AccountBalanceIntervalsNotSupported (AccountBalanceIntervals era)`, as above.
    AccountBalanceIntervalsNotSupported { cbor: Vec<u8> },
    /// `StartingAccountBalanceIntervalsNotSupported (AccountBalanceIntervals era)`, as above.
    StartingAccountBalanceIntervalsNotSupported { cbor: Vec<u8> },
    /// `GuardScriptHashesNotSupported (NonEmpty ScriptHash)`, in the order of the guards.
    GuardScriptHashesNotSupported(Vec<[u8; 28]>),
    /// `RequiredTopLevelGuardsNotSupported (NonEmptySet (Credential Guard))`: 0 for a key, 1 for a
    /// script, in the order of the set.
    RequiredTopLevelGuardsNotSupported(Vec<(u8, [u8; 28])>),
}

#[derive(Debug, Clone)]
pub enum TxValidationError {
    /// `UtxosFailure (CollectErrors [BadTranslation ctxError])` for the refusals of
    /// [`ContextTranslationError`]. Haskell reports at most one (translation stops at
    /// the first failing script).
    BadTranslation {
        error: ContextTranslationError,
    },
    DecodeFailed {
        reason: String,
    },
    // #1090: `LedgerStateUnavailable` was deleted. It mapped a `try_read()`
    // lock-contention failure at tx-admission time to a client-visible
    // rejection for a transaction on which no validation had run —
    // cardano-node has no give-up-if-busy path anywhere on this surface
    // (see docs/superpowers/specs/2026-08-21-tx-admission-lock-contention-design.md).
    // The admission path now WAITS for the ledger (`block_in_place` +
    // `blocking_read()`, `dugite-node/src/node/serve.rs`), so the
    // condition this variant represented can no longer arise; deleting the
    // variant makes that structural rather than merely undertested.
    NoInputs,
    /// `OutsideForecast` (Conway UTXO tag 17, where it never happens; Dijkstra 16): the end of the
    /// validity interval.
    OutsideForecast {
        slot: u64,
    },
    /// Haskell `BadInputsUTxO (NonEmptySet TxIn)`: ONE failure holding every
    /// missing input of `spend ∪ collateral ∪ reference` as `"<txid hex>#<ix>"`.
    /// The encoder sorts and deduplicates, so wire order never depends on the
    /// order a producer filled this in.
    BadInputsUTxO {
        inputs: Vec<String>,
    },
    /// `ValueNotConservedUTxO` (Conway UTXO tag 6): the whole consumed and
    /// produced `Value`s, tokens included. `inputs`/`outputs`/`fee` are the
    /// ADA-only summary kept for logs.
    ValueNotConserved {
        inputs: u64,
        outputs: u64,
        fee: u64,
        consumed: dugite_primitives::value::WideValue,
        produced: dugite_primitives::value::WideValue,
    },
    FeeTooSmall {
        minimum: u64,
        actual: u64,
    },
    OutputTooSmall {
        minimum: u64,
        actual: u64,
    },
    TxTooLarge {
        maximum: u64,
        actual: u64,
    },
    MissingRequiredSigner {
        signer: String,
    },
    MissingWitness {
        input: String,
    },
    /// The tx's whole validity interval, not only the bound that was violated, and the slot it
    /// was judged at.
    OutsideValidityInterval {
        invalid_before: Option<u64>,
        invalid_hereafter: Option<u64>,
        current_slot: u64,
    },
    /// **CATCH-ALL — do NOT give this variant a typed encoder arm.**
    ///
    /// `serve.rs` routes roughly twenty unrelated `ValidationError`s onto this
    /// one carrier (`RefScriptsSizeTooBig`, `Phase2EvalPanic`,
    /// `GovernancePreConway`, `MissingDatumWitness`, `ZeroWithdrawal`,
    /// `ScriptLockedCollateral`, …). Its only invariant is "some rejection whose
    /// reason survives as free text", so any typed wire class attached here
    /// would MISLABEL most of what flows through it — an arm that is worse than
    /// the generic fallback (#979).
    ///
    /// The genuine phase-2 script failure now has its own carrier,
    /// [`TxValidationError::Phase2ScriptsFailedUnexpectedly`].
    ScriptFailed {
        reason: String,
    },
    /// Conway `UtxosFailure (ValidationTagMismatch Phase2Valid
    /// (FailedUnexpectedly …))` — the transaction declared `is_valid = true`
    /// and its Plutus scripts then failed evaluation (#1053).
    ///
    /// This is the ONLY ledger error that means "phase-2 evaluation ran and
    /// disagreed with a `Phase2Valid` tag", so it gets a dedicated carrier
    /// rather than riding the [`TxValidationError::ScriptFailed`] catch-all —
    /// otherwise the typed wire class would also be stamped on every unrelated
    /// rejection that happens to share that variant.
    ///
    /// Haskell (`Cardano.Ledger.Alonzo.Rules.Utxos`
    /// `scriptsValidateTransition`):
    ///
    /// ```haskell
    /// Fails _ps fs ->
    ///   failBecause $
    ///     ValidationTagMismatch
    ///       (tx ^. isValidTxL)
    ///       (FailedUnexpectedly (scriptFailureToFailureDescription <$> fs))
    /// ```
    Phase2ScriptsFailedUnexpectedly {
        /// One entry per failed script — the `Text` half of each Haskell
        /// `PlutusFailure Text ByteString`. dugite raises a single aggregated
        /// message today; the field is a `Vec` because Haskell's payload is a
        /// `NonEmpty FailureDescription` and the shape must stay correct if a
        /// future evaluator reports per-script failures.
        messages: Vec<String>,
    },
    /// `UtxosFailure (CollectErrors [NoCostModel lang, ..])` (Conway UTXO tag 0,
    /// UTXOS tag 1, `CollectError` tag 2): Haskell reports at most one, for the
    /// first failing purpose in ledger order. The `Vec` mirrors the wire list;
    /// languages are dugite's tags 1..=4 (V1..V4) and the wire carries `fromEnum`
    /// (0..=3).
    CollectErrorsNoCostModel {
        languages: Vec<u8>,
    },
    /// `InsufficientCollateral DeltaCoin Coin` (Conway `ConwayUtxoPredFailure`
    /// tag 12) — `balance` is the collateral balance actually present (may be
    /// NEGATIVE if `collateral_return` over-declares), `required` is
    /// `ceil(fee * collateralPercentage / 100)`.
    ///
    /// `DeltaCoin` is `newtype DeltaCoin = DeltaCoin Integer` with a
    /// newtype-derived `EncCBOR` — a bare SIGNED CBOR integer, no array or
    /// group wrapper (oracle-verified, #1050). Field order in the Sum
    /// encoding is `DeltaCoin` (balance) then `Coin` (required), matching
    /// dugite's own N2C decoder (`n2c_client.rs` tag 12) which already reads
    /// `[balance_delta, required]` in that order.
    InsufficientCollateral {
        balance: i128,
        required: u64,
    },
    /// `NoCollateralInputs` (Conway `ConwayUtxoPredFailure` tag 19, no fields).
    NoCollateralInputs,
    TooManyCollateralInputs {
        max: u64,
        actual: u64,
    },
    /// `CollateralContainsNonADA (Value era)` (Conway `ConwayUtxoPredFailure`
    /// tag 15) — the FULL multi-asset `Value` Haskell reports (oracle-
    /// verified against `Cardano.Ledger.Babbage.Rules.Utxo`, #1050): either
    /// the raw sum of collateral-input `Value`s, or — only when the
    /// collateral inputs are ada-only but `collateral_return` itself carries
    /// tokens — the return output's own `Value`. NEVER the netted (inputs
    /// minus return) balance in the general case, so a bare `input: String`
    /// could never carry this payload.
    CollateralHasTokens {
        value: dugite_primitives::value::Value,
    },
    /// `IncorrectTotalCollateralField bal tc` (Conway UTXO tag 20): `computed` is the
    /// collateral balance itself (signed), `declared` the body's `total_collateral`.
    CollateralMismatch {
        declared: u64,
        computed: i128,
    },
    ReferenceInputOverlapsInput {
        input: String,
    },
    /// Phase-2 PlutusV3 `TxInfo` translation: `inputs ∩ reference_inputs ≠ ∅`.
    /// Wire shape: `ConwayContextError::ReferenceInputsNotDisjointFromInputs`
    /// (CBOR tag 15) surfaced as a `BadTranslation` collect-error.  Introduced
    /// by Haskell `cardano-ledger` PR #5011 at PV >= 11 for V3-only txs.
    ReferenceInputsNotDisjointFromInputs {
        inputs: Vec<String>,
    },
    /// Phase-2 PlutusV1 `TxInfo` translation: a Byron-address output on a
    /// spending input, a reference input or a created output. Wire shape:
    /// `CollectErrors [BadTranslation (ConwayContextError (BabbageContextError
    /// (ByronTxOutInContext source)))]` inside `UtxosFailure`.
    ByronTxOutInContext {
        source: ContextTxOutSource,
    },
    /// `ExUnitsTooBigUTxO` (Conway UTXO tag 14): the summed redeemer budget
    /// against `maxTxExUnits`.
    ExUnitsExceeded {
        total_mem: u64,
        total_steps: u64,
        max_mem: u64,
        max_steps: u64,
    },
    ScriptDataHashMismatch {
        /// The hash computed from the transaction, if it has anything to hash.
        expected: Option<String>,
        /// The hash that the transaction declares, if it does.
        actual: Option<String>,
    },
    DuplicateInput {
        input: String,
    },
    /// `ScriptWitnessNotValidatingUTXOW` (UTXOW tag 4) — `Set ScriptHash`.
    NativeScriptFailed {
        /// Hex-encoded 28-byte script hashes, ascending.
        script_hashes: Vec<String>,
    },
    InvalidWitnessSignature {
        vkey: String,
    },
    AuxiliaryDataHashWithoutData,
    AuxiliaryDataWithoutHash,
    BlockExUnitsExceeded {
        resource: String,
        limit: u64,
        total: u64,
    },
    OutputValueTooLarge {
        maximum: u64,
        actual: u64,
    },
    /// `OutputTooBigUTxO` (Conway `ConwayUtxoPredFailure` tag 11) —
    /// `NonEmpty (Int, Int, TxOut era)`: `(actualSize, maxValSize, txOut)` for
    /// every output whose serialised value exceeds `maxValSize`.
    ///
    /// Haskell builds the list with `foldl'` PREPENDING each offender, so it is
    /// in REVERSE sequence order (`Alonzo/Rules/Utxo.hs:438-444`); the
    /// aggregating caller must hand the triples over in that order.
    OutputTooBigUTxO {
        /// `(actual_size, max_val_size, raw_hex_cbor_of_txout)`.
        outputs: Vec<(u64, u64, String)>,
    },
    MissingRawCbor,
    MissingSlotConfig,
    MissingSpendRedeemer {
        index: u32,
    },
    RedeemerIndexOutOfRange {
        tag: String,
        index: u32,
        max: u32,
    },
    MissingInputWitness {
        credential: String,
    },
    MissingScriptWitness {
        credential: String,
    },
    MissingWithdrawalWitness {
        credential: String,
    },
    /// A certificate whose subject credential is a SCRIPT was submitted
    /// without the corresponding script witness. Encodes as Utxow tag 3
    /// `MissingScriptWitnessesUTXOW`, the same as the input and withdrawal
    /// forms — Haskell does not distinguish the three on the wire.
    /// Conway `ProposalDepositIncorrect` (ConwayGovPredFailure tag 4): a
    /// governance proposal declares a deposit that does not equal the current
    /// `govActionDeposit` parameter.
    ///
    /// The check is EXACT EQUALITY (`Mismatch 'RelEQ Coin`), not a floor —
    /// over-depositing is rejected just as firmly as under-depositing.
    ProposalDepositIncorrect {
        /// Deposit declared in the ProposalProcedure.
        declared: u64,
        /// Expected deposit from the protocol parameter.
        expected: u64,
    },
    MissingCertificateScriptWitness {
        /// Hex-encoded script hash that had no witness.
        credential: String,
    },
    MissingWithdrawalScriptWitness {
        credential: String,
    },
    MissingCertificateWitness {
        credential: String,
    },
    ValueOverflow,
    /// `ConwayWithdrawalsMissingAccounts` (Ledger tag 8), at every protocol version.
    ///
    /// One or more withdrawals reference a reward account that is not
    /// registered (or is on the wrong network). Payload mirrors the Haskell
    /// `Withdrawals` newtype, a map from reward-account-bytes (hex) to the
    /// supplied coin amount.
    WithdrawalsMissingAccounts {
        /// `(reward_account_hex, supplied_coin)` per missing account.
        missing: Vec<(String, u64)>,
    },
    /// `ConwayIncompleteWithdrawals` (Ledger tag 9), at every protocol version.
    ///
    /// Withdrawals exist but their supplied amount does not equal the
    /// registered reward-account balance. Payload mirrors the Haskell
    /// `NonEmptyMap RewardAccount (Mismatch 'RelEQ Coin)` where each
    /// mismatch encodes on the wire as `[supplied, expected]`.
    IncompleteWithdrawals {
        /// `(reward_account_hex, supplied_coin, expected_balance)` per
        /// mismatched withdrawal.
        mismatches: Vec<(String, u64, u64)>,
    },
    /// The tx body `is_valid` flag does not match the Phase-2 Plutus evaluation
    /// result.  Mirrors Haskell `ValidationTagMismatch` from
    /// `Cardano.Ledger.Conway.Rules.Utxos`.  Rejected at mempool admission to
    /// prevent BPs from ever forging blocks with is_valid-tagged txs that
    /// disagree with actual script execution (DoS class: #522).
    IsValidTagMismatch {
        declared: bool,
        evaluated: bool,
    },
    /// Conway `ConwayDRepNotRegistered` predicate failure (#546 F2): an
    /// `UnregDRep` certificate names a DRep credential that is not in the
    /// registry.  Without this rejection, a tx could credit a deposit refund
    /// for a credential that never registered.
    DRepNotRegistered {
        credential_hash: String,
    },
    /// Shelley+ `PoolMarginsInvalidPOOL` predicate failure (#546 F3): a
    /// `PoolRegistration` cert declares `margin = numerator/denominator`
    /// outside `[0, 1]` (denominator == 0 or numerator > denominator).
    PoolMarginInvalid {
        numerator: u64,
        denominator: u64,
    },

    // ── Conway GOV predicate failures (Ledger tag 3) ──────────────────────
    // These map to `ConwayLedgerPredFailure::ConwayGovFailure (ConwayGovPredFailure)`
    // in Haskell wire format.  The inner GOV pred uses its own integer tags
    // (0..18) distinct from the outer Ledger-level tags (1..9).
    /// `GovActionsDoNotExist` (GOV tag 0): one or more votes reference a
    /// `GovActionId` that is not in the active-proposal set.
    ///
    /// Each element is a hex-encoded tx-hash combined with the action index:
    /// `"<txhash>#<index>"`.
    GovActionsDoNotExist {
        action_ids: Vec<String>,
    },
    /// `InvalidPrevGovActionId` (GOV tag 8): a proposal's `prev_action_id`
    /// does not chain onto its governance purpose — it is neither that
    /// purpose's enacted root, nor an active in-flight proposal, nor (for
    /// `prev_action_id = None`) is the purpose still unrooted.
    ///
    /// Haskell fails the whole transaction here (`failBecause`), so dugite
    /// must reject at admission rather than silently drop the proposal —
    /// dropping let dugite's forge mint blocks cardano-node rejected.
    ///
    /// `action_type` is the proposal's action name, for operator diagnosis.
    ///
    /// `proposal` is the full offending `ProposalProcedure` — Haskell's
    /// `InvalidPrevGovActionId (ProposalProcedure era)` predicate payload is
    /// the ENTIRE proposal, so the LocalTxSubmission encoder needs the whole
    /// value (not just the lineage fields above) to emit a byte-exact
    /// `ConwayGovPredFailure` tag-8 frame. Boxed for the same hot-path
    /// enum-size reason as `dugite_ledger::validation::ValidationError`'s
    /// mirror variant (dugite issue #915).
    InvalidPrevGovActionId {
        action_index: u32,
        action_type: String,
        prev_action_id: Option<String>,
        proposal: Box<dugite_primitives::transaction::ProposalProcedure>,
    },
    /// One element of `MissingRedeemers`' payload: the purpose whose redeemer
    /// is absent, paired with the script hash it would have run.
    ///
    /// Haskell: `NonEmpty (PlutusPurpose AsItem era, ScriptHash)`.
    /// `AsItem` is `newtype AsItem ix it = AsItem { unAsItem :: it }` with a
    /// NEWTYPE-derived `EncCBOR`, so it encodes the ITEM ONLY — the index is a
    /// phantom type parameter and never reaches the wire. That is the whole
    /// difference from `ExtraRedeemers`, which is `AsIx` and encodes the index.
    /// Getting this backwards would produce a frame cardano-cli cannot decode.
    MissingRedeemersUTXOW {
        entries: Vec<(PlutusPurposeItem, String)>,
    },
    /// `MalformedProposal` (GOV tag 1): a `ParameterChange` proposal's
    /// `PParamsUpdate` fails `ppuWellFormed`.
    ///
    /// Haskell's payload is `MalformedProposal (GovAction era)` — the WHOLE
    /// governance action, so the encoder needs the value itself rather than a
    /// reason string. `dugite_ledger::validation::ValidationError` carries the
    /// offending proposal's INDEX (#1025), which `dugite-node` uses to look the
    /// action back up in `tx.body.proposal_procedures`; that is what makes this
    /// well-defined for a tx carrying several proposals, where a reason string
    /// alone could not say which one failed.
    ///
    /// Boxed for the same hot-path enum-size reason as
    /// `InvalidPrevGovActionId`'s payload above.
    MalformedProposalGOV {
        action: Box<dugite_primitives::transaction::GovAction>,
    },
    /// `DisallowedVoters` (GOV tag 5): a voter type is not authorised for
    /// the action type of the referenced governance action.
    ///
    /// Each element is `(<voter_hex>, "<txhash>#<index>")` where `voter_hex`
    /// is the encoded wire discriminator + credential bytes (hex), matching
    /// `Voter` CBOR wire format (disc 0-4, see `read_voter`).
    DisallowedVoters {
        /// Each `(voter_disc, credential_hex, action_id)` triple.
        violations: Vec<(u8, String, String)>,
    },
    // ── #979: typed CERT / DELEG failures ───────────────────────────────
    //
    // Nesting: Ledger 2 (ConwayCertsFailure) -> CERTS 1 (CertFailure)
    //          -> CERT 1 (DelegFailure) -> DELEG tag.
    //
    // **DELEG tags are 1-based.** `IncorrectDepositDELEG` = 1 through
    // `RefundIncorrectDELEG` = 8; there is no tag 0. GOVCERT below IS 0-based,
    // so the two cannot share a numbering assumption.
    //
    // Credentials are dugite "typed-hash32": 28-byte hash + byte 28 as the
    // key/script discriminator. Both halves are needed — Haskell's
    // `Credential` is `array(2)[disc, bstr(28)]`.
    /// `StakeKeyRegisteredDELEG` (DELEG tag 2).
    StakeKeyRegisteredDELEG {
        /// Typed-hash32 hex of the stake credential.
        credential: String,
    },
    /// `StakeKeyNotRegisteredDELEG` (DELEG tag 3).
    ///
    /// dugite distinguishes the delegation and deregistration cases
    /// internally; upstream has ONE constructor, so both map here and the
    /// extra precision is deliberately dropped rather than given a tag that
    /// does not exist.
    StakeKeyNotRegisteredDELEG {
        /// Typed-hash32 hex of the stake credential.
        credential: String,
    },
    /// `StakeKeyHasNonZeroAccountBalanceDELEG` (DELEG tag 4).
    ///
    /// The payload is the BALANCE (a `Coin`), not the credential.
    StakeKeyHasNonZeroAccountBalanceDELEG {
        /// Remaining reward balance in lovelace.
        balance: u64,
    },
    /// `DelegateeDRepNotRegisteredDELEG` (DELEG tag 5).
    DelegateeDRepNotRegisteredDELEG {
        /// Typed-hash32 hex of the DRep credential.
        credential: String,
    },
    /// `DelegateeStakePoolNotRegisteredDELEG` (DELEG tag 6).
    ///
    /// A `KeyHash StakePool` — a bare `bstr(28)`, NOT a `Credential`.
    DelegateeStakePoolNotRegisteredDELEG {
        /// Hex-encoded 28-byte pool key hash.
        pool_id: String,
    },
    /// `IncorrectDepositDELEG` (DELEG tag 1) — the **PV<=10** form.
    ///
    /// `hardforkConwayDELEGIncorrectDepositsAndRefunds` is `pvMajor > 10`, so
    /// below PV 11 an incorrect stake-key deposit *or refund* is reported
    /// through this one constructor, carrying only the SUPPLIED amount. Every
    /// real network runs PV 10 today, which makes this the only DELEG
    /// deposit/refund failure currently reachable — tags 7 and 8 below are the
    /// PV>=11 replacements.
    IncorrectDepositDELEG {
        /// The amount the certificate declared.
        supplied: u64,
    },
    /// `DepositIncorrectDELEG` (DELEG tag 7) — the **PV>=11** form.
    ///
    /// `Mismatch RelEQ Coin` written with `To` — i.e. **nested** as
    /// `array(2)[supplied, expected]`. GOVCERT writes the same type with
    /// `ToGroup`, which flattens it. Getting this backwards is what produced
    /// `DeserialiseFailure … "expected word"` on the first
    /// `ProposalDepositIncorrect` attempt.
    DepositIncorrectDELEG {
        /// Deposit the certificate declared.
        supplied: u64,
        /// Deposit the protocol parameters require.
        expected: u64,
    },
    /// `RefundIncorrectDELEG` (DELEG tag 8). Nested `Mismatch`, as tag 7.
    RefundIncorrectDELEG {
        /// Refund the certificate declared.
        supplied: u64,
        /// Refund the ledger holds for the credential.
        expected: u64,
    },

    // ── #979: typed GOVCERT failures ────────────────────────────────────
    //
    // Ledger 2 -> CERTS 1 -> CERT 3 (GovCertFailure) -> GOVCERT tag.
    // These tags ARE 0-based.
    /// `ConwayDRepAlreadyRegistered` (GOVCERT tag 0).
    ConwayDRepAlreadyRegistered {
        /// Typed-hash32 hex of the DRep credential.
        credential: String,
    },
    /// `ConwayDRepIncorrectDeposit` (GOVCERT tag 2).
    ///
    /// `ToGroup mm` — the `Mismatch` is **FLATTENED** into the constructor's
    /// own fields, unlike DELEG tags 7/8 which nest it.
    ConwayDRepIncorrectDeposit {
        /// Deposit the certificate declared.
        supplied: u64,
        /// Deposit the protocol parameters require.
        expected: u64,
    },
    /// `ConwayCommitteeHasPreviouslyResigned` (GOVCERT tag 3).
    ConwayCommitteeHasPreviouslyResigned {
        /// Typed-hash32 hex of the cold committee credential.
        credential: String,
    },
    /// `ConwayDRepIncorrectRefund` (GOVCERT tag 4). Flattened `Mismatch`.
    ConwayDRepIncorrectRefund {
        /// Refund the certificate declared.
        supplied: u64,
        /// Refund the ledger holds for the DRep.
        expected: u64,
    },
    /// `ConwayCommitteeIsUnknown` (GOVCERT tag 5).
    ConwayCommitteeIsUnknown {
        /// Typed-hash32 hex of the cold committee credential.
        credential: String,
    },

    // ── #979: typed POOL failures ───────────────────────────────────────
    //
    // Ledger 2 -> CERTS 1 -> CERT 2 (PoolFailure) -> POOL.
    //
    // `ShelleyPoolPredFailure`'s `EncCBOR` is HAND-ROLLED rather than built
    // from the `Sum` combinators, so each arm states its own `encodeListLen`
    // and splices `Mismatch` fields in individually. There is no tag 2.
    /// `StakePoolNotRegisteredOnKeyPOOL` — `array(2)[0, pool_id]`.
    ///
    /// Raised by a `PoolRetirement` certificate naming a pool ID that is
    /// not currently registered. `ShelleyPoolPredFailure` is reused
    /// UNMODIFIED in the Conway POOL rule, so this is the ONE field, a bare
    /// `KeyHash StakePool` — no `Credential` wrapper, same shape as
    /// [`Self::DelegateeStakePoolNotRegisteredDELEG`] but nested under
    /// `PoolFailure` (CERT tag 2) rather than `DelegFailure` (CERT tag 1).
    StakePoolNotRegisteredOnKeyPOOL {
        /// Hex-encoded 28-byte pool key hash.
        pool_id: String,
    },
    /// `StakePoolCostTooLowPOOL` — `array(3)[3, supplied, expected]`.
    StakePoolCostTooLowPOOL {
        /// Cost the pool registration declared.
        supplied: u64,
        /// `minPoolCost` protocol parameter.
        expected: u64,
    },
    /// `WrongNetworkPOOL` — `array(4)[4, expected, supplied, pool_id]`.
    ///
    /// Note the field order: **expected precedes supplied**, the reverse of
    /// every other `Mismatch` on this wire.
    WrongNetworkPOOL {
        /// Network the node is configured for.
        expected: u8,
        /// Network found in the pool's reward account.
        supplied: u8,
        /// Hex-encoded 28-byte pool key hash.
        pool_id: String,
    },
    /// `PoolMedataHashTooBig` — `array(3)[5, pool_id, size]`.
    PoolMedataHashTooBigPOOL {
        /// Hex-encoded 28-byte pool key hash.
        pool_id: String,
        /// Size of the offending metadata hash, in bytes.
        size: u64,
    },
    /// `VRFKeyHashAlreadyRegistered` — `array(3)[6, pool_id, vrf_key_hash]`.
    ///
    /// Pool id FIRST, then the VRF hash.
    VrfKeyHashAlreadyRegisteredPOOL {
        /// Hex-encoded 28-byte pool key hash.
        pool_id: String,
        /// Hex-encoded 32-byte VRF verification key hash.
        vrf_key_hash: String,
    },
    /// `BlsKeyInvalidProofOfPossession` — `array(3)[7, pool_id, bls_key]` (Dijkstra).
    BlsKeyInvalidProofOfPossessionPOOL {
        /// Hex-encoded 28-byte pool key hash.
        pool_id: String,
        bls_key: Box<dugite_primitives::transaction::PoolBlsKey>,
    },
    /// `BlsKeyAlreadyRegistered` — `array(3)[8, pool_id, bls_key]` (Dijkstra).
    BlsKeyAlreadyRegisteredPOOL {
        /// Hex-encoded 28-byte pool key hash.
        pool_id: String,
        bls_key: Box<dugite_primitives::transaction::PoolBlsKey>,
    },
    /// `StakePoolRetirementWrongEpochPOOL` —
    /// `array(4)[1, gt_expected, lt_supplied, lt_expected]`.
    ///
    /// Two `Mismatch`es, and the first one's `supplied` is **discarded** by
    /// the encoder (`Mismatch _ gtExpected`). Three fields, not four.
    StakePoolRetirementWrongEpochPOOL {
        /// Current epoch — the `RelGT` bound the retirement must exceed.
        gt_expected: u64,
        /// Retirement epoch the certificate declared.
        lt_supplied: u64,
        /// `current epoch + eMax` — the `RelLTEQ` bound.
        lt_expected: u64,
    },

    // ── #979: typed UTXOW failures (Ledger 1 -> UTXOW tag) ──────────────
    /// `InvalidMetadata` (UTXOW tag 8) — carries **no payload** upstream.
    InvalidMetadataUTXOW,
    /// `ExtraneousScriptWitnessesUTXOW` (UTXOW tag 9) — `Set ScriptHash`.
    ExtraneousScriptWitnessesUTXOW {
        /// Hex-encoded 28-byte script hashes.
        script_hashes: Vec<String>,
    },
    /// `UnspendableUTxONoDatumHash` (UTXOW tag 14) — `Set TxIn`.
    UnspendableUTxONoDatumHashUTXOW {
        /// `"<txhash>#<index>"` inputs.
        inputs: Vec<String>,
    },
    /// `ExtraRedeemers` (UTXOW tag 15) — `[PlutusPurpose AsIx]`, each
    /// `array(2)[purpose_tag, index]`.
    ExtraRedeemersUTXOW {
        /// `(purpose_tag, index)` pairs. Purpose tags follow the redeemer
        /// tag numbering: 0 spend, 1 mint, 2 cert, 3 reward, 4 voting,
        /// 5 proposing.
        purposes: Vec<(u8, u32)>,
    },
    /// `MalformedScriptWitnesses` (UTXOW tag 16) — `Set ScriptHash`.
    MalformedScriptWitnessesUTXOW {
        /// Hex-encoded 28-byte script hashes.
        script_hashes: Vec<String>,
    },
    /// `MalformedReferenceScripts` (UTXOW tag 17) — `Set ScriptHash`.
    MalformedReferenceScriptsUTXOW {
        /// Hex-encoded 28-byte script hashes.
        script_hashes: Vec<String>,
    },

    // ── #1025: further typed UTXOW/UTXO failures ────────────────────────
    /// `MissingRequiredDatums` (UTXOW tag 11) —
    /// `NonEmptySet DataHash` (missing) then `Set DataHash` (every datum
    /// hash present in the tx's own witness set — `Alonzo/Rules/Utxow.hs`'s
    /// `missingRequiredDatums`, a pure witness-set derivation with no
    /// ledger-state join).
    MissingRequiredDatumsUTXOW {
        /// Hex-encoded 32-byte datum hashes the tx failed to supply.
        missing: Vec<String>,
        /// Hex-encoded 32-byte datum hashes the tx's witness set DOES supply.
        provided: Vec<String>,
    },
    /// `NotAllowedSupplementalDatums` (UTXOW tag 12) —
    /// `NonEmptySet DataHash` (unneeded) then `Set DataHash` (the supplemental
    /// datums the witness set does hold that are allowed: `okSupplimentalDHs`,
    /// `Alonzo/Rules/Utxow.hs:237-245`).
    NotAllowedSupplementalDatumsUTXOW {
        /// Hex-encoded 32-byte datum hashes supplied but not needed.
        extra: Vec<String>,
        /// Hex-encoded 32-byte datum hashes supplied, not needed, and allowed.
        allowed: Vec<String>,
    },
    /// `OutputBootAddrAttrsTooBig` (UTXO tag 10) — `NonEmpty (TxOut era)`, a
    /// plain LIST (not a set) of the offending outputs' raw CBOR.
    OutputBootAddrAttrsTooBigUTXO {
        /// Raw hex-encoded CBOR of each offending `TxOut`, in tx-body order.
        outputs_raw_cbor: Vec<String>,
    },
    /// `ScriptsNotPaidUTxO` (UTXO tag 13) —
    /// `NonEmptyMap TxIn (TxOut era)`: collateral inputs at a script-locked
    /// address, paired with the TxOut they resolve to (looked up against the
    /// same UTxO view Phase-1 validation already used).
    ScriptsNotPaidUTxOUTXO {
        /// `("<txhash>#<index>", raw_hex_cbor_of_txout)` pairs.
        inputs_outputs: Vec<(String, String)>,
    },
    /// `BabbageOutputTooSmallUTxO` (Conway `ConwayUtxoPredFailure` tag 21) —
    /// `NonEmpty (TxOut era, Coin)`: every output below the era's minimum
    /// UTxO value, paired with the minimum it was required to meet. The old
    /// pre-Babbage `OutputTooSmallUTxO` (tag 9, bare `NonEmpty (TxOut era)`)
    /// is structurally unreachable on a Conway tx — this is the ONLY
    /// reachable form, so no tag-9 arm is implemented.
    ///
    /// Haskell's `EncCBOR (BabbageTxOut era)` is NOT `MemoBytes` — it
    /// re-encodes the typed `TxOut` on every failure — so dugite's own raw
    /// (or freshly re-encoded, if raw bytes were never captured) `TxOut`
    /// CBOR is byte-correct here.
    BabbageOutputTooSmallUTxO {
        /// `(raw_hex_cbor_of_txout, required_minimum_coin)` pairs, in
        /// tx-body output order.
        outputs: Vec<(String, u64)>,
    },
    /// `ZeroTreasuryWithdrawals` (GOV tag 15) — `GovAction era` (the WHOLE
    /// offending `TreasuryWithdrawals` action, not an identifier). Haskell's
    /// GOV rule raises one of these PER offending proposal in a multi-
    /// proposal tx, so this variant represents a SINGLE offender; a tx with
    /// several zero-sum withdrawal proposals produces several of these
    /// wrapped in [`TxValidationError::Multiple`].
    ZeroTreasuryWithdrawalsGOV {
        /// `(account_bytes_hex, coin)` withdrawal map entries — always all
        /// zero (that's what makes the proposal a zero-sum offender), kept
        /// here so the wire payload is byte-faithful to the real `GovAction`
        /// rather than reporting a truncated/summarized map.
        withdrawals: Vec<(String, u64)>,
        /// Hex-encoded 28-byte guardrails policy script hash, if any.
        policy_hash: Option<String>,
    },

    // ── #979: further typed GOV failures (Ledger 3 -> GOV tag) ──────────
    //
    // `AccountAddress` encodes as a byte string of the serialized account
    // address (network header byte + 28-byte credential = 29 bytes), via
    // `encCBOR . runPut . putAccountAddress`.
    /// `ProposalProcedureNetworkIdMismatch` (GOV tag 2).
    ProposalProcedureNetworkIdMismatch {
        /// Hex-encoded account address bytes of the offending return account.
        account: String,
        /// Network the node is configured for.
        network: u8,
    },
    /// `TreasuryWithdrawalsNetworkIdMismatch` (GOV tag 3).
    TreasuryWithdrawalsNetworkIdMismatch {
        /// Hex-encoded account address bytes.
        accounts: Vec<String>,
        /// Network the node is configured for.
        network: u8,
    },
    /// `ConflictingCommitteeUpdate` (GOV tag 6) —
    /// `NonEmptySet (Credential ColdCommitteeRole)`.
    ConflictingCommitteeUpdate {
        /// Typed-hash32 hex of each conflicting cold credential.
        credentials: Vec<String>,
    },
    /// `ExpirationEpochTooSmall` (GOV tag 7) —
    /// `NonEmptyMap (Credential ColdCommitteeRole) EpochNo`.
    ExpirationEpochTooSmall {
        /// `(typed-hash32 hex, expiry epoch)` per offending member.
        members: Vec<(String, u64)>,
    },
    /// `ScriptIntegrityHashMismatch` (UTXOW tag 18) — the **PV>=11** form of a
    /// script-integrity-hash mismatch (#1058).
    ///
    /// `checkScriptIntegrityHash` (cardano-ledger
    /// `eras/alonzo/impl/src/Cardano/Ledger/Alonzo/Rules/Utxow.hs`) picks the
    /// constructor by protocol version:
    ///
    /// ```haskell
    /// $ if pvMajor (pp ^. ppProtocolVersionL) < natVersion @11
    ///   then PPViewHashesDontMatch mismatch
    ///   else ScriptIntegrityHashMismatch mismatch expectedScriptIntegrity
    /// ```
    ///
    /// The two differ in BOTH tag and payload shape
    /// (`Conway/Rules/Utxow.hs`):
    ///
    /// ```haskell
    /// PPViewHashesDontMatch       mm  -> Sum … 13 !> ToGroup mm
    /// ScriptIntegrityHashMismatch x y -> Sum … 18 !> To x !> To y
    /// ```
    ///
    /// so tag 13 FLATTENS the `Mismatch` into the constructor array while tag 18
    /// carries it as a self-contained `array(2)` plus a SECOND field. dugite
    /// emitted tag 13 at every PV, which is wrong on preview/PV11 — the #978
    /// inversion (there, only the unreachable PV>=11 arms existed).
    ///
    /// `expected_bytes` is Haskell's `originalBytes <$> scriptIntegrity`: the
    /// script-integrity **preimage**, not a hash: `None` where there is nothing to hash.
    ScriptIntegrityHashMismatchUTXOW {
        /// Hex-encoded hash the transaction body declared, if any.
        supplied: Option<String>,
        /// Hex-encoded hash recomputed from the script context, if any.
        expected: Option<String>,
        /// The script-integrity preimage. Its `Debug`, and so the `Display` of this error, tells
        /// the length only.
        expected_bytes: Option<dugite_primitives::transaction::ScriptIntegrityBytes>,
    },
    /// `HardForkApplyTxErrWrongEra` — the submitted transaction's era does not
    /// match the ledger's current era (#1047).
    ///
    /// This is NOT a ledger predicate failure and does NOT share their wire
    /// shape. `ApplyTxErr` for the HFC is
    /// `Either (MismatchEraInfo xs) (OneEraApplyTxErr xs)`, and
    /// `encodeEitherMismatch` (ouroboros-consensus
    /// `HardFork/Combinator/Serialisation/Common.hs`) branches on the `Either`:
    ///
    /// ```haskell
    /// (HardForkNodeToClientEnabled{}, Right a) ->
    ///   mconcat [ Enc.encodeListLen 1, enc a ]
    /// (HardForkNodeToClientEnabled{}, Left (MismatchEraInfo err)) ->
    ///   mconcat
    ///     [ Enc.encodeListLen 2
    ///     , encodeNS (hpure (fn encodeName)) era1
    ///     , encodeNS (hpure (fn (encodeName . getLedgerEraInfo))) era2
    ///     ]
    ///   where (era1, era2) = Match.mismatchToNS err
    /// ```
    ///
    /// So the normal case is `array(1)[…]` — which is what every other variant
    /// in this enum produces — and the wrong-era case is a top-level
    /// **`array(2)`** of two `encodeNS` values. `encodeNS` is
    /// `array(2)[word8 index, value]`, and `encodeName` is
    /// `Serialise.encode . singleEraName`, i.e. a CBOR **text** string.
    ///
    /// Field order is pinned by `mkEraMismatch`
    /// (`HardFork/Combinator/AcrossEras.hs`), whose
    /// `Mismatch SingleEraInfo LedgerEraInfo` gives `SingleEraInfo` = the
    /// TRANSACTION's era and `LedgerEraInfo` = the LEDGER's era, and by
    /// `encodeEitherMismatch` emitting `era1` (SingleEraInfo) first. Getting
    /// this order backwards would mislabel the reply exactly as #1051's spurious
    /// Set tag made one undecodable.
    ///
    /// `singleEraName = T.pack (L.eraName @era)` (`ShelleyHFC.hs`), i.e.
    /// cardano-ledger's era name: "Byron", "Shelley", …, "Conway", "Dijkstra".
    HardForkApplyTxErrWrongEra {
        /// HFC index of the era the client declared for its transaction.
        tx_era_index: u8,
        /// Era name for the transaction's era (Haskell `SingleEraInfo`).
        tx_era_name: String,
        /// HFC index of the ledger's current era.
        ledger_era_index: u8,
        /// Era name for the ledger's era (Haskell `LedgerEraInfo`).
        ledger_era_name: String,
    },
    /// `DisallowedProposalDuringBootstrap` (GOV tag 12) —
    /// `DisallowedProposalDuringBootstrap (ProposalProcedure era)`.
    ///
    /// At PV9 only `ParameterChange` / `HardForkInitiation` / `InfoAction` may
    /// be PROPOSED (Haskell `checkBootstrapProposal`, step 1 of
    /// `processProposal`). dugite had only the symmetric VOTE-side restriction
    /// below, so a bootstrap-disallowed proposal was accepted where
    /// cardano-node rejects it (#1026).
    ///
    /// One-field payload carrying the ENTIRE proposal, exactly like
    /// [`TxValidationError::InvalidPrevGovActionId`]'s tag 8 — so the encoder
    /// re-encodes it with `dugite_serialization::encode_proposal_procedure`, the
    /// same function that builds proposals into tx bodies for signing, keeping
    /// both paths byte-identical by construction. Boxed for the same hot-path
    /// enum-size reason.
    DisallowedProposalDuringBootstrap {
        action_index: u32,
        action_type: String,
        proposal: Box<dugite_primitives::transaction::ProposalProcedure>,
    },
    /// `DisallowedVotesDuringBootstrap` (GOV tag 13) —
    /// `NonEmpty (Voter, GovActionId)`.
    DisallowedVotesDuringBootstrap {
        /// `(voter_disc, credential_hex, "<txhash>#<index>")` triples, the
        /// same shape as [`TxValidationError::DisallowedVoters`].
        violations: Vec<(u8, String, String)>,
    },
    /// `TreasuryWithdrawalReturnAccountsDoNotExist` (GOV tag 17) —
    /// `NonEmpty AccountAddress`.
    TreasuryWithdrawalReturnAccountsDoNotExist {
        /// Hex-encoded account address bytes.
        accounts: Vec<String>,
    },
    /// `InvalidGuardrailsScriptHash` (GOV tag 11) — two
    /// `StrictMaybe ScriptHash` values: the hash in the proposal, then the
    /// current constitution's.
    InvalidGuardrailsScriptHash {
        /// Hex-encoded 28-byte script hash from the proposal, if any.
        got: Option<String>,
        /// Hex-encoded 28-byte script hash of the constitution, if any.
        expected: Option<String>,
    },

    /// `ConflictingMetadataHash` (UTXOW tag 7).
    ///
    /// `ToGroup mm` — FLATTENED. `Mismatch { mismatchSupplied = mdh,
    /// mismatchExpected = hashTxAuxData md' }`, i.e. the hash the body
    /// DECLARED comes first and the recomputed one second.
    ConflictingMetadataHashUTXOW {
        /// Hex-encoded auxiliary-data hash declared in the transaction body.
        supplied: String,
        /// Hex-encoded hash recomputed over the auxiliary data.
        expected: String,
    },
    /// `WrongNetworkInTxBody` (Conway UTXO tag 16) —
    /// `ToGroup (swapMismatch mm)`: FLATTENED and SWAPPED, so
    /// `array(3)[16, expected, supplied]`.
    WrongNetworkInTxBody {
        /// Network the ledger is configured for (`mismatchExpected`).
        expected: u8,
        /// Network declared in the transaction body (`mismatchSupplied`).
        supplied: u8,
    },
    /// `WrongNetwork` (UTXO tag 7) — `Network` then `Set Addr`.
    ///
    /// The network field is the EXPECTED one; the set holds the offending
    /// addresses. There is no "actual network" field on this wire.
    WrongNetworkInOutput {
        /// Network the node is configured for.
        expected: u8,
        /// Hex-encoded raw address bytes of every offending output.
        addresses: Vec<String>,
    },
    /// `WrongNetworkWithdrawal` (UTXO tag 8) — `Network` then
    /// `Set RewardAccount`.
    WrongNetworkWithdrawal {
        /// Network the node is configured for.
        expected: u8,
        /// Hex-encoded reward-account bytes of every offending withdrawal.
        accounts: Vec<String>,
    },

    // ── #979: Ledger-level ──────────────────────────────────────────────
    /// `ConwayWdrlNotDelegatedToDRep` (Ledger tag 4) —
    /// `NonEmpty (KeyHash Staking)`.
    ///
    /// A bare `bstr(28)` per element, **not** a `Credential`: there is no
    /// discriminator on this wire.
    WdrlNotDelegatedToDRep {
        /// Hex-encoded 28-byte staking key hashes.
        key_hashes: Vec<String>,
    },
    /// `ConwayTreasuryValueMismatch` (Ledger tag 5).
    ///
    /// `Sum (… . unswapMismatch) 5 !> ToGroup (swapMismatch mm)` — flattened
    /// AND swapped, so the wire order is `expected` then `supplied`. Upstream
    /// flags this in a comment of its own: "The serialisation order is in
    /// reverse".
    TreasuryValueMismatch {
        /// Treasury value the transaction declared.
        supplied: u64,
        /// Treasury value the ledger holds.
        expected: u64,
    },

    /// `VotersDoNotExist` (GOV tag 14): a voter is not in the corresponding
    /// credential registry (DRep map, pool map, CC hot-key map).
    VotersDoNotExist {
        /// Each `(voter_disc, credential_hex)` pair.
        voters: Vec<(u8, String)>,
    },
    /// `VotingOnExpiredGovAction` (GOV tag 9): a vote targets an action
    /// whose `expiresAfterEpoch` has already passed.
    ///
    /// Elements mirror `DisallowedVoters`: `(voter_disc, credential_hex, action_id)`.
    VotingOnExpiredGovAction {
        expired_votes: Vec<(u8, String, String)>,
    },
    /// `ProposalReturnAccountDoesNotExist` (GOV tag 16): a proposal's
    /// `return_addr` names a stake credential that is not registered.
    ///
    /// Each element is the hex-encoded raw reward-address bytes.
    ProposalReturnAccountDoesNotExist {
        bad_addrs: Vec<String>,
    },
    /// `UnelectedCommitteeVoters` (GOV tag 18): at PV >= 11, a
    /// Constitutional Committee vote's hot credential is not backed by
    /// an elected (non-resigned, non-expired) cold credential.
    ///
    /// Each element is `(disc, credential_hex)` matching Credential CBOR
    /// wire format (0=key, 1=script).
    UnelectedCommitteeVoters {
        hot_credentials: Vec<(u8, String)>,
    },

    /// `ConwayTxRefScriptsSizeTooBig (Mismatch RelLTEQ Int)` (Conway LEDGER tag 6): the
    /// reference scripts of the spent and referenced inputs add up past
    /// `maxRefScriptSizePerTx`.
    ConwayTxRefScriptsSizeTooBig {
        maximum: u64,
        actual: u64,
    },
    /// `ProposalCantFollow (StrictMaybe GovPurposeId) (Mismatch RelGT ProtVer)` (Conway
    /// GOV tag 10): a `HardForkInitiation` whose target version cannot follow the
    /// version of the action it points at.
    ProposalCantFollowGOV {
        /// `"<txid hex>#<ix>"` of the `prev_action_id`, `None` for `SNothing`.
        prev_action_id: Option<String>,
        /// The proposal's target `(major, minor)` (`mismatchSupplied`).
        supplied: (u64, u64),
        /// The version it must follow (`mismatchExpected`).
        expected: (u64, u64),
    },
    /// `InvalidWitnessesUTXOW (NonEmpty (VKey Witness))` (Conway UTXOW tag 1):
    /// ONE failure holding every verification key whose witness signature does
    /// not verify, as 64-hex-digit raw Ed25519 keys in Haskell's report order
    /// (the vkey witnesses by key hash, then the bootstrap witnesses by their
    /// address-root hash). Never empty.
    InvalidWitnessesUTXOW {
        vkeys: Vec<String>,
    },
    /// `MissingVKeyWitnessesUTXOW (NonEmptySet (KeyHash Witness))` (Conway UTXOW
    /// tag 2): ONE failure holding every key hash needed (inputs, collateral,
    /// withdrawals, certificates, votes, required signers) and not provided, as
    /// 56-hex-digit hashes. The encoder sorts and deduplicates.
    MissingVKeyWitnessesUTXOW {
        key_hashes: Vec<String>,
    },
    /// `MissingScriptWitnessesUTXOW (NonEmptySet ScriptHash)` (Conway UTXOW tag
    /// 3): ONE failure holding every needed script hash that is not provided.
    MissingScriptWitnessesUTXOW {
        script_hashes: Vec<String>,
    },
    /// `MissingTxBodyMetadataHash TxAuxDataHash` (UTXOW tag 5): the transaction
    /// carries auxiliary data and its body names no hash. The payload is the
    /// hash of the auxiliary data (`hashTxAuxData`), as 64 hex digits.
    MissingTxBodyMetadataHashUTXOW {
        hash: String,
    },
    /// `MissingTxMetadata TxAuxDataHash` (UTXOW tag 6): the body names an
    /// auxiliary-data hash and the transaction carries no auxiliary data. The
    /// payload is the hash the body declares, as 64 hex digits.
    MissingTxMetadataUTXOW {
        hash: String,
    },

    /// `ConwayMempoolFailure Text` (LEDGER tag 7) with Haskell's OWN text: a
    /// mempool-only refusal (`Conway/Rules/Mempool.hs`), as opposed to the generic
    /// fallback dugite sends for a failure it could not type. In Dijkstra it is `MempoolFailure
    /// Text` (MEMPOOL tag 2), which only the mempool's soft timeout raises.
    ConwayMempoolFailure {
        text: String,
    },

    /// No spending input of the tx is in the UTxO: Dijkstra's `AllInputsAreSpent` (MEMPOOL tag 3),
    /// without a field. Conway has no constructor for it and sends a `ConwayMempoolFailure` with
    /// [`ALL_INPUTS_SPENT_TEXT`].
    AllInputsAreSpent,

    /// A failure of Dijkstra's ENTITIES about accounts that Conway has no constructor for
    /// (cardano-ledger 12.0.1 `Dijkstra/Rules/Entities.hs`).
    DijkstraEntities {
        /// The constructor.
        rule: &'static str,
        /// The node's network, in the failures of addresses of another: `[tag, network, set]`.
        /// Without it the failure is a map, `[tag, {account => value}]`.
        network: Option<u8>,
        /// The address and the encoded value of the map (empty in a set), in hex.
        accounts: Vec<(String, String)>,
    },
    /// Dijkstra's UTXOW `MissingRequiredGuards` (19) and `MalformedGuardDatums` (20).
    DijkstraGuards {
        /// The constructor.
        rule: &'static str,
        /// 0 for a key, 1 for a script, and the hash, in the order of the set.
        guards: Vec<(u8, [u8; 28])>,
    },
    /// Dijkstra's UTXO `PtrPresentInCollateralReturn` (22), with the encoded output in hex.
    PtrPresentInCollateralReturn {
        output_raw_cbor: String,
    },
    /// Dijkstra's UTXO `ValueNotConservedInLegacyMode` (23).
    ValueNotConservedInLegacyMode {
        consumed: dugite_primitives::value::WideValue,
        produced: dugite_primitives::value::WideValue,
    },

    /// Multiple validation errors collected.
    Multiple(Vec<TxValidationError>),
    /// Catch-all for other validation failures.
    Other(String),
}

/// The ITEM half of a `PlutusPurpose AsItem` — the value the missing redeemer
/// would have been executed for.
///
/// `ConwayPlutusPurpose` (cardano-ledger `Conway/Scripts.hs`) has an
/// `EncCBORGroup` instance with `listLen _ = 2`, so each purpose encodes as
/// `array(2)[tag, item]` with these constructor tags:
///
/// | Constructor        | Tag | Item                |
/// |--------------------|-----|---------------------|
/// | `ConwaySpending`   | 0   | `TxIn`              |
/// | `ConwayMinting`    | 1   | `PolicyID`          |
/// | `ConwayCertifying` | 2   | `TxCert era`        |
/// | `ConwayWithdrawing`| 3   | `AccountAddress`    |
/// | `ConwayVoting`     | 4   | `Voter`             |
/// | `ConwayProposing`  | 5   | `ProposalProcedure` |
///
/// `Spending` is raised by the spend half of the missing-redeemer check
/// (`MissingSpendRedeemer`): the item is the `TxIn` the script input spends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlutusPurposeItem {
    /// Tag 0 — the spent `TxIn`, `"<txid hex>#<index>"`.
    Spending { tx_in: String },
    /// Tag 1 — the `PolicyID`, which for a minting purpose IS the script hash.
    Minting { policy_id: String },
    /// Tag 2 — the whole certificate.
    Certifying(Box<dugite_primitives::transaction::Certificate>),
    /// Tag 3 — the 29-byte reward account, hex.
    Withdrawing { account: String },
    /// Tag 4 — the voter.
    Voting(Box<dugite_primitives::transaction::Voter>),
    /// Tag 5 — the whole proposal procedure.
    Proposing(Box<dugite_primitives::transaction::ProposalProcedure>),
}

impl std::fmt::Display for TxValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for TxValidationError {}

/// Provides UTxO lookups for LocalStateQuery protocol responses.
///
/// The node crate implements this over its UTxO store so that the network layer
/// can answer UTxO queries from N2C clients without depending on ledger internals.
/// The chain point an LSQ acquisition pinned, threaded into every UTxO query
/// so its answer comes from the same ledger state as every other query in that
/// acquisition (#1068).
///
/// An acquisition is a point-in-time view by construction upstream:
/// `ouroboros-consensus` resolves `MsgAcquire` to one `ExtLedgerState` and runs
/// `answerQuery` against it, with no live side-channel for any query. dugite
/// pins a `NodeStateSnapshot` for everything else but read the LIVE ledger for
/// UTxO, so one `MsgAcquire..MsgRelease` session could answer from two ledger
/// points — the UTxO set from the current tip and everything else from a
/// snapshot up to one block older.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UtxoViewPoint {
    /// The acquisition pinned the origin of the chain.
    Origin,
    /// The acquisition pinned a specific block.
    Specific {
        /// Slot number of the pinned block.
        slot: u64,
        /// Header hash of the pinned block.
        hash: [u8; 32],
    },
}

/// Serves UTxO lookups for an LSQ acquisition.
///
/// Every method takes the acquisition's pinned point and returns `None` when it
/// cannot honour it — the caller turns that into a query error rather than
/// silently answering from a different ledger point, which is the defect
/// (#1068) this signature exists to make inexpressible. The point is a required
/// parameter, not a defaulted one, so an implementation cannot quietly ignore
/// it the way `_state: &NodeStateSnapshot` did.
pub trait UtxoQueryProvider: Send + Sync {
    /// Look up all UTxOs at a given address (raw address bytes), as of `at`.
    fn utxos_at_address_bytes(
        &self,
        addr_bytes: &[u8],
        at: &UtxoViewPoint,
    ) -> Option<Vec<UtxoSnapshot>>;

    /// Look up the UTxOs at every address of a set, as of `at`, stopping once more than
    /// `limit` entries have been gathered (the caller treats `len > limit` as too large).
    ///
    /// The default asks `utxos_at_address_bytes` per address; an implementation that has to
    /// take a lock or build an undo plan per query should override it to do that once.
    fn utxos_at_addresses_bytes(
        &self,
        addrs: &[Vec<u8>],
        at: &UtxoViewPoint,
        limit: usize,
    ) -> Option<Vec<UtxoSnapshot>> {
        let mut all = Vec::new();
        for addr in addrs {
            all.extend(self.utxos_at_address_bytes(addr, at)?);
            if all.len() > limit {
                break;
            }
        }
        Some(all)
    }

    /// Look up UTxOs by specific transaction inputs (tx_hash, output_index),
    /// as of `at`. Default returns empty — override if the store supports it.
    fn utxos_by_tx_inputs(
        &self,
        _inputs: &[(Vec<u8>, u32)],
        _at: &UtxoViewPoint,
    ) -> Option<Vec<UtxoSnapshot>> {
        Some(vec![])
    }

    /// This provider for one query, which gives up waiting once `abandoned` is set: the
    /// client has left, or the node stops. `None`, the default, if the provider never
    /// waits; the query then uses the provider itself.
    fn for_query(
        &self,
        _abandoned: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Option<std::sync::Arc<dyn UtxoQueryProvider>> {
        None
    }

    /// Return the entire UTxO set (GetUTxOWhole) as of `at`.
    /// Default returns empty — override if the store supports it.
    fn utxos_all(&self, _at: &UtxoViewPoint) -> Option<Vec<UtxoSnapshot>> {
        Some(vec![])
    }

    /// Give every UTxO as of `at` to `emit`, one at a time, in ascending order of
    /// `(tx_hash, output_index)`: the order of the reply's map (`Ord TxIn`). `emit`
    /// answers whether it wants the next one; after `false` it is not called again.
    /// `None` as for the other lookups.
    ///
    /// The default collects [`Self::utxos_all`] and sorts it. A provider over a large set
    /// overrides this so that the set is never held in memory as a whole.
    fn utxos_all_in_order(
        &self,
        at: &UtxoViewPoint,
        emit: &mut dyn FnMut(UtxoSnapshot) -> bool,
    ) -> Option<()> {
        let mut all = self.utxos_all(at)?;
        all.sort_by(|a, b| {
            (a.tx_hash.as_slice(), a.output_index).cmp(&(b.tx_hash.as_slice(), b.output_index))
        });
        for utxo in all {
            if !emit(utxo) {
                break;
            }
        }
        Some(())
    }
}

/// A single asset within a multi-asset value: `(asset_name, quantity)`.
pub type AssetEntry = (Vec<u8>, u64);

/// A policy group within a multi-asset value: `(policy_id, assets)`.
pub type PolicyAssets = (Vec<u8>, Vec<AssetEntry>);

/// Multi-asset snapshot: `[(policy_id, [(asset_name, quantity)])]`.
pub type MultiAssetSnapshot = Vec<PolicyAssets>;

/// UTxO snapshot for query responses, containing all fields needed for CBOR encoding.
///
/// Field names match the old API to minimize node integration churn.
#[derive(Debug, Clone)]
pub struct UtxoSnapshot {
    /// Transaction hash (raw bytes, typically 32 bytes).
    pub tx_hash: Vec<u8>,
    /// Output index within the transaction.
    pub output_index: u32,
    /// Address bytes (raw Cardano address encoding).
    pub address_bytes: Vec<u8>,
    /// Lovelace value at this output.
    pub lovelace: u64,
    /// Multi-asset values: `[(policy_id, [(asset_name, quantity)])]`.
    pub multi_asset: MultiAssetSnapshot,
    /// Optional datum hash (32 bytes).
    ///
    /// Set when the output uses `OutputDatum::DatumHash`. Mutually exclusive
    /// with `inline_datum`.
    pub datum_hash: Option<Vec<u8>>,
    /// Optional **inline** datum, as the verbatim CBOR bytes of the
    /// `PlutusData` value (CIP-32 / Babbage+).
    ///
    /// Emitted as CBOR map key 2 with the inline-datum variant:
    ///   `2: [1, tag(24) bstr(inline_datum_cbor)]`
    ///
    /// Per the Conway CDDL `datum_option = [0, $hash32] // [1, data]` where
    /// `data = #6.24(bytes .cbor data)` — the integer discriminator selects
    /// between hashed and inline.
    ///
    /// `TransactionOutput.raw_cbor` is `#[serde(skip)]` so re-encoding from
    /// the in-memory `PlutusData` after an LSM round-trip can mutate the
    /// bytes (canonical-vs-non-canonical, map ordering). We carry the
    /// preserved CBOR here directly so the N2C query path emits the exact
    /// bytes cardano-cli's auto-balance evaluator needs to reconstruct the
    /// `ScriptContext.txInfoOutputs` datum field bit-for-bit. Without this
    /// field cardano-cli silently underestimates `ex_units` for any tx
    /// that spends an inline-datum UTxO, and dugite-forged blocks are
    /// rejected by cardano-node with `ValidationTagMismatch (IsValid True)
    /// (FailedUnexpectedly (PlutusFailure …))`.
    pub inline_datum: Option<Vec<u8>>,
    /// Reference script attached to this output (CIP-33 / Babbage+).
    ///
    /// Emitted as CBOR map key 3 in PostAlonzo output encoding:
    ///   `3: tag(24) bstr(encode_script_ref(script_ref))`
    ///
    /// `TransactionOutput.raw_cbor` is `#[serde(skip)]` so it does NOT survive
    /// LSM round-trips; we carry the structured `ScriptRef` here instead so that
    /// the N2C query encoder can reconstruct the correct CBOR even after a store
    /// round-trip.
    pub script_ref: Option<dugite_primitives::transaction::ScriptRef>,
}

/// Metrics bridge for connection events.
///
/// Implemented by the node layer to bridge protocol-level events to the
/// Prometheus metrics system (e.g. `peers_connected` gauge).
pub trait ConnectionMetrics: Send + Sync + 'static {
    /// Called when a new peer connection is established.
    fn on_connect(&self);
    /// Called when a peer connection is closed.
    fn on_disconnect(&self);
    /// Called when a connection-level error occurs.
    fn on_error(&self, label: &str);
}

// ─── Convenience re-exports ───
// Key types re-exported at crate root for ergonomic imports.

pub use protocol::blockfetch::client::BlockFetchClient;
pub use protocol::blockfetch::decision::BlockFetchDecision;
pub use protocol::chainsync::client::{ChainSyncEvent, PipelinedChainSyncClient};
pub use protocol::chainsync::jumping::{
    bisect_midpoint, EraParams as CsjEraParams, JumpInstruction, JumpState, JumperState,
    PeerJumpState, TransitionError as CsjTransitionError,
};
pub use protocol::keepalive::client::{KeepAliveClient, DEFAULT_KEEPALIVE_INTERVAL};
pub use protocol::keepalive::server::KeepAliveServer;
pub use protocol::local_state_query::server::QueryHandler;
pub use protocol::peersharing::client::PeerSharingClient;
pub use protocol::txsubmission::client::{TxSource, TxSubmissionClient, TxWindow};
pub use protocol::txsubmission::server::TxSubmissionServer;
pub use protocol::txsubmission::{TxAdmission, TxIdAndSize};

pub use peer::manager::{PeerInfo, PeerManager, PeerSource, PeerState, PEER_LATENCY_DEFAULT_MS};
pub use peer::{Governor, GovernorConfig, PeerTargets};

pub use connection::{ConnectionState, NewConnectionLimit};

pub use mux::channel::MuxChannel;
pub use mux::{Direction, Mux};

pub use bearer::tcp::TcpBearer;
pub use bearer::unix::UnixBearer;

pub use handshake::n2c::N2CVersionData;
pub use handshake::n2n::N2NVersionData;
pub use n2c_client::{N2CClient, TipResult};
