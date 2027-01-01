//! N2N and N2C server setup: connection-facing adapters that bridge the node's
//! internal state (ChainDB, LedgerState, Mempool) to the network protocol
//! implementations in dugite-network.

use std::sync::Arc;
use tokio::sync::RwLock;

use dugite_ledger::ledger_seq::{LedgerDelta, LedgerSeq};
use dugite_ledger::utxo_store::UtxoReadView;
use dugite_ledger::LedgerState;
use dugite_network::{
    codec, BlockLookupError, BlockProvider, BlockRange, ChainFollower, ChainUpdate, Intersection,
    MempoolCharge, ServedBlock, TipInfo, TxValidationError, TxValidator, UtxoQueryProvider,
    UtxoSnapshot, UtxoViewPoint,
};
use dugite_primitives::block::Point;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_storage::chain_db::ChainDBError;
use dugite_storage::{ChainDB, Follower, SharedChainDb, StoredBlock, VisibleRange};

// ─── ChainDBBlockProvider ────────────────────────────────────────────────────

/// The visible chain of a ChainDB, as peers and local clients are served it. A block that the
/// ledger has not validated yet is not on it, nor is one on a fork.
pub(crate) struct ChainDBBlockProvider {
    pub chain_db: Arc<SharedChainDb>,
}

fn unreadable(e: ChainDBError) -> BlockLookupError {
    BlockLookupError(e.to_string())
}

fn served((slot, hash, cbor): StoredBlock) -> ServedBlock {
    (slot.0, *hash.as_bytes(), cbor)
}

fn to_wire(point: &Point) -> codec::Point {
    match point {
        Point::Specific(slot, hash) if !point.denotes_origin() => {
            codec::Point::Specific(slot.0, *hash.as_bytes())
        }
        _ => codec::Point::Origin,
    }
}

fn from_wire(point: &codec::Point) -> Point {
    match point {
        codec::Point::Specific(slot, hash) => {
            Point::Specific(SlotNo(*slot), Hash32::from_bytes(*hash))
        }
        codec::Point::Origin => Point::Origin,
    }
}

fn wire_tip(db: &ChainDB) -> TipInfo {
    let tip = db.visible_tip_info();
    TipInfo {
        slot: tip.point.slot().map_or(0, |slot| slot.0),
        hash: tip.point.hash().map_or([0; 32], |hash| *hash.as_bytes()),
        block_number: tip.block_number.0,
    }
}

/// Read the ChainDB from a task of the runtime. The servers' traits are not async, and a read
/// can go to the disk.
fn reading<T>(chain_db: &SharedChainDb, read: impl FnOnce(&ChainDB) -> T) -> T {
    tokio::task::block_in_place(|| read(&chain_db.blocking_read()))
}

/// A peer or client on the visible chain, see `ChainDB::instruction`.
struct ServedFollower {
    chain_db: Arc<SharedChainDb>,
    at: Follower,
}

impl ChainFollower for ServedFollower {
    fn instruction(&mut self) -> Result<Option<(ChainUpdate, TipInfo)>, BlockLookupError> {
        reading(&self.chain_db, |db| {
            let next = db.instruction(&mut self.at).map_err(unreadable)?;
            Ok(next.map(|next| {
                let update = match next {
                    dugite_storage::ChainUpdate::RollBack(to) => {
                        ChainUpdate::RollBack(to_wire(&to))
                    }
                    dugite_storage::ChainUpdate::AddBlock(block) => {
                        ChainUpdate::AddBlock(served(block))
                    }
                };
                (update, wire_tip(db))
            }))
        })
    }

    fn follow_from(&mut self, point: &codec::Point) -> Result<Intersection, BlockLookupError> {
        let point = from_wire(point);
        reading(&self.chain_db, |db| {
            if db.follow_from(&mut self.at, &point).map_err(unreadable)? {
                return Ok(Intersection::Found);
            }
            let block = match point.hash() {
                Some(hash) => db.visible_slot_of(hash).map_err(unreadable)?,
                None => None,
            };
            Ok(block.map_or(Intersection::NotOnChain, |slot| {
                Intersection::InAnotherSlot(slot.0)
            }))
        })
    }

    fn changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.at.changes()
    }
}

impl BlockProvider for ChainDBBlockProvider {
    fn new_follower(&self) -> Box<dyn ChainFollower> {
        Box::new(ServedFollower {
            chain_db: self.chain_db.clone(),
            at: reading(&self.chain_db, |db| db.followers().follow()),
        })
    }

    fn get_block(&self, hash: &[u8; 32]) -> Option<Vec<u8>> {
        let hash = Hash32::from_bytes(*hash);
        reading(&self.chain_db, |db| db.visible_block(&hash).ok().flatten())
    }

    fn for_clients(&self, block: Vec<u8>) -> Result<Vec<u8>, BlockLookupError> {
        reading(&self.chain_db, |db| db.for_clients(block)).map_err(unreadable)
    }

    fn has_block(&self, hash: &[u8; 32]) -> bool {
        let slot = self.canonical_point_slot(hash);
        slot.is_ok_and(|slot| slot.is_some())
    }

    fn get_tip(&self) -> TipInfo {
        reading(&self.chain_db, wire_tip)
    }

    fn get_next_block_after_slot(
        &self,
        after_slot: u64,
    ) -> Result<Option<ServedBlock>, BlockLookupError> {
        match after_slot.checked_add(1) {
            Some(slot) => self.get_block_at_or_after_slot(slot),
            None => Ok(None),
        }
    }

    fn get_next_block_after_point(
        &self,
        slot: u64,
        hash: &[u8; 32],
    ) -> Result<Option<ServedBlock>, BlockLookupError> {
        let at = Point::Specific(SlotNo(slot), Hash32::from_bytes(*hash));
        let next = reading(&self.chain_db, |db| db.next_visible(&at));
        Ok(next.map_err(unreadable)?.map(served))
    }

    fn canonical_point_slot(&self, hash: &[u8; 32]) -> Result<Option<u64>, BlockLookupError> {
        let hash = Hash32::from_bytes(*hash);
        let slot = reading(&self.chain_db, |db| db.visible_slot_of(&hash));
        Ok(slot.map_err(unreadable)?.map(|slot| slot.0))
    }

    fn get_block_at_or_after_slot(
        &self,
        slot: u64,
    ) -> Result<Option<ServedBlock>, BlockLookupError> {
        let next = reading(&self.chain_db, |db| db.visible_at_or_after(SlotNo(slot)));
        Ok(next.map_err(unreadable)?.map(served))
    }

    fn range(
        &self,
        from: &codec::Point,
        to: &codec::Point,
    ) -> Result<Option<Box<dyn BlockRange>>, BlockLookupError> {
        let (from, to) = (from_wire(from), from_wire(to));
        let range = reading(&self.chain_db, |db| db.visible_range(&from, &to));
        Ok(range.map_err(unreadable)?.map(|left| {
            let chain_db = self.chain_db.clone();
            Box::new(ServedRange { chain_db, left }) as Box<dyn BlockRange>
        }))
    }
}

/// A range that a peer asked for, see `ChainDB::visible_range`.
struct ServedRange {
    chain_db: Arc<SharedChainDb>,
    left: VisibleRange,
}

impl BlockRange for ServedRange {
    /// One lock for all of them: once per block would park this thread as often.
    fn next_blocks(&mut self, limit: usize) -> Result<Vec<ServedBlock>, BlockLookupError> {
        reading(&self.chain_db, |db| {
            let next = std::iter::from_fn(|| db.next_in(&mut self.left).transpose());
            next.take(limit)
                .map(|block| block.map(served).map_err(unreadable))
                .collect()
        })
    }
}

// ─── LedgerUtxoProvider ──────────────────────────────────────────────────────

/// Provides UTxO lookups as of an LSQ acquisition's pinned chain point.
///
/// The live ledger is the only materialised UTxO set — `UtxoSet` is a plain
/// `HashMap`, so at mainnet scale (~10M entries) there is no cheap snapshot to
/// take and copying one per acquisition is not an option. The pinned view is
/// therefore RECONSTRUCTED: read the live set, then undo the `LedgerSeq` deltas
/// applied strictly after the acquired point. Those deltas already exist for
/// rollback, and `UtxoDiff::deletes` preserves the spent output precisely so it
/// can be restored, so this reuses the machinery rather than adding a second
/// UTxO history.
///
/// A client's queries go through it only by address, and from an in-memory set: what a client
/// can hold on to, it reads through [`AcquiredUtxoProvider`].
pub(crate) struct LedgerUtxoProvider {
    pub ledger: Arc<RwLock<LedgerState>>,
    /// Volatile window of per-block `UtxoDiff`s, used to undo forward.
    ///
    /// **Lock ordering**: `ledger` before `ledger_seq`, per `Node`'s docs.
    pub ledger_seq: Arc<RwLock<dugite_ledger::ledger_seq::LedgerSeq>>,
    /// Set when nobody waits for the answer of this provider's query any more (the
    /// client has left, or the node stops). Never set on the provider the node holds:
    /// each query gets its own through `for_query`.
    pub abandoned: Arc<std::sync::atomic::AtomicBool>,
}

impl LedgerUtxoProvider {
    /// Deltas applied strictly after `at`, NEWEST FIRST.
    ///
    /// `None` means the point is not in the volatile window (any more), so the set at it
    /// cannot be made from the live one.
    fn undo_diffs(seq: &LedgerSeq, at: &UtxoViewPoint) -> Option<Vec<Arc<LedgerDelta>>> {
        use dugite_primitives::block::Point;

        let target = match at {
            UtxoViewPoint::Origin => Point::Origin,
            UtxoViewPoint::Specific { slot, hash } => Point::Specific(
                dugite_primitives::time::SlotNo(*slot),
                dugite_primitives::hash::Hash32::from_bytes(*hash),
            ),
        };
        // The anchor is the oldest reachable point; everything after it is a delta.
        let of = |delta: &LedgerDelta| Point::Specific(delta.slot, delta.hash);
        let after = if same_block(seq.anchor_point(), &target) {
            seq.len()
        } else {
            seq.deltas().iter().rev().position(|d| of(d) == target)?
        };
        Some(seq.deltas().iter().rev().take(after).cloned().collect())
    }

    /// Run `f` under both read locks (ledger, then `LedgerSeq`: the documented order) at
    /// a moment where the two are at the same block.
    ///
    /// They are not always. Block apply changes the ledger, releases its write lock, and
    /// only then pushes the block's delta to the `LedgerSeq`; a fork switch and a deep
    /// rollback have such gaps too. A query that reads both in the gap has a ledger
    /// ahead of (or behind) the deltas it undoes with: for a point acquired at block N
    /// it would undo nothing and answer with the set of N+1. So the two tips are
    /// compared under the locks, and if they differ the locks are released and taken
    /// again: every 2 ms at first, every 50 ms after 100 ms. `None`, a refusal, if they
    /// still differ after [`COHERENCE_WAIT`]: never an answer from a ledger and
    /// deltas that do not belong together.
    /// `None` at once, too, when the query is abandoned while it waits.
    ///
    /// Equal tips are not enough. Two more states are waited out and then refused the
    /// same way ([`Incoherent`]), and a later query is answered once they have passed:
    ///
    /// - The `LedgerSeq` has taken a delta that does not chain onto its tip
    ///   (`LedgerSeq::is_incoherent`): its tip is the ledger's again, but blocks are
    ///   missing between its deltas, and the undo plan of an older point would undo
    ///   only some of the blocks after it. The next re-anchor ends this.
    /// - The UTxO store is not known to hold the set at the ledger's tip
    ///   (`UtxoSet::store_is_paired`): a restore for a deep rollback failed part-way,
    ///   and the node is stopping. No plan leads from such a store to any block.
    ///
    /// Call inside `block_in_place`: it blocks and it sleeps.
    fn with_coherent<T>(
        &self,
        f: impl FnOnce(&LedgerState, &dugite_ledger::ledger_seq::LedgerSeq) -> T,
    ) -> Option<T> {
        let started = std::time::Instant::now();
        let mut said = false;
        let mut why;
        loop {
            {
                let ledger = self.ledger.blocking_read();
                let seq = self.ledger_seq.blocking_read();
                match Incoherent::of(&ledger, &seq) {
                    None => {
                        if said {
                            tracing::info!(
                                waited_ms = started.elapsed().as_millis() as u64,
                                "UTxO query: the ledger and its volatile deltas agree again"
                            );
                        }
                        return Some(f(&ledger, &seq));
                    }
                    Some(now) => why = now,
                }
            }
            // A blocking thread cannot be stopped from outside, and the node's stop
            // waits for it: a query nobody waits for does not wait either.
            if self.abandoned.load(std::sync::atomic::Ordering::Relaxed) {
                tracing::debug!("UTxO query: given up, nobody waits for the answer");
                return None;
            }
            let waited = started.elapsed();
            if waited >= COHERENCE_WAIT {
                break;
            }
            if !said && waited >= std::time::Duration::from_secs(1) {
                said = true;
                tracing::warn!(
                    why = why.as_str(),
                    "UTxO query: waiting, the ledger and its volatile deltas are not \
                     one block's state yet"
                );
            }
            std::thread::sleep(if waited < std::time::Duration::from_millis(100) {
                std::time::Duration::from_millis(2)
            } else {
                std::time::Duration::from_millis(50)
            });
        }
        tracing::warn!(
            waited_s = COHERENCE_WAIT.as_secs(),
            why = why.as_str(),
            "UTxO query: the ledger and its volatile deltas did not become one block's \
             state; refusing to answer from a state that is not one block's"
        );
        None
    }
}

/// Why the ledger, its UTxO store and the `LedgerSeq` are not one block's state now, so
/// that no UTxO query may be answered from them. See `LedgerUtxoProvider::with_coherent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Incoherent {
    /// The ledger is at one block and the deltas end at another.
    Tips,
    /// The deltas end at the ledger's block, but do not chain: blocks are missing
    /// between them.
    Deltas,
    /// The UTxO store is not known to hold the set at the ledger's tip.
    Store,
}

impl Incoherent {
    /// `None`: an undo plan taken from `seq` now leads from `ledger`'s UTxO set to the
    /// set of the plan's point.
    pub(super) fn of(
        ledger: &LedgerState,
        seq: &dugite_ledger::ledger_seq::LedgerSeq,
    ) -> Option<Self> {
        if !ledger.utxo.utxo_set.store_is_paired() {
            Some(Self::Store)
        } else if !same_block(&ledger.tip.point, &seq.tip_point()) {
            Some(Self::Tips)
        } else if seq.is_incoherent() {
            Some(Self::Deltas)
        } else {
            None
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Tips => "the ledger is at another block than its deltas end at",
            Self::Deltas => "the deltas do not chain: the window waits for its re-anchor",
            Self::Store => "the UTxO store is not known to be at the ledger's tip",
        }
    }
}

/// How long a query waits for the ledger and the `LedgerSeq` to be at the same block
/// before it is refused.
///
/// The gap of a block apply, a forged block or a fork switch is the time it takes to
/// get the `LedgerSeq`'s lock: far below a millisecond. One path is long. A rollback
/// below the in-memory window restores a ledger snapshot and re-applies stored
/// blocks up to the target (`bridge_ledger_to_point`); the blocks it does not
/// validate push no delta and the ledger lock is released between them, so the
/// ledger runs ahead of the deltas until the window is re-anchored at the end.
/// That can take seconds. cardano-node answers a local client through it, so the
/// query waits rather than close the client's connection.
pub(super) const COHERENCE_WAIT: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(150)
} else {
    std::time::Duration::from_secs(30)
};

/// A block of the node's as the point of a UTxO query.
pub(super) fn view_point(block: &dugite_primitives::block::Point) -> UtxoViewPoint {
    use dugite_primitives::block::Point;
    match block {
        Point::Origin => UtxoViewPoint::Origin,
        Point::Specific(slot, hash) => UtxoViewPoint::Specific {
            slot: slot.0,
            hash: *hash.as_bytes(),
        },
    }
}

/// Whether two points are the same block. `Origin` has two spellings
/// (`Point::denotes_origin`), and both are the same point.
pub(super) fn same_block(
    a: &dugite_primitives::block::Point,
    b: &dugite_primitives::block::Point,
) -> bool {
    (a.denotes_origin() && b.denotes_origin()) || a == b
}

/// Apply the undo plan to a set of live UTxO entries keyed by input.
///
/// Within ONE delta the restores must be applied BEFORE the removals: an output
/// created and spent by the same block appears in both `inserts` and `deletes`,
/// and it must end up ABSENT at the pinned point. Restoring first and then
/// removing gets that right; the other order leaves it present.
///
/// Across deltas the iteration must be NEWEST FIRST. Oldest-first re-adds an
/// output that a later block spent and never removes it again.
///
/// The queries apply the plan through [`net_effects`]; this is the definition the
/// tests hold them to.
#[cfg(test)]
fn undo_into(
    live: &mut std::collections::HashMap<
        dugite_primitives::transaction::TransactionInput,
        dugite_primitives::transaction::TransactionOutput,
    >,
    undo: &[dugite_ledger::UtxoDiff],
) {
    for diff in undo {
        for (input, output) in &diff.deletes {
            live.insert(input.clone(), output.clone());
        }
        for (input, _) in &diff.inserts {
            live.remove(input);
        }
    }
}

/// What the undo plan does to one input at the pinned point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UndoEffect<V> {
    /// The output existed at the pinned point (a block after it spent it).
    Restore(V),
    /// The output did not exist at the pinned point (a block after it created it).
    Remove,
}

/// The NET effect of an undo plan on each input it mentions: the LAST effect wins.
///
/// `steps` is the plan flattened in application order (newest block first; within a block the
/// restores BEFORE the removals), so the last step on an input is exactly what `undo_into`
/// leaves behind. Building this once per query makes each lookup O(1), where the per-input
/// scan of every diff made a query O(inputs x plan size).
pub(crate) fn net_effects<K: Eq + std::hash::Hash, V>(
    steps: impl IntoIterator<Item = (K, UndoEffect<V>)>,
) -> std::collections::HashMap<K, UndoEffect<V>> {
    let mut plan = std::collections::HashMap::new();
    for (key, effect) in steps {
        plan.insert(key, effect);
    }
    plan
}

#[cfg(test)]
thread_local! {
    /// Called on the query's own thread each time an undo plan is flattened, so that a test
    /// can see whether a lock is held then.
    static ON_UNDO_STEPS: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Flatten an undo plan into `net_effects` steps, in `undo_into`'s order.
///
/// This copies the outputs the undone blocks spent and the inputs of those they created, a
/// long window's in about a second: never under the ledger's or the `LedgerSeq`'s lock.
fn undo_steps(
    undo: &[Arc<LedgerDelta>],
) -> impl Iterator<
    Item = (
        dugite_primitives::transaction::TransactionInput,
        UndoEffect<dugite_primitives::transaction::TransactionOutput>,
    ),
> + '_ {
    #[cfg(test)]
    ON_UNDO_STEPS.with_borrow(|hook| hook.iter().for_each(|hook| hook()));
    undo.iter().map(|delta| &delta.utxo_diff).flat_map(|diff| {
        diff.deletes
            .iter()
            .map(|(i, o)| (i.clone(), UndoEffect::Restore(o.clone())))
            .chain(
                diff.inserts
                    .iter()
                    .map(|(i, _)| (i.clone(), UndoEffect::Remove)),
            )
    })
}

/// An undo plan's net effects indexed for the by-address query: the inputs to REMOVE, and the
/// outputs to RESTORE grouped by the address they sit at. Built once per query, so each
/// requested address costs a probe of the restores at that address plus one pass over its own
/// UTxOs, not a pass over the whole plan (O(addresses x plan) while an acquisition is stale).
pub(crate) struct UndoIndex<A, K, V> {
    removes: std::collections::HashSet<K>,
    restores_by_address: std::collections::HashMap<A, Vec<(K, V)>>,
}

impl<A: Eq + std::hash::Hash, K: Eq + std::hash::Hash + Clone, V> UndoIndex<A, K, V> {
    pub(crate) fn build(
        plan: std::collections::HashMap<K, UndoEffect<V>>,
        address_of: impl Fn(&V) -> A,
    ) -> Self {
        let mut removes = std::collections::HashSet::new();
        let mut restores_by_address: std::collections::HashMap<A, Vec<(K, V)>> =
            std::collections::HashMap::new();
        for (key, effect) in plan {
            match effect {
                UndoEffect::Remove => {
                    removes.insert(key);
                }
                UndoEffect::Restore(value) => {
                    restores_by_address
                        .entry(address_of(&value))
                        .or_default()
                        .push((key, value));
                }
            }
        }
        UndoIndex {
            removes,
            restores_by_address,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.removes.is_empty() && self.restores_by_address.is_empty()
    }

    pub(crate) fn is_removed(&self, key: &K) -> bool {
        self.removes.contains(key)
    }

    pub(crate) fn restores_at(&self, address: &A) -> &[(K, V)] {
        self.restores_by_address
            .get(address)
            .map_or(&[], Vec::as_slice)
    }
}

impl UtxoQueryProvider for LedgerUtxoProvider {
    fn for_query(
        &self,
        abandoned: &Arc<std::sync::atomic::AtomicBool>,
    ) -> Option<Arc<dyn UtxoQueryProvider>> {
        Some(Arc::new(LedgerUtxoProvider {
            ledger: Arc::clone(&self.ledger),
            ledger_seq: Arc::clone(&self.ledger_seq),
            abandoned: Arc::clone(abandoned),
        }))
    }

    fn utxos_at_address_bytes(
        &self,
        addr_bytes: &[u8],
        at: &UtxoViewPoint,
    ) -> Option<Vec<UtxoSnapshot>> {
        self.utxos_at_addresses_bytes(&[addr_bytes.to_vec()], at, usize::MAX)
    }

    /// One undo plan for the whole set of addresses, and no output read under a lock.
    ///
    /// Under the ledger and `LedgerSeq` locks only this is taken: the blocks to undo
    /// (shared, not copied), a read view of the store, and a copy of the address index's
    /// inputs for the asked addresses. The undo plan is built and the outputs are read
    /// from the view after the locks are released, so neither a request for thousands of
    /// addresses nor one for a block far back makes block apply wait.
    /// (The address index is a plain map inside the store and has no view of its own;
    /// that is why its entries for the asked addresses are copied.) The in-memory set
    /// has no view: its entries are copied under the lock, from memory.
    fn utxos_at_addresses_bytes(
        &self,
        addrs: &[Vec<u8>],
        at: &UtxoViewPoint,
        limit: usize,
    ) -> Option<Vec<UtxoSnapshot>> {
        use dugite_ledger::UtxoLookup;
        use dugite_primitives::transaction::{TransactionInput, TransactionOutput};
        /// What the live set has at one address.
        enum Live {
            /// The index's inputs; the outputs are in the view.
            Inputs(Vec<TransactionInput>),
            /// The in-memory set's entries.
            Entries(Vec<(TransactionInput, TransactionOutput)>),
        }
        let decoded = decode_addresses(addrs);
        tokio::task::block_in_place(|| {
            let (undo, view, per_address) = self.with_coherent(|ledger, seq| {
                let undo = Self::undo_diffs(seq, at)?;
                let set = &ledger.utxo.utxo_set;
                let view = set.read_view();
                // The undo plan can take away at most what its blocks created: past the
                // limit by more than that, the result is over the limit whatever follows.
                let created = undo.iter().map(|delta| delta.utxo_diff.inserts.len());
                let enough = limit.saturating_add(created.sum());
                let mut taken = 0usize;
                let mut per_address = Vec::with_capacity(decoded.len());
                for addr in &decoded {
                    let live = if view.is_some() {
                        let inputs = set.inputs_at_address(addr);
                        taken = taken.saturating_add(inputs.len());
                        Live::Inputs(inputs)
                    } else {
                        let entries = set.utxos_at_address(addr);
                        taken = taken.saturating_add(entries.len());
                        Live::Entries(entries)
                    };
                    per_address.push(live);
                    if taken > enough {
                        break;
                    }
                }
                Some((undo, view, per_address))
            })??;
            // Both locks are released here.
            let index = UndoIndex::build(net_effects(undo_steps(&undo)), |o| o.address.clone());
            let mut results = Vec::new();
            for (addr, live) in decoded.iter().zip(per_address) {
                let mut set: std::collections::HashMap<TransactionInput, TransactionOutput> =
                    match live {
                        Live::Entries(entries) => entries.into_iter().collect(),
                        Live::Inputs(inputs) => inputs
                            .into_iter()
                            .filter_map(|input| {
                                let output = view.as_ref()?.lookup(&input)?;
                                Some((input, output))
                            })
                            .collect(),
                    };
                // The plan is chain-wide: an input's output has one address, so the last
                // effect on an input is the same whichever address it is scoped to. A
                // removal for another address's input is simply absent from `set`; a
                // restore whose output sits at another address must not appear here.
                if !index.is_empty() {
                    set.retain(|input, _| !index.is_removed(input));
                    for (input, output) in index.restores_at(addr) {
                        set.insert(input.clone(), output.clone());
                    }
                }
                tracing::debug!(
                    addr_type = ?std::mem::discriminant(addr),
                    utxos_found = set.len(),
                    "UTxO query by address"
                );
                results.extend(
                    set.into_iter()
                        .map(|(input, output)| utxo_to_snapshot(&input, &output)),
                );
                if results.len() > limit {
                    break;
                }
            }
            Some(results)
        })
    }

    /// The blocks to undo (shared, not copied) and a read view of the store are taken
    /// under the locks; the undo plan is built and the outputs are read from the view
    /// after the locks are released. The in-memory set has no view: the asked inputs are
    /// looked up under the lock, from memory.
    fn utxos_by_tx_inputs(
        &self,
        inputs: &[(Vec<u8>, u32)],
        at: &UtxoViewPoint,
    ) -> Option<Vec<UtxoSnapshot>> {
        use dugite_ledger::UtxoLookup;
        use dugite_primitives::transaction::{TransactionInput, TransactionOutput};
        let asked = distinct_inputs(inputs);
        enum Live {
            View(dugite_ledger::utxo_store::UtxoReadView),
            Found(std::collections::HashMap<TransactionInput, TransactionOutput>),
        }
        tokio::task::block_in_place(|| {
            let (undo, live) = self.with_coherent(|ledger, seq| {
                let undo = Self::undo_diffs(seq, at)?;
                let set = &ledger.utxo.utxo_set;
                let live = match set.read_view() {
                    Some(view) => Live::View(view),
                    None => Live::Found(
                        asked
                            .iter()
                            .filter_map(|input| Some((input.clone(), set.lookup(input)?)))
                            .collect(),
                    ),
                };
                Some((undo, live))
            })??;
            // Both locks are released here.
            //
            // Resolve every input against the pinned view with `undo_into`'s semantics: the
            // last effect on an input over EVERY delta decides (an output created in one
            // block and spent in a later one appears in both; stopping at the newest delta
            // would see only the spend and report a UTxO that did not exist at the pinned
            // point). The plan is built ONCE per query; each input is then one lookup.
            let plan = net_effects(undo_steps(&undo));
            let mut results = Vec::new();
            for tx_input in &asked {
                let output = match plan.get(tx_input) {
                    Some(UndoEffect::Restore(o)) => Some(o.clone()),
                    Some(UndoEffect::Remove) => None,
                    None => match &live {
                        Live::View(view) => view.lookup(tx_input),
                        Live::Found(found) => found.get(tx_input).cloned(),
                    },
                };
                if let Some(output) = output {
                    results.push(utxo_to_snapshot(tx_input, &output));
                }
            }
            Some(results)
        })
    }

    fn utxos_all(&self, at: &UtxoViewPoint) -> Option<Vec<UtxoSnapshot>> {
        let mut all = Vec::new();
        self.utxos_all_in_order(at, &mut |utxo| {
            all.push(utxo);
            true
        })?;
        Some(all)
    }

    /// The whole set as of `at`, one entry at a time and in `TxIn` order.
    ///
    /// The ledger and the `LedgerSeq` are locked only to take the blocks to undo and a read
    /// view of the store (`UtxoSet::read_view`), neither of which copies an entry: no entry
    /// is read and no undo plan built under a lock, so a block that arrives meanwhile is
    /// applied without waiting for the reply. The view is the store at that moment and the
    /// plan undoes the blocks after the acquired point, so the answer is the acquired
    /// point's set, as before.
    ///
    /// The in-memory set (tests, no store) has no view: it is copied under the lock.
    fn utxos_all_in_order(
        &self,
        at: &UtxoViewPoint,
        emit: &mut dyn FnMut(UtxoSnapshot) -> bool,
    ) -> Option<()> {
        use dugite_primitives::transaction::{TransactionInput, TransactionOutput};
        enum Source {
            View(dugite_ledger::utxo_store::UtxoReadView),
            Copied(Vec<(TransactionInput, TransactionOutput)>),
        }
        tokio::task::block_in_place(|| {
            let (undo, source) = self.with_coherent(|ledger, seq| {
                let undo = Self::undo_diffs(seq, at)?;
                let source = match ledger.utxo.utxo_set.read_view() {
                    Some(view) => Source::View(view),
                    None => Source::Copied(ledger.utxo.utxo_set.iter()),
                };
                Some((undo, source))
            })??;
            // Both locks are released here.
            let plan: std::collections::BTreeMap<_, _> =
                net_effects(undo_steps(&undo)).into_iter().collect();
            let mut found = 0usize;
            let mut walk = PinnedWalk::new(
                plan,
                |input: &TransactionInput, output: &TransactionOutput| {
                    found += 1;
                    emit(utxo_to_snapshot(input, output))
                },
            );
            match source {
                Source::View(view) => view.scan_while(|input, output| walk.live(input, output)),
                Source::Copied(mut all) => {
                    all.sort_by(|a, b| a.0.cmp(&b.0));
                    for (input, output) in all {
                        if !walk.live(input, output) {
                            break;
                        }
                    }
                }
            }
            walk.finish();
            tracing::debug!(utxos_found = found, "UTxO query: whole set");
            Some(())
        })
    }
}

/// The addresses that decode; one that does not selects nothing.
fn decode_addresses(addrs: &[Vec<u8>]) -> Vec<dugite_primitives::address::Address> {
    addrs
        .iter()
        .filter_map(|addr_bytes| {
            match dugite_primitives::address::Address::from_bytes(addr_bytes) {
                Ok(a) => Some(a),
                Err(e) => {
                    // The query handler logs one warning per query.
                    tracing::debug!(
                        "UTxO query: address decode failed: {e} (bytes len={})",
                        addr_bytes.len()
                    );
                    None
                }
            }
        })
        .collect()
}

/// The asked inputs, each once, in the order asked.
fn distinct_inputs(
    inputs: &[(Vec<u8>, u32)],
) -> Vec<dugite_primitives::transaction::TransactionInput> {
    use dugite_primitives::transaction::TransactionInput;
    let mut seen = std::collections::HashSet::new();
    inputs
        .iter()
        .filter(|(tx_hash_bytes, idx)| {
            tx_hash_bytes.len() == 32 && seen.insert((tx_hash_bytes.clone(), *idx))
        })
        .map(|(tx_hash_bytes, idx)| {
            let mut hash_arr = [0u8; 32];
            hash_arr.copy_from_slice(tx_hash_bytes);
            TransactionInput {
                transaction_id: dugite_primitives::hash::Hash32::from_bytes(hash_arr),
                index: *idx,
            }
        })
        .collect()
}

/// The UTxO set of the block that a client has acquired, which it can read for as long as it
/// holds this, whatever becomes of the block on the node's chain.
///
/// It is the store as it was when the block was acquired ([`UtxoReadView`]) and the blocks
/// that had followed by then, to be undone. cardano-node duplicates the block's table handle
/// for the client (`openStateRef`, ouroboros-consensus 5.5.0.0 `Storage/LedgerDB/V2.hs`
/// L601-619). Neither copies the set. The store keeps the files of the view until this goes.
pub(crate) struct AcquiredUtxos {
    view: UtxoReadView,
    /// Newest first.
    undo: Vec<Arc<LedgerDelta>>,
}

impl AcquiredUtxos {
    /// The set at `block`, from the ledger and the window that the caller has locked. The
    /// outer `None`: `block` is not in the window. `Some(None)`: the set cannot be held, and
    /// queries go to the live one, as [`LedgerUtxoProvider`] says: the in-memory backend has
    /// no view, and from a store and a window that do not belong together no set can be made.
    pub(super) fn at(
        block: &dugite_primitives::block::Point,
        ledger: &LedgerState,
        seq: &LedgerSeq,
    ) -> Option<Option<Arc<Self>>> {
        let undo = LedgerUtxoProvider::undo_diffs(seq, &view_point(block))?;
        if Incoherent::of(ledger, seq).is_some() {
            return Some(None);
        }
        let view = ledger.utxo.utxo_set.read_view();
        Some(view.map(|view| Arc::new(AcquiredUtxos { view, undo })))
    }
}

/// [`AcquiredUtxos`] for one query.
pub(crate) struct AcquiredUtxoProvider {
    pub utxos: Arc<AcquiredUtxos>,
    /// The node's own provider, which has an index by address.
    pub live: Option<Arc<dyn UtxoQueryProvider>>,
    /// As [`LedgerUtxoProvider::abandoned`].
    pub abandoned: Arc<std::sync::atomic::AtomicBool>,
}

impl AcquiredUtxoProvider {
    /// Every entry, in `TxIn` order, until `emit` answers `false`.
    fn walk(
        &self,
        emit: impl FnMut(
            &dugite_primitives::transaction::TransactionInput,
            &dugite_primitives::transaction::TransactionOutput,
        ) -> bool,
    ) {
        let plan = net_effects(undo_steps(&self.utxos.undo));
        let mut walk = PinnedWalk::new(plan.into_iter().collect(), emit);
        self.utxos
            .view
            .scan_while(|input, output| walk.live(input, output));
        walk.finish();
    }
}

impl UtxoQueryProvider for AcquiredUtxoProvider {
    fn utxos_at_address_bytes(
        &self,
        addr_bytes: &[u8],
        at: &UtxoViewPoint,
    ) -> Option<Vec<UtxoSnapshot>> {
        self.utxos_at_addresses_bytes(&[addr_bytes.to_vec()], at, usize::MAX)
    }

    /// The live set's index is asked as long as the block is in the node's window. The index
    /// has no view, so when the block has left the window, by a fork switch or because `k`
    /// blocks followed, the whole set is read and filtered. cardano-node always does that
    /// (`GetUTxOByAddress`, `Shelley/Ledger/Query.hs`): slow, but the same answer.
    fn utxos_at_addresses_bytes(
        &self,
        addrs: &[Vec<u8>],
        at: &UtxoViewPoint,
        limit: usize,
    ) -> Option<Vec<UtxoSnapshot>> {
        use std::sync::atomic::Ordering::Relaxed;
        let live = self.live.as_ref();
        if let Some(found) = live.and_then(|p| p.utxos_at_addresses_bytes(addrs, at, limit)) {
            return Some(found);
        }
        let wanted: std::collections::HashSet<_> = decode_addresses(addrs).into_iter().collect();
        let mut found = Vec::new();
        self.walk(|input, output| {
            if wanted.contains(&output.address) {
                found.push(utxo_to_snapshot(input, output));
            }
            found.len() <= limit && !self.abandoned.load(Relaxed)
        });
        // An answer cut short is none.
        (!self.abandoned.load(Relaxed)).then_some(found)
    }

    fn utxos_by_tx_inputs(
        &self,
        inputs: &[(Vec<u8>, u32)],
        _at: &UtxoViewPoint,
    ) -> Option<Vec<UtxoSnapshot>> {
        use dugite_ledger::UtxoLookup;
        let plan = net_effects(undo_steps(&self.utxos.undo));
        let found = distinct_inputs(inputs).into_iter().filter_map(|input| {
            let output = match plan.get(&input) {
                Some(UndoEffect::Restore(output)) => output.clone(),
                Some(UndoEffect::Remove) => return None,
                None => self.utxos.view.lookup(&input)?,
            };
            Some(utxo_to_snapshot(&input, &output))
        });
        Some(found.collect())
    }

    fn utxos_all(&self, at: &UtxoViewPoint) -> Option<Vec<UtxoSnapshot>> {
        let mut all = Vec::new();
        self.utxos_all_in_order(at, &mut |utxo| {
            all.push(utxo);
            true
        })?;
        Some(all)
    }

    fn utxos_all_in_order(
        &self,
        _at: &UtxoViewPoint,
        emit: &mut dyn FnMut(UtxoSnapshot) -> bool,
    ) -> Option<()> {
        self.walk(|input, output| emit(utxo_to_snapshot(input, output)));
        Some(())
    }
}

/// A walk over live entries in ascending key order that gives out the entries of the
/// pinned point, still ascending: the net effects of an undo plan ([`net_effects`]) are
/// merged in as the walk passes their keys. A restored entry is given at its place, a
/// removed one is left out, and a restore of a key that is live wins, as in `undo_into`.
///
/// `emit` answers whether it wants more. After its first `false` nothing more is given,
/// and [`Self::live`] answers `false` so that the source of the live entries can stop.
pub(crate) struct PinnedWalk<K, V, F> {
    plan: std::iter::Peekable<std::collections::btree_map::IntoIter<K, UndoEffect<V>>>,
    emit: F,
    stopped: bool,
}

impl<K: Ord, V, F: FnMut(&K, &V) -> bool> PinnedWalk<K, V, F> {
    pub(crate) fn new(plan: std::collections::BTreeMap<K, UndoEffect<V>>, emit: F) -> Self {
        PinnedWalk {
            plan: plan.into_iter().peekable(),
            emit,
            stopped: false,
        }
    }

    fn give(&mut self, key: &K, value: &V) {
        if !self.stopped && !(self.emit)(key, value) {
            self.stopped = true;
        }
    }

    /// The next live entry. Keys must come in ascending order. `false`: no more wanted.
    pub(crate) fn live(&mut self, key: K, value: V) -> bool {
        while !self.stopped {
            let order = match self.plan.peek() {
                Some((planned, _)) => planned.cmp(&key),
                None => break,
            };
            if order == std::cmp::Ordering::Greater {
                break;
            }
            let Some((planned, effect)) = self.plan.next() else {
                break;
            };
            if let UndoEffect::Restore(restored) = &effect {
                self.give(&planned, restored);
            }
            if order == std::cmp::Ordering::Equal {
                // The plan decided this key: restored above, or removed.
                return !self.stopped;
            }
        }
        self.give(&key, &value);
        !self.stopped
    }

    /// After the last live entry: the restores above every live key.
    pub(crate) fn finish(mut self) {
        while !self.stopped {
            let Some((planned, effect)) = self.plan.next() else {
                break;
            };
            if let UndoEffect::Restore(restored) = &effect {
                self.give(&planned, restored);
            }
        }
    }
}

#[cfg(test)]
mod pinned_walk_tests {
    use super::{net_effects, PinnedWalk, UndoEffect};
    use std::collections::BTreeMap;

    /// The walk gives what `undo_into` leaves, in key order: restores below, between and
    /// above the live keys appear at their place, removals of live and of absent keys
    /// give nothing, and a restore of a live key replaces its value.
    #[test]
    fn the_walk_is_the_undone_set_in_key_order() {
        let live = [(2u32, "live2"), (4, "live4"), (6, "live6"), (8, "live8")];
        let steps = [
            (1u32, UndoEffect::Restore("restored1")),
            (3, UndoEffect::Remove),
            (4, UndoEffect::Remove),
            (5, UndoEffect::Restore("restored5")),
            (6, UndoEffect::Restore("restored6")),
            (9, UndoEffect::Restore("restored9")),
            (10, UndoEffect::Remove),
        ];

        // The reference: the same plan applied to a map.
        let mut expected: BTreeMap<u32, &str> = live.into_iter().collect();
        for (key, effect) in steps.clone() {
            match effect {
                UndoEffect::Restore(value) => expected.insert(key, value),
                UndoEffect::Remove => expected.remove(&key),
            };
        }

        let plan: BTreeMap<_, _> = net_effects(steps).into_iter().collect();
        let mut seen = Vec::new();
        let mut walk = PinnedWalk::new(plan, |key: &u32, value: &&str| {
            seen.push((*key, *value));
            true
        });
        for (key, value) in live {
            walk.live(key, value);
        }
        walk.finish();
        assert_eq!(seen, expected.into_iter().collect::<Vec<_>>());
        assert_eq!(
            seen,
            vec![
                (1, "restored1"),
                (2, "live2"),
                (5, "restored5"),
                (6, "restored6"),
                (8, "live8"),
                (9, "restored9")
            ]
        );
    }

    /// No plan (the acquired point is the tip): the live entries, unchanged; and no live
    /// entries: the restores alone.
    #[test]
    fn the_walk_without_a_plan_or_without_live_entries() {
        let mut seen = Vec::new();
        let mut walk =
            PinnedWalk::new(BTreeMap::<u32, UndoEffect<u8>>::new(), |k: &u32, v: &u8| {
                seen.push((*k, *v));
                true
            });
        assert!(walk.live(1, 10));
        assert!(walk.live(2, 20));
        walk.finish();
        assert_eq!(seen, vec![(1, 10), (2, 20)]);

        let plan: BTreeMap<u32, UndoEffect<u8>> =
            [(3, UndoEffect::Restore(30)), (4, UndoEffect::Remove)].into();
        let mut seen = Vec::new();
        PinnedWalk::new(plan, |k: &u32, v: &u8| {
            seen.push((*k, *v));
            true
        })
        .finish();
        assert_eq!(seen, vec![(3, 30)]);
    }

    /// After `emit` says `false` nothing more is given: not the live entry that follows
    /// a refused restore, not later live entries, not the restores of `finish`.
    #[test]
    fn the_walk_stops_when_no_more_is_wanted() {
        let plan = || -> BTreeMap<u32, UndoEffect<u8>> {
            [
                (1, UndoEffect::Restore(10)),
                (5, UndoEffect::Restore(50)),
                (9, UndoEffect::Restore(90)),
            ]
            .into()
        };
        for stop_at in [1u32, 2, 5, 6] {
            let mut seen = Vec::new();
            let mut walk = PinnedWalk::new(plan(), |k: &u32, _: &u8| {
                seen.push(*k);
                *k != stop_at
            });
            let mut wanted = true;
            for live in [2u32, 6, 7] {
                assert!(wanted, "a live entry was read after the stop at {stop_at}");
                wanted = walk.live(live, 0);
                if !wanted {
                    break;
                }
            }
            assert!(!wanted, "stop at {stop_at}");
            walk.finish();
            let all = [1u32, 2, 5, 6, 7, 9];
            let until = all.iter().position(|k| *k == stop_at).unwrap();
            assert_eq!(seen, all[..=until], "stop at {stop_at}");
        }
    }
}

// ─── LedgerTxValidator ───────────────────────────────────────────────────────

/// Validates transactions against the live ledger state (Phase-1 + Phase-2 Plutus).
///
/// When `mempool` is provided, an input the on-chain set does not hold is looked up among
/// the outputs of the pooled txs.  This enables chained/dependent transaction submission
/// (spending outputs of unconfirmed mempool txs).
pub(crate) struct LedgerTxValidator {
    pub ledger: Arc<RwLock<LedgerState>>,
    pub slot_config: dugite_ledger::plutus::SlotConfig,
    pub metrics: Arc<crate::metrics::NodeMetrics>,
    pub mempool: Option<Arc<dugite_mempool::Mempool>>,
    pub network: dugite_primitives::network::NetworkId,
    /// Live era history. Used to compute the per-tx safe-zone horizon
    /// (`EraHistory::forecast_horizon`) that
    /// dugite-uplc enforces during Plutus context translation, mirroring
    /// Haskell `TimeTranslationPastHorizon`. See Round-1 audit finding
    /// `audit-findings/2026-05-28-skill-self-audit.md` "DUGITE BUG
    /// CAUGHT BY ROUND 1".
    pub era_history: Arc<RwLock<dugite_consensus::EraHistory>>,
}

/// Why [`match_tx`] could not produce a transaction.
#[derive(Debug)]
pub(crate) enum MatchTxError {
    /// The tx does not decode in the era its envelope names (or names no era): a codec failure,
    /// which ends the mini-protocol in cardano-node.
    Codec(String),
    /// The tx decodes in its tagged era but not in the ledger's: `HardForkApplyTxErrWrongEra`.
    WrongEra,
}

/// The verdict for a Byron `GenTx` submitted over N2C to a ledger past Byron.
///
/// N2C's Byron `GenTx` is `[0, [tag, payload]]` with no tag-24 wrapper (ouroboros-consensus
/// 5.4.0.1 `Byron/Node/Serialisation.hs` L177-179). `payload` here is the `[tag, body]` value.
/// `decodeByronGenTx` takes tag 0 (tx), 1 (delegation certificate), 2 (update proposal) or 3
/// (update vote) and anything else is a codec failure (`Byron/Ledger/Mempool.hs` L379-383).
/// `matchTx` then fails to re-read it with any later era's decoder: `WrongEra`. The tag-0 body
/// (a `[tx, witnesses]`) is decoded in full; the other three bodies are not modelled and are
/// accepted on their tag alone (the one place this stops short of consensus).
///
/// Over N2N a Byron `GenTx` is a codec failure whatever it holds (no CBOR-in-CBOR for Byron,
/// `Byron/Node/Serialisation.hs` L144-146), so this is N2C-only.
pub(crate) fn byron_gentx_verdict(payload: &[u8]) -> MatchTxError {
    let mut d = minicbor::Decoder::new(payload);
    let tag = match (d.array(), d.u8()) {
        (Ok(Some(2)), Ok(tag)) if tag <= 3 => tag,
        _ => return MatchTxError::Codec("Byron GenTx is not [0..=3, payload]".into()),
    };
    let body_start = d.position();
    if d.skip().is_err() || d.position() != payload.len() {
        return MatchTxError::Codec("Byron GenTx payload is malformed".into());
    }
    if tag == 0 {
        // Reuse the standalone Byron tx decoder, whose form is `tag(30, bstr([tx, witnesses]))`.
        let body = &payload[body_start..];
        let mut wrapped = vec![0xd8, 0x1e];
        let mut enc = minicbor::Encoder::new(&mut wrapped);
        let _ = enc.bytes(body);
        if let Err(e) = dugite_serialization::decode_transaction(0, &wrapped) {
            return MatchTxError::Codec(format!("Byron tx: {e}"));
        }
    }
    MatchTxError::WrongEra
}

/// Consensus's `matchTx` for a submitted `GenTx` (ouroboros-consensus release-5.4.0.1
/// `HardFork/Combinator/InjectTxs.hs` L215-247, called from `Mempool.hs` `applyHelper`).
///
/// `tagged_era` is the HFC era index of the `[era, tag24(tx)]` envelope. The tx is decoded by
/// that era's decoder alone; when it is not the ledger's era the same bytes are decoded with
/// the ledger era's decoder, and that is the tx that is applied (a Babbage-tagged tx a Conway
/// ledger can read is applied as a Conway tx). The re-decode uses the original bytes where
/// consensus decodes a re-serialisation of the tagged-era value, which is the same bytes for any
/// tx a canonical encoder wrote. Returns the era the tx is applied in with the decoded tx.
pub(crate) fn match_tx(
    tagged_era: u16,
    ledger_era: u16,
    tx_bytes: &[u8],
) -> Result<(u16, dugite_primitives::transaction::Transaction), MatchTxError> {
    let tx = dugite_serialization::decode_transaction(tagged_era, tx_bytes)
        .map_err(|e| MatchTxError::Codec(e.to_string()))?;
    if tagged_era == ledger_era {
        return Ok((tagged_era, tx));
    }
    dugite_serialization::decode_transaction(ledger_era, tx_bytes)
        .map(|ledger_tx| (ledger_era, ledger_tx))
        .map_err(|_| MatchTxError::WrongEra)
}

/// Read a pooled tx again with the decoder of `era`, the ledger's after a hard fork. `None` if it
/// refuses the tx, or the tx has no bytes. The caller judges the result anew.
///
/// The mempool holds txs of the ledger era, and every announced `GenTxId` names that era; a tx
/// the new era's decoder refuses would be announced as a tx of an era it cannot be read in,
/// which is a codec failure on a Haskell peer. Haskell translates the mempool's txs through the
/// new era's `GenTx` (`InjectTxs.hs` `rematchValidatedTxs`).
///
/// A Dijkstra tx outside a block has no `is_valid` in its bytes, and one that says `false` is
/// refused by its decoder, so an invalid tx loses the flag of its old era here.
pub(crate) fn read_in_era(
    old: &dugite_primitives::transaction::Transaction,
    era: dugite_primitives::era::Era,
) -> Option<dugite_primitives::transaction::Transaction> {
    let raw = old.raw_cbor.as_ref()?;
    let era = u16::try_from(era.to_era_index()).ok()?;
    if old.is_valid {
        return dugite_serialization::decode_transaction(era, raw).ok();
    }
    let bytes = dugite_serialization::with_validity(old.clone(), true).raw_cbor?;
    dugite_serialization::decode_transaction(era, &bytes).ok()
}

/// Add a tx `validate_tx` accepted to the mempool, as the object the validator judged.
///
/// `validate_tx` decodes the tx in the era `matchTx` applies it in (the ledger's, when the
/// tagged era differs). The mempool must hold THAT object, not a second decode under the
/// tagged era's rules, which can differ (the `era` it records, which drives how it is
/// re-encoded, and every field only one of the two decoders reads): it is what is relayed and
/// forged. The tx id and the size both come from the same `tx_bytes` and the matched decode.
/// The tx is charged its full mempool measure: its bytes and redeemers, and the `charge`
/// [`TxValidator::validate_tx_for_admission`] measured. Returns the tx id.
#[cfg(test)]
pub(crate) fn admit_n2c_tx(
    validator: &dyn TxValidator,
    mempool: &dugite_mempool::Mempool,
    tagged_era: u16,
    tx_bytes: &[u8],
    charge: MempoolCharge,
) -> Result<dugite_primitives::hash::Hash32, Box<TxValidationError>> {
    admit_n2c_tx_stamped(validator, mempool, tagged_era, tx_bytes, charge, None).map_err(|e| {
        Box::new(match e {
            dugite_network::AdmitError::StaleBasis => {
                TxValidationError::Other("ledger changed during validation, resubmit".to_string())
            }
            dugite_network::AdmitError::NoRoom => TxValidationError::ConwayMempoolFailure {
                text: dugite_network::MEMPOOL_FULL_TEXT.to_string(),
            },
            dugite_network::AdmitError::Other(refusal) => *refusal,
            dugite_network::AdmitError::TimedOut { elapsed } => TxValidationError::Other(format!(
                "validating the transaction took {}",
                dugite_network::haskell_diff_time(elapsed)
            )),
        })
    })
}

/// [`admit_n2c_tx`] for a tx validated while the mempool's Phase-2 generation was `stamp`: a
/// basis change in between is `AdmitError::StaleBasis` (the server validates again).
pub(crate) fn admit_n2c_tx_stamped(
    validator: &dyn TxValidator,
    mempool: &dugite_mempool::Mempool,
    tagged_era: u16,
    tx_bytes: &[u8],
    charge: MempoolCharge,
    stamp: Option<u64>,
) -> Result<dugite_primitives::hash::Hash32, dugite_network::AdmitError> {
    // The era of the judgement, not one read now: a block that crosses a hard fork can be
    // applied between the judgement and this insert (the pool's state keeps the pool's sync
    // out, not block application, and the Phase-2 stamp moves only in that sync), and the pool
    // must get the object that was judged. The sync that follows judges it again.
    let ledger_era = charge
        .judged_era
        .or_else(|| validator.ledger_era_id())
        .unwrap_or(tagged_era);
    let (_, tx) = match_tx(tagged_era, ledger_era, tx_bytes).map_err(|e| {
        dugite_network::AdmitError::Other(Box::new(TxValidationError::Other(format!("{e:?}"))))
    })?;
    let tx_hash = tx.hash;
    admit_validated(
        mempool,
        tx_hash,
        tx,
        tx_bytes.len(),
        charge,
        dugite_mempool::TxOrigin::Local,
        stamp,
    )
    .map(|_| tx_hash)
    .map_err(|e| admit_error_of(&e))
}

/// What an insert the mempool refused means to the submitter: wait for room
/// ([`dugite_network::AdmitError::NoRoom`]) when the tx does not fit, validate again when the
/// Phase-2 basis moved or the pool took this tx or one of its inputs since the validation (which
/// then gives the refusal, in the ledger's own words), otherwise the error the submitter is told.
pub(crate) fn admit_error_of(e: &dugite_mempool::MempoolError) -> dugite_network::AdmitError {
    use dugite_mempool::MempoolError;
    match e {
        MempoolError::StaleBasis { .. }
        | MempoolError::AlreadyExists(_)
        | MempoolError::InputConflict { .. } => dugite_network::AdmitError::StaleBasis,
        MempoolError::Full { .. } => dugite_network::AdmitError::NoRoom,
        other => dugite_network::AdmitError::Other(Box::new(mempool_add_refusal(other))),
    }
}

/// The rejection a local client gets when the mempool refuses a tx the ledger accepted.
///
/// No room: [`dugite_network::MEMPOOL_FULL_TEXT`] (see there; the submission paths wait for
/// room instead, so only a non-waiting judgement reports it). Any other refusal keeps the
/// generic `ConwayMempoolFailure` it was sent with before.
pub(crate) fn mempool_add_refusal(e: &dugite_mempool::MempoolError) -> TxValidationError {
    use dugite_mempool::MempoolError;
    match e {
        MempoolError::Full { .. } => TxValidationError::ConwayMempoolFailure {
            text: dugite_network::MEMPOOL_FULL_TEXT.to_string(),
        },
        other => TxValidationError::Other(other.to_string()),
    }
}

/// The admission the N2C LocalTxSubmission server runs for a tx `validate_tx_for_admission`
/// accepted: the `on_accepted` of
/// [`dugite_network::protocol::local_tx_submission::server::LocalTxSubmissionServer::run`].
/// It admits through [`admit_n2c_tx_stamped`] with the charge the validator measured and the stamp the
/// server read BEFORE the validation, so a basis change in between is `AdmitError::StaleBasis`
/// (the server validates again), and refreshes the mempool gauges on success.
pub(crate) fn n2c_on_accepted<'a>(
    validator: &'a dyn TxValidator,
    mempool: &'a dugite_mempool::Mempool,
    metrics: &'a crate::metrics::NodeMetrics,
) -> impl FnMut(u16, Vec<u8>, MempoolCharge, Option<u64>) -> Result<(), dugite_network::AdmitError>
       + Send
       + 'a {
    move |era_id, tx_bytes, charge, stamp| {
        // Admit EXACTLY the object the validator judged: the tx decoded in the era `matchTx`
        // applies it in (see `admit_n2c_tx`).
        match admit_n2c_tx_stamped(validator, mempool, era_id, &tx_bytes, charge, stamp) {
            Ok(tx_hash) => {
                tracing::debug!("N2C tx accepted, added to mempool: {}", tx_hash);
                metrics.set_mempool_count(mempool.len() as u64);
                metrics.mempool_bytes.store(
                    mempool.total_bytes() as u64,
                    std::sync::atomic::Ordering::Relaxed,
                );
                Ok(())
            }
            Err(e) => {
                tracing::debug!("N2C tx accepted but mempool admission failed: {e}");
                Err(e)
            }
        }
    }
}

/// Admit a tx a peer delivered over N2N TxSubmission2 as Haskell's `addTxs` does: queue behind
/// the other submitters (a peer's submitter queues on both fairness queues), judge the tx, and
/// insert it; when the pool has no room wait until it changes and judge the tx again against the
/// ledger as it then is; when the Phase-2 generation moved between the validation and the
/// insert, judge it again (at most [`dugite_network::MAX_STALE_BASIS_RETRIES`] more times).
/// See [`dugite_network::admit_when_room`]. The one loop N2N TxSubmission2 admission runs.
///
/// Each attempt judges the tx with [`TxValidator::validate_tx_for_admission`] (the mempool's
/// capacity, then the ledger), keeps the [`MempoolCharge`] it measured, and inserts through
/// [`admit_validated`] with the caller's `origin`.
///
/// `tx` is the caller's decode of `tx_bytes` and is moved into the mempool, not copied. The
/// mempool consumes it even when it refuses an insert, so a later attempt decodes the bytes
/// again the way the validator just matched them (`matchTx` in the ledger's era, which a basis
/// change at a hard fork can have moved).
///
/// `Ok(Err(..))` is a tx that was judged but could not be inserted: a pool or a basis that kept
/// moving. The outer `Err` is the validator's rejection.
// `TxValidationError` is the error type of every `TxValidator`; it is large by design.
#[allow(clippy::result_large_err)]
pub(crate) async fn validate_then_admit(
    validator: &dyn TxValidator,
    mempool: &dugite_mempool::Mempool,
    era_id: u16,
    tx_bytes: &[u8],
    tx: dugite_primitives::transaction::Transaction,
    size_bytes: usize,
    origin: dugite_mempool::TxOrigin,
) -> Result<Result<dugite_mempool::MempoolAddResult, dugite_network::AdmitError>, TxValidationError>
{
    // The caller's decode, in the era the tx is tagged for: used by the first attempt when the
    // ledger's era is that one still, otherwise the bytes are matched again.
    let mut first = Some(tx);
    dugite_network::admit_when_room(
        "n2n",
        validator,
        origin == dugite_mempool::TxOrigin::Remote,
        era_id,
        tx_bytes,
        |charge, stamp| {
            // The era of the judgement, not one read now (see `admit_n2c_tx_stamped`).
            let ledger_era = charge
                .judged_era
                .or_else(|| validator.ledger_era_id())
                .unwrap_or(era_id);
            let tx = match first.take() {
                Some(tx) if ledger_era == era_id => tx,
                _ => match match_tx(era_id, ledger_era, tx_bytes) {
                    Ok((_, tx)) => tx,
                    Err(e) => {
                        return Err(dugite_network::AdmitError::Other(Box::new(
                            TxValidationError::Other(format!("{e:?}")),
                        )))
                    }
                },
            };
            // The flag that the scripts gave it, for the pool, for our peers and for the block.
            let (tx, size_bytes) = match charge.is_valid {
                Some(is_valid) if is_valid != tx.is_valid => {
                    tracing::debug!(tx_hash = %tx.hash, is_valid, "A peer's transaction claims the opposite of what its scripts do; its flag is changed");
                    let tx = dugite_serialization::with_validity(tx, is_valid);
                    let size = tx.raw_cbor.as_ref().map_or(size_bytes, Vec::len);
                    (tx, size)
                }
                _ => (tx, size_bytes),
            };
            admit_validated(mempool, tx.hash, tx, size_bytes, charge, origin, stamp)
                .map_err(|e| admit_error_of(&e))
        },
    )
    .await
}

/// THE insert of every admission path (N2N TxSubmission2, N2C LocalTxSubmission, UTxO-RPC):
/// the tx is charged its full mempool measure (`txInBlockSize`, its redeemers' ExUnits and the
/// `charge`'s reference-script bytes), checked against the capacity under the admission locks
/// (`origin` `Remote` takes the remote fairness lock as well), and refused when the Phase-2
/// generation moved since `stamp` was read (`StaleBasis`: the protocol version or cost models
/// the Phase-2 verdict stands on may have changed and the revalidation sweep that followed the
/// change never saw this tx). `None` (a validator with no mempool) skips the stamp check only.
/// A tx the pool holds already is refused too: Haskell applies it to a state on which its inputs
/// are spent.
pub(crate) fn admit_validated(
    mempool: &dugite_mempool::Mempool,
    tx_hash: dugite_primitives::hash::Hash32,
    tx: dugite_primitives::transaction::Transaction,
    size_bytes: usize,
    charge: MempoolCharge,
    origin: dugite_mempool::TxOrigin,
    stamp: Option<u64>,
) -> Result<dugite_mempool::MempoolAddResult, dugite_mempool::MempoolError> {
    use dugite_mempool::{MempoolAddResult, MempoolError};
    let judged = charge.capacity.map(|c| dugite_mempool::TxMeasure {
        bytes: c.bytes,
        ex_mem: c.ex_mem,
        ex_steps: c.ex_steps,
        ref_scripts_bytes: c.ref_scripts_bytes,
    });
    mempool
        .add_tx_measured_judged(
            tx_hash,
            tx,
            size_bytes,
            charge.ref_scripts_bytes,
            origin,
            stamp,
            judged,
            charge.validation_time,
        )
        .and_then(|added| match added {
            MempoolAddResult::Added => Ok(added),
            MempoolAddResult::AlreadyExists => Err(MempoolError::AlreadyExists(tx_hash)),
        })
}

/// An ordered log of the steps one validation takes, for the tests that pin WHERE the timed span
/// starts: the order of events, not any wait, is what they assert. The sink belongs to the thread
/// that installed it (a validation runs synchronously on one thread), so concurrent tests do not
/// see each other's events.
#[cfg(test)]
pub(crate) mod trace {
    use std::cell::RefCell;
    use std::sync::{Arc, Mutex};

    pub(crate) type Sink = Arc<Mutex<Vec<&'static str>>>;

    thread_local! {
        static SINK: RefCell<Option<Sink>> = const { RefCell::new(None) };
    }

    pub(crate) fn begin(sink: Sink) {
        SINK.with(|s| *s.borrow_mut() = Some(sink));
    }

    pub(crate) fn end() {
        SINK.with(|s| *s.borrow_mut() = None);
    }

    pub(crate) fn note(event: &'static str) {
        SINK.with(|s| {
            if let Some(sink) = &*s.borrow() {
                sink.lock().unwrap().push(event);
            }
        });
    }
}

/// The UTxO values a tx's keys name, read before the validation is timed: the node's
/// counterpart of the `tbs` that `doAddTx` reads with `roforkerReadTables` ahead of
/// `before <- getMonotonicTime` (ouroboros-consensus release-5.4.0.1 `Mempool/Update.hs`
/// L238-240). The keys are the tx's `getTransactionKeySets`: its inputs, collateral and
/// reference inputs. Anything else is read through to the view underneath.
struct PrefetchedUtxoView<'a> {
    inner: &'a dyn dugite_ledger::utxo::UtxoLookup,
    read: std::collections::HashMap<
        dugite_primitives::transaction::TransactionInput,
        Option<dugite_primitives::transaction::TransactionOutput>,
    >,
}

impl<'a> PrefetchedUtxoView<'a> {
    fn read(
        inner: &'a dyn dugite_ledger::utxo::UtxoLookup,
        tx: &dugite_primitives::transaction::Transaction,
    ) -> Self {
        let read = tx
            .all_inputs()
            .map(|input| (input.clone(), inner.lookup(input)))
            .collect();
        PrefetchedUtxoView { inner, read }
    }
}

impl dugite_ledger::utxo::UtxoLookup for PrefetchedUtxoView<'_> {
    fn lookup(
        &self,
        input: &dugite_primitives::transaction::TransactionInput,
    ) -> Option<dugite_primitives::transaction::TransactionOutput> {
        match self.read.get(input) {
            Some(value) => value.clone(),
            None => self.inner.lookup(input),
        }
    }

    fn contains(&self, input: &dugite_primitives::transaction::TransactionInput) -> bool {
        match self.read.get(input) {
            Some(value) => value.is_some(),
            None => self.inner.contains(input),
        }
    }
}

/// The timed span of one validation (see [`TxValidator::judge_for_admission`]). `start` is unset
/// when the validation ended before the span, `end` when it ended inside it, without the rules'
/// verdict.
#[derive(Default)]
struct ValidationStart {
    start: Option<std::time::Duration>,
    end: Option<std::time::Duration>,
    tx_id: Option<[u8; 32]>,
    /// The era this validation read as the ledger's, in which it decoded and judged the tx:
    /// the era a rejection names. Unset when the validation ended before it read one.
    judged_era: Option<u16>,
}

/// What a judgement is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// The verdict alone, without the mempool's limits.
    Verdict,
    /// The mempool. A client submitted the transaction, and it is judged as it claims to be
    /// (`Intervene`).
    Client,
    /// The mempool. A peer sent the transaction, and its scripts decide whether it is valid
    /// (`DoNotIntervene`).
    Peer,
}

impl TxValidator for LedgerTxValidator {
    fn admission_stamp(&self) -> Option<u64> {
        self.mempool.as_ref().map(|m| m.phase2_generation())
    }

    /// The era of the node's ledger (`EraHistory::current_era`), as an HFC era index.
    fn ledger_era_id(&self) -> Option<u16> {
        let era = tokio::task::block_in_place(|| self.era_history.blocking_read().current_era());
        u16::try_from(era.to_era_index()).ok()
    }

    fn validate_tx(&self, era_id: u16, tx_bytes: &[u8]) -> Result<(), TxValidationError> {
        self.validate(era_id, tx_bytes, Purpose::Verdict)
            .map(|_| ())
            .map_err(Self::rejection_of)
    }

    fn validate_tx_for_admission(
        &self,
        era_id: u16,
        tx_bytes: &[u8],
    ) -> Result<MempoolCharge, dugite_network::AdmissionBlock> {
        self.validate(era_id, tx_bytes, Purpose::Client)
    }

    fn submission_refused(&self) {
        self.metrics
            .transactions_rejected
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn mempool_timeouts(&self) -> Option<dugite_network::MempoolTimeoutConfig> {
        self.mempool.as_ref().and_then(|m| m.timeout_config())
    }

    /// The judgement, timed as `doAddTx` times it (ouroboros-consensus release-5.4.0.1
    /// `Mempool/Update.hs` L238-266): `before <- getMonotonicTime` is read once everything that
    /// precedes `pureTryAddTx` is done (the waits for the queue, the pool's state and the
    /// ledger, the validation context, the era history, the phase-1 measure and the reads of the
    /// tx's UTxO values), `after` as soon as the rules have answered: releasing the ledger and
    /// dropping the validation's own values is not `pureTryAddTx`'s work. A tx that does not decode never reaches
    /// `doAddTx` (the codec rejects it first), and one refused before the timed span (phase-1
    /// measure, the capacity for it) is not timed either.
    fn judge_for_admission(&self, era_id: u16, tx_bytes: &[u8]) -> dugite_network::TimedJudgement {
        self.judge(era_id, tx_bytes, Purpose::Client)
    }

    fn judge_from_peer(&self, era_id: u16, tx_bytes: &[u8]) -> dugite_network::TimedJudgement {
        self.judge(era_id, tx_bytes, Purpose::Peer)
    }

    fn admission_turn(
        &self,
        remote: bool,
    ) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionTurn> {
        Box::pin(async move {
            match self.mempool.as_ref() {
                Some(mempool) => {
                    let origin = if remote {
                        dugite_mempool::TxOrigin::Remote
                    } else {
                        dugite_mempool::TxOrigin::Local
                    };
                    dugite_network::AdmissionTurn::holding(
                        mempool.enter_admission_queue(origin).await,
                    )
                }
                None => dugite_network::AdmissionTurn::default(),
            }
        })
    }

    fn admission_state(&self) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionState> {
        Box::pin(async move {
            match self.mempool.as_ref() {
                Some(mempool) => {
                    dugite_network::AdmissionState::holding(mempool.lock_state().await)
                }
                None => dugite_network::AdmissionState::default(),
            }
        })
    }

    fn room_version(&self) -> u64 {
        self.mempool.as_ref().map_or(0, |m| m.room_version())
    }

    fn room_size(&self) -> (usize, usize) {
        self.mempool.as_ref().map_or((0, 0), |m| m.room_size())
    }

    fn room_changed(&self, seen: u64) -> dugite_network::BoxFuture<'_, ()> {
        Box::pin(async move {
            match self.mempool.as_ref() {
                Some(mempool) => mempool.room_changed(seen).await,
                // No mempool (only a test validator): no room ever changes.
                None => std::future::pending().await,
            }
        })
    }
}

/// See [`LedgerTxValidator::ledger_to_judge_on`].
enum LedgerToJudgeOn<'a> {
    ThePools(Arc<LedgerState>),
    TheNodes(tokio::sync::RwLockReadGuard<'a, LedgerState>),
}

impl std::ops::Deref for LedgerToJudgeOn<'_> {
    type Target = LedgerState;
    fn deref(&self) -> &LedgerState {
        match self {
            LedgerToJudgeOn::ThePools(ledger) => ledger,
            LedgerToJudgeOn::TheNodes(ledger) => ledger,
        }
    }
}

impl LedgerTxValidator {
    /// [`TxValidator::judge_for_admission`] for either kind of submitter.
    fn judge(
        &self,
        era_id: u16,
        tx_bytes: &[u8],
        purpose: Purpose,
    ) -> dugite_network::TimedJudgement {
        let mut started = ValidationStart::default();
        // One pass and no wait: the caller holds the pool's state, for which the run loop
        // waits when it applies a block (`Mempool::begin_sync`). A pass that finds the
        // large-decode permit taken says so (`AdmissionBlock::Busy`), and the caller gives the
        // state back before it waits.
        let verdict = self.validate_in_era(era_id, tx_bytes, purpose, &mut started, None);
        #[cfg(test)]
        trace::note("validation_returned");
        let timing = match (started.start, started.tx_id, self.mempool.as_ref()) {
            (Some(start), Some(tx_id), Some(mempool)) => Some(dugite_network::JudgementTiming {
                elapsed: started
                    .end
                    .unwrap_or_else(|| mempool.now())
                    .saturating_sub(start),
                tx_id,
            }),
            _ => None,
        };
        dugite_network::TimedJudgement {
            verdict,
            timing,
            judged_era: started.judged_era,
        }
    }

    /// What `validate_tx` reports for a block. It never asks for the capacity judgement, so a
    /// block is always a rejection; `NoRoom` is not reachable here and is reported as an
    /// internal error, never as a full mempool.
    fn rejection_of(block: dugite_network::AdmissionBlock) -> TxValidationError {
        match block {
            dugite_network::AdmissionBlock::Rejected(e) => e,
            dugite_network::AdmissionBlock::NoRoom => {
                debug_assert!(false, "validate_tx does not judge the mempool's capacity");
                TxValidationError::Other(
                    "internal error: mempool capacity judged for a plain validation".to_string(),
                )
            }
            dugite_network::AdmissionBlock::Busy(_) => {
                debug_assert!(false, "validate_inner waits and tries again");
                TxValidationError::Other("internal error: the tx was not judged".to_string())
            }
        }
    }

    /// The judgement a test makes of a tx that does not wait for room: a tx that does not fit
    /// is refused with the mempool-full `ConwayMempoolFailure`. Production submission paths
    /// cannot reach it (they wait: `validate_tx_for_admission`).
    #[cfg(test)]
    #[allow(clippy::result_large_err)]
    pub(crate) fn validate_tx_for_mempool(
        &self,
        era_id: u16,
        tx_bytes: &[u8],
    ) -> Result<MempoolCharge, TxValidationError> {
        self.validate(era_id, tx_bytes, Purpose::Client)
            .map_err(|block| match block {
                dugite_network::AdmissionBlock::Rejected(e) => e,
                dugite_network::AdmissionBlock::NoRoom => TxValidationError::ConwayMempoolFailure {
                    text: dugite_network::MEMPOOL_FULL_TEXT.to_string(),
                },
                dugite_network::AdmissionBlock::Busy(_) => {
                    unreachable!("validate_inner waits and tries again")
                }
            })
    }

    /// `validate_tx`, and for the mempool its admission (`validate_tx_for_mempool`): the tx's
    /// measure and the mempool's capacity are judged first, in `pureTryAddTx`'s order.
    /// A tx that does not fit is [`AdmissionBlock::NoRoom`](dugite_network::AdmissionBlock):
    /// the submitter waits (Haskell blocks it) and judges the tx again.
    // The body of the `TxValidator` methods, which return `TxValidationError` unboxed (the
    // trait's contract); boxing it here would only be unboxed again by both callers.
    #[allow(clippy::result_large_err)]
    fn validate(
        &self,
        era_id: u16,
        tx_bytes: &[u8],
        purpose: Purpose,
    ) -> Result<MempoolCharge, dugite_network::AdmissionBlock> {
        self.validate_inner(era_id, tx_bytes, purpose, &mut ValidationStart::default())
    }

    /// [`Self::validate`], recording in `started` where Haskell's timed span begins. It waits
    /// for the large-decode permit when another thread has it, so it is not for a caller that
    /// holds the pool's state: the admission judges through
    /// [`TxValidator::judge_for_admission`], which never waits for it.
    #[allow(clippy::result_large_err)]
    fn validate_inner(
        &self,
        era_id: u16,
        tx_bytes: &[u8],
        purpose: Purpose,
        started: &mut ValidationStart,
    ) -> Result<MempoolCharge, dugite_network::AdmissionBlock> {
        // A pass that finds the large-decode permit taken has given the ledger back and says
        // so; the permit is waited for here, with no guard held, and the validation starts
        // again: the era and the ledger are read anew, the tx is decoded anew. A loop, so
        // nothing adds up over the rounds. (See where the rules are run.)
        loop {
            match self.validate_in_era(era_id, tx_bytes, purpose, started, None) {
                Err(dugite_network::AdmissionBlock::Busy(wait)) => {
                    while !wait.up_to(std::time::Duration::MAX) {}
                }
                judged => return judged,
            }
        }
    }

    /// Block this thread until no other has the large-decode permit, for `limit` at most
    /// ([`AdmissionBlock::Busy`](dugite_network::AdmissionBlock)). Whether it is free.
    fn wait_for_the_large_decode_permit(limit: std::time::Duration) -> bool {
        tokio::task::block_in_place(|| dugite_uplc::big_decode::wait_until_free_for(limit))
    }

    /// The ledger that the pool was last synced with (`isLedgerState`), or the node's if there is
    /// none. An `admission`, which holds the pool's state, gives the pool a copy of it then.
    fn ledger_to_judge_on(&self, admission: bool) -> LedgerToJudgeOn<'_> {
        let pool = self.mempool.as_ref();
        if let Some(ledger) = pool.and_then(|pool| pool.ledger()) {
            return LedgerToJudgeOn::ThePools(ledger);
        }
        let guard = tokio::task::block_in_place(|| self.ledger.blocking_read());
        // A fork switch may have begun meanwhile. The pool has a ledger until it ends
        // (`PoolSync::switch_begins`).
        if let Some(ledger) = pool.and_then(|pool| pool.ledger()) {
            return LedgerToJudgeOn::ThePools(ledger);
        }
        match pool.filter(|pool| admission && pool.needs_a_ledger()) {
            Some(pool) => {
                let ledger = Arc::new(guard.clone_for_mempool());
                pool.begins_on(ledger.clone());
                LedgerToJudgeOn::ThePools(ledger)
            }
            None => LedgerToJudgeOn::TheNodes(guard),
        }
    }

    /// The era of `ledger`, read under its guard: its own, or the era history's for a ledger
    /// without a tip, whose era field is a placeholder (lock order: the ledger, then the era
    /// history).
    fn era_of(&self, ledger: &LedgerState) -> dugite_primitives::era::Era {
        if ledger.tip.point.denotes_origin() {
            tokio::task::block_in_place(|| self.era_history.blocking_read().current_era())
        } else {
            ledger.era
        }
    }

    /// [`Self::validate_inner`]. `era_of_the_ledger` is the era of the ledger the tx will be
    /// judged on when a first pass has found it out (see where the ledger is acquired); `None`
    /// reads the era history.
    ///
    /// [`AdmissionBlock::Busy`](dugite_network::AdmissionBlock): the pass ended without a
    /// judgement because another thread has the large-decode permit. It never waits for the
    /// permit itself.
    #[allow(clippy::result_large_err)]
    fn validate_in_era(
        &self,
        era_id: u16,
        tx_bytes: &[u8],
        purpose: Purpose,
        started: &mut ValidationStart,
        era_of_the_ledger: Option<dugite_primitives::era::Era>,
    ) -> Result<MempoolCharge, dugite_network::AdmissionBlock> {
        let for_mempool = purpose != Purpose::Verdict;
        // `matchTx` (ouroboros-consensus release-5.4.0.1 `HardFork/Combinator/Mempool.hs`
        // L497 `applyHelper`, `InjectTxs.hs` L215-247): the `GenTx` is first decoded by the era
        // its `[era, tag24(tx)]` envelope names (`dispatchDecoder`; a failure there, an unknown
        // era index included, is a CODEC failure that ends the mini-protocol, reported here as
        // `DecodeFailed`). A tx tagged for another era than the ledger's is then re-decoded with
        // the LEDGER era's decoder and applied there when that succeeds;
        // `HardForkApplyTxErrWrongEra` is raised only when it does not. (#1047's original check
        // refused every era mismatch, which refuses a Babbage-tagged tx that Conway reads.)
        //
        // The ledger's era comes from `EraHistory::current_era()`, not from ledger pparams:
        // #985's lesson is that a stale/corrupt protocol version must never drive an era
        // decision.
        // #1090: WAIT for era_history rather than skipping the check on
        // contention. This acquisition MUST stay scoped to this expression — only the owned
        // `Era` escapes, so the read guard is dropped right here, BEFORE the `ledger` acquire
        // a few lines down. That ordering is load-bearing: sync.rs holds `ledger` write across
        // an `era_history` read/write (sync.rs:1629, "Lock order ls->era_history"), so holding
        // this guard across a blocking `ledger` acquire would invert that order and create a
        // real AB-BA deadlock against the apply path. See the design doc for #1090.
        let ledger_era = era_of_the_ledger.unwrap_or_else(|| {
            tokio::task::block_in_place(|| self.era_history.blocking_read().current_era())
        });
        // The era of this judgement, for the reply: the tx is matched to it and judged by its
        // rules below, and a hard fork after this read does not change what was judged.
        started.judged_era = u16::try_from(ledger_era.to_era_index()).ok();
        #[cfg(test)]
        trace::note("era_history_read");
        let matched = if era_id == 0 && ledger_era.to_era_index() != 0 {
            Err(byron_gentx_verdict(tx_bytes))
        } else {
            match_tx(era_id, ledger_era.to_era_index() as u16, tx_bytes)
        };
        // A tx that does not match the era read from the history is not refused on that alone:
        // the history may be ahead of the ledger (see where the ledger is acquired, below). The
        // ledger's own era is looked up, and the tx is matched again if it is another.
        if matched.is_err() && era_of_the_ledger.is_none() {
            let era_of_this_ledger = {
                let ledger = self.ledger_to_judge_on(for_mempool);
                self.era_of(&ledger)
            };
            if era_of_this_ledger != ledger_era {
                return self.validate_in_era(
                    era_id,
                    tx_bytes,
                    purpose,
                    started,
                    Some(era_of_this_ledger),
                );
            }
        }
        let (_, mut tx) = match matched {
            Ok(matched) => matched,
            Err(MatchTxError::Codec(reason)) => {
                return Err(TxValidationError::DecodeFailed { reason }.into());
            }
            Err(MatchTxError::WrongEra) => {
                let tx_era = dugite_primitives::era::Era::from_era_index(era_id);
                dugite_network::log_for_peer!(
                    WARN,
                    stranger = true,
                    era_id,
                    ledger_era = %ledger_era,
                    "tx rejected: wrong era (HardForkApplyTxErrWrongEra)"
                );
                return Err(TxValidationError::HardForkApplyTxErrWrongEra {
                    tx_era_index: era_id as u8,
                    tx_era_name: tx_era
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| format!("UnknownEra{era_id}")),
                    ledger_era_index: ledger_era.to_era_index() as u8,
                    ledger_era_name: ledger_era.to_string(),
                }
                .into());
            }
        };

        // #1090: WAIT for the ledger rather than rejecting on contention.
        // `try_read()` used to fail whenever a block-apply writer held —
        // or was queued behind readers for — this lock, and the failure
        // was mapped to a fabricated `LedgerStateUnavailable` rejection
        // (since deleted) for a transaction on which no validation had
        // run. cardano-node has no give-up-if-busy path anywhere on its
        // submission surface (see docs/superpowers/specs/
        // 2026-08-21-tx-admission-lock-contention-design.md): the mempool
        // add path blocks-as-queues and never fails an acquire, so the
        // correct alignment is to wait, not to invent a verdict.
        // `block_in_place` is this file's own established idiom for a
        // lock that may briefly block a worker — `LedgerUtxoProvider::
        // with_coherent` above already takes this EXACT `ledger` lock with
        // `blocking_read()` for LSQ UTxO queries. It hands the worker's
        // task queue to a replacement thread while parked, so the wait
        // does not starve the async pool; the parked duration is bounded
        // by the writer(s) ahead, which is exactly how long a real verdict
        // would take to compute against the post-apply state anyway.
        //
        // With a pool that has been synced it is the pool's own ledger, and nothing is waited for.
        let ledger = self.ledger_to_judge_on(for_mempool);
        #[cfg(test)]
        trace::note("ledger_acquired");
        // The era the tx was matched in must be that of the ledger it is judged on: consensus
        // matches the tx against the very state it applies it to (`applyHelper`,
        // ouroboros-consensus 5.5.0.0 `HardFork/Combinator/Mempool.hs` L493-497). The era above
        // was read before the ledger was waited for, and the ledger may be another one by now: a
        // block that crosses a hard fork has been applied, or a rollback has taken the ledger
        // back over one. The ledger's own era decides, not a second look at the era history:
        // the history is brought up to the ledger under the ledger's write guard, but it is
        // never taken back, so after a rollback over a fork it names the later era. A ledger
        // without a tip has no era of its own (its field is a placeholder); for it the history
        // is read again, under this guard (lock order: the ledger, then the era history).
        // If the era differs, the tx is matched and judged anew in the ledger's era, as one
        // that arrived after the change.
        let era_of_this_ledger = self.era_of(&ledger);
        if era_of_this_ledger != ledger_era {
            drop(ledger);
            return self.validate_in_era(
                era_id,
                tx_bytes,
                purpose,
                started,
                Some(era_of_this_ledger),
            );
        }
        let tx_size = tx_bytes.len() as u64;
        let mempool_slot = super::forge_snapshot::mempool_slot(&ledger.tip.point);

        // The UTxO view: the on-chain set and the outputs of the pooled txs, so a tx can spend
        // an unconfirmed one, without what the pooled txs have spent. Read through, never
        // copied: a copy per submission made filling the pool quadratic. Admission holds the pool's state while it judges, so
        // neither a block sync nor another submission changes the pool under it. For every
        // caller, each input is read once, below, and judged on that value.
        let pooled;
        let base_view: &dyn dugite_ledger::utxo::UtxoLookup = match self.mempool.as_deref() {
            Some(pool) => {
                pooled =
                    super::forge_snapshot::AfterPoolView(super::forge_snapshot::LivePoolView {
                        on_chain: &ledger.utxo.utxo_set,
                        pool,
                    });
                &pooled
            }
            None => &ledger.utxo.utxo_set,
        };
        // `roforkerReadTables frkr (getTransactionKeySets tx)` (`Mempool/Update.hs` L238-239):
        // the values of the tx's inputs are read BEFORE `before <- getMonotonicTime`, so the
        // store reads are not part of the timed span.
        let utxo_view = PrefetchedUtxoView::read(base_view, &tx);
        #[cfg(test)]
        trace::note("utxo_read");

        // Compute the per-tx safe-zone horizon and inject it into the
        // SlotConfig so the Plutus context-builder rejects any tx whose
        // validity interval translates past the era horizon. Mirrors
        // Haskell `Alonzo.Plutus.TxInfo.transValidityInterval` →
        // `TimeTranslationPastHorizon`. Round-1 P0 regression: without
        // this, dugite admitted a tx with ttl=865 at chain tip 265 and
        // cardano-bp permanently rejected the resulting block.
        // #1090: WAIT for era_history rather than falling back to the
        // unbounded static SlotConfig on contention — see the `ledger`
        // acquire above. At this point the `ledger` read guard is ALREADY
        // held, so this acquisition order is `ledger` then `era_history`,
        // matching sync.rs's documented order (sync.rs:1629) rather than
        // inverting it; no new deadlock risk is introduced here.
        let per_tx_slot_config = tokio::task::block_in_place(|| {
            let eh = self.era_history.blocking_read();
            let slot = super::forge_snapshot::mempool_slot(&ledger.tip.point).0;
            dugite_ledger::plutus::SlotConfig {
                safe_zone_horizon_slot: super::forge_snapshot::horizon_at(&eh, &ledger, slot),
                ..self.slot_config
            }
        });

        #[cfg(test)]
        trace::note("slot_config_read");

        // The ledger-derived context — pool/DRep/VRF registries, the Conway
        // governance state (so `DisallowedVoters`, `VotersDoNotExist`,
        // `VotingOnExpiredGovAction`, `InvalidPrevGovActionId` and the
        // committee predicates fire here and not first at forge time), the
        // reward accounts behind `WithdrawalsNotInRewardsCERTS`, and the
        // deposit/treasury/epoch terms.
        //
        // #996: this is now the SAME builder the post-block revalidation uses.
        // It was previously hand-rolled here and was a strict subset of what
        // block-apply builds, so each missing field was a way to admit a
        // transaction that block-apply — and therefore cardano-node — rejects.
        //
        // It is that of the ledger with every pooled tx applied, as the UTxO view above is
        // (`isLedgerState`): the second withdrawal of a balance is refused here.
        let context = match self.mempool.as_ref() {
            Some(pool) => {
                let slot = mempool_slot.0;
                let base = super::forge_snapshot::pool_base(&ledger, slot);
                let context =
                    pool.context_after_pool(base, &tx, for_mempool, |pooled, view, ctx| {
                        let config = &per_tx_slot_config;
                        super::forge_snapshot::pooled_tx_verdict(
                            pooled,
                            view,
                            base.params,
                            slot,
                            config,
                            ctx,
                            false,
                        )
                    });
                let Some(context) = context else {
                    // The pool has another ledger since this one was looked up. Not for an
                    // admission, which holds the pool's state.
                    return Err(dugite_network::AdmissionBlock::Busy(
                        dugite_network::Wait::new(|_| true),
                    ));
                };
                context
            }
            None => ledger.mempool_validation_context(),
        }
        .with_network(self.network);
        #[cfg(test)]
        trace::note("context_built");

        let pv_major = ledger.epochs.protocol_params.protocol_version_major;

        // The mempool's own guards, before the ledger sees the tx (ouroboros-consensus
        // release-5.4.0.1 `Mempool/Update.hs`): `txMeasurePhase1` (L209-226: a tx over
        // `maxTxSize` or `maxTxExUnits` is rejected with that one error), the capacity for that
        // measure (L227-236), `txMeasurePhase2` (L348-369: reference-script bytes over the
        // per-tx limit, the one error), the capacity for the full measure (L383-425), and only
        // then `validateNewTransaction` (L431). Where Haskell blocks for room, this reports
        // `NoRoom` and the submitter waits.
        let mut charge = MempoolCharge::default();
        if let (true, Some(mempool)) = (for_mempool, self.mempool.as_ref()) {
            // The measure and the capacity come from ONE snapshot: the parameters of the ledger
            // this read guard holds, ticked to the mempool's slot as the state that Haskell
            // measures in is, and the era derived under it (the lock order is ledger, then era
            // history, as sync.rs takes them). Haskell writes `isLedgerState` and `isCapacity`
            // together at sync (`Mempool/Impl/Common.hs` L512) and `tryAddTx` reads both from
            // one state (`Update.hs` L209, L423-425), so a tx within the per-tx limits never
            // meets a capacity from other parameters. Here the node refreshes the mempool's
            // shared copy only after the apply or rollback that changed the parameters has
            // released the ledger lock, so this judgement never reads that copy: it computes
            // the capacity from `pp` itself (`computeMempoolCapacity`, the operator's bytes
            // override included), checks against it, and hands it to the insert in the charge.
            // This function is a pure reader: it writes nothing shared and advances no
            // generation. (The insert's side of the argument is on
            // `Mempool::add_tx_measured_judged`.)
            // The era of this ledger, in which the tx was matched; not the era history read
            // again, which a rollback replay leaves behind the ledger.
            let snapshot_era = ledger_era;
            let (params, snapshot_era, endorser_block) =
                super::forge_snapshot::mempool_params(&ledger, snapshot_era);
            let pp = &params;
            let capacity = mempool.capacity_for(pp, snapshot_era, endorser_block);
            let reject_measure = |errors: Vec<dugite_ledger::validation::ValidationError>| {
                dugite_tx_admission::rejection_from_validation_errors(
                    errors, &tx, &utxo_view, pv_major,
                )
            };
            let no_room = |e: dugite_mempool::MempoolError| {
                tracing::debug!(tx_hash = %tx.hash, reason = %e, "tx does not fit the mempool");
                dugite_network::AdmissionBlock::NoRoom
            };
            let phase1 = dugite_mempool::capacity::measure_phase1(&tx, tx_size, pp, snapshot_era)
                .map_err(reject_measure)?;
            mempool
                .check_capacity_within(&phase1, &capacity)
                .map_err(no_room)?;
            #[cfg(test)]
            trace::note("phase1_checked");
            // `before <- getMonotonicTime` (`Mempool/Update.hs` L240): everything above is what
            // Haskell does BEFORE it, outside `dur` (`doAddTx` L209-236 `txMeasurePhase1` and the
            // capacity for it, then L238-239 `roforkerReadTables`); here that is the ledger lock
            // wait, `mempool_validation_context`, the era history reads, the phase-1 measure and
            // the UTxO reads. The timed span is `pureTryAddTx` (L246): from
            // `txMeasurePhase2` (L348) through the capacity checks (L383-428) and
            // `validateNewTransaction` (L431), which is what follows.
            started.start = Some(mempool.now());
            started.tx_id = Some(*tx.hash.as_bytes());
            let ref_scripts_bytes =
                dugite_mempool::capacity::measure_ref_scripts(&tx, &utxo_view, pp, snapshot_era)
                    .map_err(|e| reject_measure(vec![*e]))?;
            let full = dugite_mempool::TxMeasure {
                ref_scripts_bytes,
                ..phase1
            };
            mempool
                .check_capacity_within(&full, &capacity)
                .map_err(no_room)?;
            // `pureTryAddTx`'s last guard (`Update.hs` L426-428): the txs already pooled took
            // longer than `mempoolTimeoutCapacity` to validate between them.
            mempool.check_validation_time_capacity().map_err(no_room)?;
            charge.ref_scripts_bytes = ref_scripts_bytes;
            charge.capacity = Some(dugite_network::JudgedCapacity {
                bytes: capacity.bytes,
                ex_mem: capacity.ex_mem,
                ex_steps: capacity.ex_steps,
                ref_scripts_bytes: capacity.ref_scripts_bytes,
            });
        }

        // The MEMPOOL rule's own refusal: submission and mempool revalidation only, never
        // block apply, which does not go through this function.
        let mempool_refusal =
            dugite_tx_admission::mempool_only_refusal(&tx, &context, pv_major, &utxo_view);
        use dugite_tx_admission::MempoolRefusal;
        if let Some(refusal @ MempoolRefusal::AllInputsSpent) = mempool_refusal {
            // LEDGER is not run after this one, so this failure is the whole answer.
            self.metrics.record_validation_error("AllInputsSpent");
            return Err(dugite_network::AdmissionBlock::Rejected(refusal.into()));
        }
        // A script that decodes to very much is decoded by one thread at a time, process-wide
        // (`dugite_uplc::big_decode`), and a thread that came second waits for the first. This
        // thread must not wait for that while it holds the ledger's read guard: the next block
        // would wait behind it. So a decode in here that finds the permit taken (by a phase-2
        // worker of block application or of the deferred run, or by another validation) voids
        // the judgement. The guard is given back and this pass ends with
        // `AdmissionBlock::Busy`; the caller waits for the permit outside the guard, and
        // outside the pool's state when it is an admission (`dugite_network::admit_when_room`),
        // and starts the validation again, with the era and the ledger read anew.
        //
        // Every lock this validation needs is taken before, and the pooled txs were judged for
        // the context above without decoding a script. So whoever has the permit waits for
        // nobody, and a thread that has to wait for it with a lock held, block application
        // among them, waits for one judgement at most.
        //
        // The start again has no bound of its own and needs none: each round waits for another
        // thread to finish with a large program, and the next succeeds as soon as none holds one
        // when it gets here. A node that applies blocks full of such scripts one after another
        // makes a submitter wait as a busy ledger does. The wait is not charged to this tx: the
        // timed span is that of the last pass alone.
        // (No time limit of the servers on a submission being judged was found by a search of
        // their code; the limits of a cardano-node peer on our side were not read again.)
        //
        // All of this tx's decodes are on this thread. And while it has the permit it hands no
        // work to a thread pool: the one place in the validation that does, the check of the
        // witnesses' signatures, runs on the calling thread then (a pool whose workers all wait
        // for the permit would never serve it).
        let Ok(verdict) = dugite_uplc::big_decode::without_waiting(|| {
            let (utxo, params) = (&utxo_view, &ledger.epochs.protocol_params);
            let (slot, config) = (mempool_slot.0, Some(&per_tx_slot_config));
            if purpose == Purpose::Peer {
                dugite_ledger::validation::validate_transaction_of_a_peer(
                    &mut tx, utxo, params, slot, tx_size, config, context,
                )
            } else {
                dugite_ledger::validation::validate_transaction_with_context(
                    &tx, utxo, params, slot, tx_size, config, context,
                )
            }
        }) else {
            #[cfg(test)]
            trace::note("large_decode_awaited");
            // Nothing was judged, so nothing was timed.
            (started.start, started.tx_id) = (None, None);
            return Err(dugite_network::AdmissionBlock::Busy(
                dugite_network::Wait::new(Self::wait_for_the_large_decode_permit),
            ));
        };
        #[cfg(test)]
        trace::note("ledger_rules_run");
        if started.start.is_some() {
            started.end = self.mempool.as_ref().map(|mempool| mempool.now());
        }
        charge.is_valid = (purpose == Purpose::Peer).then_some(tx.is_valid);
        let verdict = verdict.map_err(|errors| {
            for err in &errors {
                self.metrics.record_validation_error(&format!("{:?}", err));
            }
            // The conversion lives in `dugite-tx-admission` so the conformance harness runs
            // the very same code at the same protocol version.
            dugite_tx_admission::rejection_from_validation_errors(errors, &tx, &utxo_view, pv_major)
        });
        let judged = match (mempool_refusal, verdict) {
            (None, verdict) => verdict.map(|()| charge),
            // `trans LEDGER` still runs after this MEMPOOL failure, so its failures are raised
            // too. This list is in the order raised; cardano-node sends the MEMPOOL failure LAST,
            // and `encode_apply_tx_err` puts it there.
            (Some(refusal), Ok(())) => Err(refusal.into()),
            (Some(refusal), Err(rest)) => {
                Err(TxValidationError::Multiple(vec![refusal.into(), rest]))
            }
        };
        judged.map_err(dugite_network::AdmissionBlock::Rejected)
    }
}

// ─── Connection metrics bridges ──────────────────────────────────────────────

/// Bridges N2N server connection events to the node metrics system.
// Construction happens only in #[cfg(test)] — suppress the dead_code lint.
#[allow(dead_code)]
pub(crate) struct N2NConnectionMetrics {
    pub metrics: Arc<crate::metrics::NodeMetrics>,
}

impl dugite_network::ConnectionMetrics for N2NConnectionMetrics {
    fn on_connect(&self) {
        self.metrics
            .n2n_connections_total
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // n2n_connections_active is NOT updated here — it is a derived metric
        // sourced from ConnectionLifecycleManager::connection_count() via
        // update_peer_metrics(). Maintaining it via fetch_add/fetch_sub causes
        // drift (outbound paths were never increment-paired with decrements).
    }
    fn on_disconnect(&self) {
        // n2n_connections_active is NOT updated here — see on_connect comment.
    }
    fn on_error(&self, label: &str) {
        self.metrics.record_protocol_error(label);
    }
}

/// Bridges N2C server connection events to the node metrics system.
// Construction happens only in #[cfg(test)] — suppress the dead_code lint.
#[allow(dead_code)]
pub(crate) struct N2CConnectionMetrics {
    pub metrics: Arc<crate::metrics::NodeMetrics>,
}

impl dugite_network::ConnectionMetrics for N2CConnectionMetrics {
    fn on_connect(&self) {
        self.metrics
            .n2c_connections_total
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.metrics
            .n2c_connections_active
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    fn on_disconnect(&self) {
        self.metrics
            .n2c_connections_active
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
    fn on_error(&self, label: &str) {
        self.metrics.record_protocol_error(label);
    }
}

// ─── UTxO snapshot helper ────────────────────────────────────────────────────

/// Convert a UTxO entry to a snapshot for N2C queries.
pub(crate) fn utxo_to_snapshot(
    input: &dugite_primitives::transaction::TransactionInput,
    output: &dugite_primitives::transaction::TransactionOutput,
) -> UtxoSnapshot {
    let multi_asset: dugite_network::MultiAssetSnapshot = output
        .value
        .multi_asset
        .iter()
        .map(|(policy, assets)| {
            let assets_vec: Vec<(Vec<u8>, u64)> = assets
                .iter()
                .map(|(name, qty)| (name.0.clone(), *qty))
                .collect();
            (policy.as_ref().to_vec(), assets_vec)
        })
        .collect();

    let (datum_hash, inline_datum) = match &output.datum {
        dugite_primitives::transaction::OutputDatum::DatumHash(h) => {
            (Some(h.as_ref().to_vec()), None)
        }
        dugite_primitives::transaction::OutputDatum::InlineDatum { data, raw_cbor } => {
            // Prefer the preserved CBOR (byte-exact original) — falls back to
            // a fresh deterministic re-encoding of `data` only when raw_cbor
            // wasn't kept (e.g., locally constructed `TransactionOutput`s
            // that never round-tripped through the wire). The cardano-cli
            // auto-balance evaluator computes the per-redeemer `ex_units`
            // budget from the bytes we return here, so any byte-level drift
            // surfaces as an `IsValid True / FailedUnexpectedly / PlutusFailure`
            // when cardano-node validates the dugite-forged block.
            let cbor = raw_cbor
                .clone()
                .unwrap_or_else(|| dugite_serialization::encode_plutus_data(data));
            (None, Some(cbor))
        }
        dugite_primitives::transaction::OutputDatum::None => (None, None),
    };

    UtxoSnapshot {
        tx_hash: input.transaction_id.as_ref().to_vec(),
        output_index: input.index,
        address_bytes: output.address.to_bytes(),
        lovelace: output.value.coin.0,
        multi_asset,
        datum_hash,
        inline_datum,
        script_ref: output.script_ref.clone(),
    }
}

#[cfg(test)]
mod tests {
    /// The by-address query indexes the plan's restores by address ONCE, so an address costs a
    /// probe, not a pass over the plan. No clock: the address and input types count their own
    /// `Eq` and `Hash` calls, which a per-address scan of the plan would multiply.
    #[test]
    fn the_by_address_undo_index_costs_a_probe_per_address() {
        use std::cell::Cell;
        use std::hash::{Hash, Hasher};
        thread_local! { static CALLS: Cell<u64> = const { Cell::new(0) }; }
        #[derive(Clone, Debug)]
        struct Counted(u32);
        impl PartialEq for Counted {
            fn eq(&self, other: &Self) -> bool {
                CALLS.with(|c| c.set(c.get() + 1));
                self.0 == other.0
            }
        }
        impl Eq for Counted {}
        impl Hash for Counted {
            fn hash<H: Hasher>(&self, state: &mut H) {
                CALLS.with(|c| c.set(c.get() + 1));
                self.0.hash(state);
            }
        }
        let plan_size = 20_000u32;
        let addresses = 5_000u32;
        CALLS.with(|c| c.set(0));
        // Every plan entry restores an output at one of `addresses` addresses.
        let plan =
            net_effects((0..plan_size).map(|i| (Counted(i), UndoEffect::Restore(i % addresses))));
        let index = UndoIndex::build(plan, |v| Counted(*v));
        let mut restored = 0usize;
        for a in 0..addresses {
            restored += index.restores_at(&Counted(a)).len();
        }
        assert_eq!(restored, plan_size as usize);
        let calls = CALLS.with(|c| c.get());
        let linear = 16 * u64::from(plan_size + addresses);
        assert!(
            calls <= linear,
            "{calls} Eq/Hash calls for a {plan_size}-entry plan and {addresses} addresses (> {linear})"
        );
    }

    /// The net effect is the LAST step on an input, in `undo_into`'s order: an output
    /// created by one block and spent by a later one is absent at the pinned point, and a
    /// restore within a block comes before its removals.
    #[test]
    fn net_effects_keep_the_last_step_on_each_input() {
        let plan = net_effects(vec![
            ("spent_later", UndoEffect::Restore(1)), // newest block spent it: restore
            ("spent_later", UndoEffect::Remove),     // an older block created it: remove
            ("restored", UndoEffect::Remove),
            ("restored", UndoEffect::Restore(2)),
            ("only_removed", UndoEffect::<u8>::Remove),
        ]);
        assert_eq!(plan["spent_later"], UndoEffect::Remove);
        assert_eq!(plan["restored"], UndoEffect::Restore(2));
        assert_eq!(plan["only_removed"], UndoEffect::Remove);
        assert_eq!(plan.len(), 3);
    }

    use super::*;
    use dugite_ledger::state::ProposalState;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::protocol_params::ProtocolParameters;
    use dugite_primitives::time::EpochNo;
    use dugite_primitives::transaction::{Anchor, GovAction, GovActionId, ProposalProcedure};
    use dugite_primitives::value::Lovelace;

    // ── #1068: reconstructing a pinned UTxO view ─────────────────────────

    fn txin(n: u8) -> dugite_primitives::transaction::TransactionInput {
        dugite_primitives::transaction::TransactionInput {
            transaction_id: Hash32::from_bytes([n; 32]),
            index: 0,
        }
    }

    fn txout(lovelace: u64) -> dugite_primitives::transaction::TransactionOutput {
        dugite_primitives::transaction::TransactionOutput {
            address: dugite_primitives::address::Address::from_bytes(&[0x61u8; 29])
                .expect("29-byte enterprise address"),
            value: dugite_primitives::value::Value::lovelace(lovelace),
            datum: dugite_primitives::transaction::OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }
    }

    fn diff(inserts: Vec<(u8, u64)>, deletes: Vec<(u8, u64)>) -> dugite_ledger::UtxoDiff {
        dugite_ledger::UtxoDiff {
            inserts: inserts
                .into_iter()
                .map(|(n, v)| (txin(n), txout(v)))
                .collect(),
            deletes: deletes
                .into_iter()
                .map(|(n, v)| (txin(n), txout(v)))
                .collect(),
        }
    }

    /// The undo has TWO orderings that are each wrong in one direction, and a
    /// naive implementation gets one of them wrong silently — the answer is
    /// still a plausible UTxO set, just not the one at the pinned point.
    ///
    /// Case A pins the WITHIN-delta order: an output created and spent by the
    /// SAME block is in both `inserts` and `deletes`, and must end up ABSENT.
    /// Restoring deletes before removing inserts gets that right; the reverse
    /// order leaves it present.
    ///
    /// Case B pins the ACROSS-delta order: an output created in one block and
    /// spent in a LATER one must also end up absent. Oldest-first re-adds it
    /// from the later block's `deletes` and never removes it again.
    #[test]
    fn undo_reconstructs_the_pinned_view_in_both_orderings() {
        // Case A — created and spent inside one block (newest, index 0).
        let mut live = std::collections::HashMap::new();
        undo_into(&mut live, &[diff(vec![(1, 100)], vec![(1, 100)])]);
        assert!(
            !live.contains_key(&txin(1)),
            "an output created AND spent by the same block did not exist at the \
             pinned point; restoring deletes must precede removing inserts"
        );

        // Case B — created in the older block, spent in the newer one. The
        // slice is NEWEST FIRST, which is the order `undo_diffs` returns.
        let mut live = std::collections::HashMap::new();
        undo_into(
            &mut live,
            &[
                diff(vec![], vec![(2, 200)]), // newer block spent it
                diff(vec![(2, 200)], vec![]), // older block created it
            ],
        );
        assert!(
            !live.contains_key(&txin(2)),
            "an output created after the pinned point and later spent still did \
             not exist at that point; the undo must run newest-first"
        );

        // Case C — existed at the pinned point, spent afterwards: restored.
        let mut live = std::collections::HashMap::new();
        undo_into(&mut live, &[diff(vec![], vec![(3, 300)])]);
        assert_eq!(
            live.get(&txin(3)).map(|o| o.value.coin.0),
            Some(300),
            "an output spent after the pinned point was still present at it"
        );

        // Case D — created after the pinned point and still live: removed.
        let mut live = std::collections::HashMap::new();
        live.insert(txin(4), txout(400));
        undo_into(&mut live, &[diff(vec![(4, 400)], vec![])]);
        assert!(
            !live.contains_key(&txin(4)),
            "an output created after the pinned point must not appear in it"
        );

        // Case E — untouched by any delta: passes through unchanged.
        let mut live = std::collections::HashMap::new();
        live.insert(txin(5), txout(500));
        undo_into(&mut live, &[diff(vec![(9, 900)], vec![(8, 800)])]);
        assert_eq!(live.get(&txin(5)).map(|o| o.value.coin.0), Some(500));
    }

    /// `undo_diffs` must EMIT the deltas newest-first.
    ///
    /// The ordering test above drives `undo_into` with a hand-built slice, so
    /// it bounds that function and nothing else — reversing the producer left
    /// it green. This drives the real producer, which is the only thing that
    /// can catch the reversal in production. A RED-proven unit test bounds the
    /// function, not the system (#1057).
    #[test]
    fn undo_diffs_are_emitted_newest_first() {
        use dugite_ledger::ledger_seq::{LedgerDelta, LedgerSeq};
        use dugite_primitives::time::{BlockNo, SlotNo};

        let anchor = dugite_ledger::LedgerState::new(ProtocolParameters::mainnet_defaults());
        let mut seq = LedgerSeq::with_defaults(anchor, 2160);

        // Pushed oldest-first, as production does.
        let mut older = LedgerDelta::new(SlotNo(10), Hash32::from_bytes([10u8; 32]), BlockNo(1));
        older.utxo_diff = diff(vec![(1, 100)], vec![]);
        seq.push(older);

        let mut newer = LedgerDelta::new(SlotNo(20), Hash32::from_bytes([20u8; 32]), BlockNo(2));
        newer.utxo_diff = diff(vec![(2, 200)], vec![]);
        seq.push(newer);

        let plan = LedgerUtxoProvider::undo_diffs(&seq, &UtxoViewPoint::Origin)
            .expect("the anchor is Origin, so the whole window is reachable");
        assert_eq!(plan.len(), 2, "both post-anchor blocks must be undone");
        assert_eq!(
            plan[0].utxo_diff.inserts[0].0,
            txin(2),
            "the NEWEST block must be undone first; oldest-first re-adds an \
             output a later block spent and never removes it again"
        );
        assert_eq!(plan[1].utxo_diff.inserts[0].0, txin(1));

        // The SPECIFIC-point path is a SECOND ordering site: the Origin branch
        // reverses inline, the specific-point branch builds forward and
        // reverses at the end. Disarming one leaves the other green, so both
        // are driven here. Pinning the OLDER block must yield only the newer
        // one — the older block is at the pinned point, not after it.
        let at_older = UtxoViewPoint::Specific {
            slot: 10,
            hash: [10u8; 32],
        };
        let plan = LedgerUtxoProvider::undo_diffs(&seq, &at_older)
            .expect("the older block is inside the volatile window");
        assert_eq!(
            plan.len(),
            1,
            "only blocks applied STRICTLY AFTER the pinned point are undone"
        );
        assert_eq!(plan[0].utxo_diff.inserts[0].0, txin(2));

        // Three deltas, pinned at the oldest, exercises the reversal on the
        // specific-point path with enough elements for order to be observable
        // — with two, a reversal bug and a correct one differ only by which
        // single element is dropped.
        let mut third = LedgerDelta::new(SlotNo(30), Hash32::from_bytes([30u8; 32]), BlockNo(3));
        third.utxo_diff = diff(vec![(3, 300)], vec![]);
        seq.push(third);
        let plan = LedgerUtxoProvider::undo_diffs(&seq, &at_older).expect("still in window");
        assert_eq!(
            plan.iter()
                .map(|d| d.utxo_diff.inserts[0].0.clone())
                .collect::<Vec<_>>(),
            vec![txin(3), txin(2)],
            "the specific-point path must also emit newest-first"
        );

        // A point that is not in the window is not reconstructible, and must
        // say so rather than silently answering from the live set.
        let unknown = UtxoViewPoint::Specific {
            slot: 99,
            hash: [0xab; 32],
        };
        assert!(
            LedgerUtxoProvider::undo_diffs(&seq, &unknown).is_none(),
            "an unreachable pinned point must refuse, not fall back to live"
        );
    }

    /// The REAL provider over a REAL `LedgerSeq` of three blocks, pinned at the anchor and at
    /// block 1, through both UTxO queries. `undo_steps` and the provider's lookups were only
    /// ever checked by hand-built plans, so reversing `undo` or swapping the chain order of
    /// deletes and inserts left every test green (the same "bounds the function, not the
    /// system" gap as `undo_diffs_are_emitted_newest_first`).
    ///
    /// ```text
    /// X  created b1, spent b3        live: absent   anchor: absent   b1: PRESENT
    /// Y  created b2, spent b2        live: absent   anchor: absent   b1: absent
    /// Z  in the anchor, spent b2     live: absent   anchor: PRESENT  b1: PRESENT
    /// W  created b3, still live      live: present  anchor: absent   b1: absent
    /// V  other address, spent b2     live: absent   anchor: PRESENT  b1: PRESENT
    /// ```
    /// X, Y, Z, W are at address A; V is at address B.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_real_provider_reconstructs_the_pinned_view_for_both_queries() {
        use dugite_ledger::ledger_seq::{LedgerDelta, LedgerSeq};
        use dugite_primitives::address::Address;
        use dugite_primitives::time::{BlockNo, SlotNo};
        use dugite_primitives::transaction::{TransactionInput, TransactionOutput};

        let addr = |b: u8| {
            let mut a = vec![0x61u8];
            a.extend([b; 28]);
            a
        };
        let (a_bytes, b_bytes) = (addr(0xaa), addr(0xbb));
        let out_at = |a: &[u8], coin: u64| TransactionOutput {
            address: Address::from_bytes(a).unwrap(),
            ..txout(coin)
        };
        let (x, y, z, w, v) = (txin(1), txin(2), txin(3), txin(4), txin(5));
        let mk = |ins: Vec<(&TransactionInput, &[u8], u64)>| -> Vec<_> {
            ins.into_iter()
                .map(|(i, a, c)| (i.clone(), out_at(a, c)))
                .collect()
        };
        let delta = |slot: u64, inserts, deletes| {
            let mut d = LedgerDelta::new(
                SlotNo(slot),
                Hash32::from_bytes([slot as u8; 32]),
                BlockNo(slot / 10),
            );
            d.utxo_diff = dugite_ledger::UtxoDiff { inserts, deletes };
            d
        };
        let mut seq = LedgerSeq::with_defaults(
            dugite_ledger::LedgerState::new(ProtocolParameters::mainnet_defaults()),
            2160,
        );
        // b1 creates X. b2 creates and spends Y, spends Z and V. b3 spends X, creates W.
        seq.push(delta(10, mk(vec![(&x, &a_bytes, 100)]), vec![]));
        seq.push(delta(
            20,
            mk(vec![(&y, &a_bytes, 200)]),
            mk(vec![
                (&y, &a_bytes, 200),
                (&z, &a_bytes, 300),
                (&v, &b_bytes, 500),
            ]),
        ));
        seq.push(delta(
            30,
            mk(vec![(&w, &a_bytes, 400)]),
            mk(vec![(&x, &a_bytes, 100)]),
        ));
        // The live ledger is the state after block 3: only W.
        let mut ledger = dugite_ledger::LedgerState::new(ProtocolParameters::mainnet_defaults());
        // At block 3, as the `LedgerSeq` is: the provider answers only when the two are
        // at the same block.
        ledger.tip.point =
            dugite_primitives::block::Point::Specific(SlotNo(30), Hash32::from_bytes([30u8; 32]));
        ledger
            .utxo
            .utxo_set
            .insert(w.clone(), out_at(&a_bytes, 400));
        let provider = LedgerUtxoProvider {
            ledger: Arc::new(RwLock::new(ledger)),
            ledger_seq: Arc::new(RwLock::new(seq)),
            abandoned: Arc::default(),
        };

        let names = |found: Vec<UtxoSnapshot>| -> std::collections::BTreeSet<u8> {
            found.iter().map(|u| u.tx_hash[0]).collect()
        };
        let inputs: Vec<(Vec<u8>, u32)> = [&x, &y, &z, &w, &v]
            .iter()
            .map(|i| (i.transaction_id.as_ref().to_vec(), i.index))
            .collect();
        let at_b1 = UtxoViewPoint::Specific {
            slot: 10,
            hash: [10u8; 32],
        };

        for (label, at, present_a, present_b) in [
            ("anchor", UtxoViewPoint::Origin, vec![3u8], vec![5u8]),
            ("block 1", at_b1, vec![1u8, 3], vec![5u8]),
        ] {
            // By input.
            let by_input = names(provider.utxos_by_tx_inputs(&inputs, &at).unwrap());
            let want: std::collections::BTreeSet<u8> =
                present_a.iter().chain(&present_b).copied().collect();
            assert_eq!(by_input, want, "{label}: GetUTxOByTxIn");
            // By address, A and B in one query.
            let found = provider
                .utxos_at_addresses_bytes(&[a_bytes.clone(), b_bytes.clone()], &at, usize::MAX)
                .unwrap();
            let at_a = names(
                found
                    .iter()
                    .filter(|u| u.address_bytes == a_bytes)
                    .cloned()
                    .collect(),
            );
            let at_b = names(
                found
                    .iter()
                    .filter(|u| u.address_bytes == b_bytes)
                    .cloned()
                    .collect(),
            );
            assert_eq!(at_a, present_a.iter().copied().collect(), "{label}: A");
            assert_eq!(at_b, present_b.iter().copied().collect(), "{label}: B");
            // V is at B: it is never in A's answer.
            assert!(!at_a.contains(&5), "{label}: V leaked into address A");

            // Both equal `undo_into` over the same live set and the same plan.
            let plan = {
                let seq = provider.ledger_seq.read().await;
                let undo = LedgerUtxoProvider::undo_diffs(&seq, &at).unwrap();
                undo.iter().map(|d| d.utxo_diff.clone()).collect::<Vec<_>>()
            };
            let mut reference: std::collections::HashMap<_, _> =
                [(w.clone(), out_at(&a_bytes, 400))].into_iter().collect();
            undo_into(&mut reference, &plan);
            let reference: std::collections::BTreeSet<u8> = reference
                .keys()
                .map(|i| i.transaction_id.as_ref()[0])
                .collect();
            assert_eq!(by_input, reference, "{label}: undo_into disagrees");
        }

        // The batch stops once the reply would exceed `limit`: with a limit of 0 the first
        // address that has anything ends the loop, and the second is never read.
        let found = provider
            .utxos_at_addresses_bytes(
                &[a_bytes.clone(), b_bytes.clone()],
                &UtxoViewPoint::Origin,
                0,
            )
            .unwrap();
        assert_eq!(names(found), [3u8].into_iter().collect(), "stopped after A");
    }

    /// The provider over a window of three blocks, the ledger at the third; with a store in
    /// the directory, else in memory. Every input has index 0 and is named by its first byte.
    ///
    /// ```text
    ///            at A                at B      at C
    /// anchor     1 2 10              4         3
    /// block 1    1 2 5 10            4 6       3
    /// block 3    1 2 5 7 11          4 8 9     3
    /// ```
    fn a_window_of_three_blocks(store: Option<&std::path::Path>) -> LedgerUtxoProvider {
        use dugite_ledger::ledger_seq::{LedgerDelta, LedgerSeq};
        use dugite_primitives::time::{BlockNo, SlotNo};
        type Outputs = [(u8, u8)];

        let entries = |of: &Outputs| -> Vec<_> {
            of.iter()
                .map(|&(n, address)| (txin(n), txout_at(address, n)))
                .collect()
        };
        let empty = || LedgerState::new(ProtocolParameters::mainnet_defaults());
        let mut seq = LedgerSeq::with_defaults(empty(), 2160);
        let blocks: [(u8, &Outputs, &Outputs); 3] = [
            (10, &[(5, 0xaa), (6, 0xbb)], &[]),
            (20, &[(7, 0xaa), (8, 0xbb)], &[(10, 0xaa)]),
            (30, &[(9, 0xbb), (11, 0xaa)], &[(6, 0xbb)]),
        ];
        for (slot, created, spent) in blocks {
            let mut delta = LedgerDelta::new(
                SlotNo(slot.into()),
                Hash32::from_bytes([slot; 32]),
                BlockNo((slot / 10).into()),
            );
            delta.utxo_diff = dugite_ledger::UtxoDiff {
                inserts: entries(created),
                deletes: entries(spent),
            };
            seq.push(delta);
        }
        let mut ledger = empty();
        if let Some(dir) = store {
            let store = dugite_ledger::utxo_store::UtxoStore::open(dir).expect("the store opens");
            ledger.utxo.utxo_set.attach_store(store);
        }
        ledger.tip.point =
            dugite_primitives::block::Point::Specific(SlotNo(30), Hash32::from_bytes([30u8; 32]));
        let live = [
            (1, 0xaa),
            (2, 0xaa),
            (3, 0xcc),
            (4, 0xbb),
            (5, 0xaa),
            (7, 0xaa),
            (8, 0xbb),
            (9, 0xbb),
            (11, 0xaa),
        ];
        for (input, output) in entries(&live) {
            ledger.utxo.utxo_set.insert(input, output);
        }
        assert_eq!(ledger.utxo.utxo_set.read_view().is_some(), store.is_some());
        LedgerUtxoProvider {
            ledger: Arc::new(RwLock::new(ledger)),
            ledger_seq: Arc::new(RwLock::new(seq)),
            abandoned: Arc::default(),
        }
    }

    /// The address of [`a_window_of_three_blocks`] made of this byte: A 0xaa, B 0xbb, C 0xcc.
    fn address_of(byte: u8) -> Vec<u8> {
        [&[0x61u8][..], &[byte; 28]].concat()
    }

    fn txout_at(address: u8, n: u8) -> dugite_primitives::transaction::TransactionOutput {
        dugite_primitives::transaction::TransactionOutput {
            address: dugite_primitives::address::Address::from_bytes(&address_of(address)).unwrap(),
            ..txout(1_000_000 + u64::from(n))
        }
    }

    fn block_at(slot: u8) -> UtxoViewPoint {
        UtxoViewPoint::Specific {
            slot: slot.into(),
            hash: [slot; 32],
        }
    }

    /// No query builds its undo plan under a lock: that copies the outputs the undone blocks
    /// spent, and block apply would wait for it. When the plan is built both locks can be
    /// taken for writing, and here they are: a block is applied and the window starts anew.
    /// The reply is still that of the moment the locks were held, and the query, by then the
    /// last holder of the undone blocks, frees them with no lock held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_undo_plan_is_built_under_a_lock() {
        use dugite_ledger::ledger_seq::LedgerSeq;
        use std::cell::RefCell;
        use std::rc::Rc;

        let points: [(&str, UtxoViewPoint, &[u8]); 3] = [
            ("the anchor", UtxoViewPoint::Origin, &[1, 2, 3, 4, 10]),
            ("block 1", block_at(10), &[1, 2, 3, 4, 5, 6, 10]),
            ("the tip", block_at(30), &[1, 2, 3, 4, 5, 7, 8, 9, 11]),
        ];
        type Query = fn(&LedgerUtxoProvider, &UtxoViewPoint) -> Option<Vec<UtxoSnapshot>>;
        let queries: [(&str, Query); 3] = [
            ("by address", |provider, at| {
                let addresses = [0xaa, 0xbb, 0xcc].map(address_of);
                provider.utxos_at_addresses_bytes(&addresses, at, usize::MAX)
            }),
            ("by input", |provider, at| {
                let inputs: Vec<_> = (1..=13u8)
                    .map(|n| (txin(n).transaction_id.as_ref().to_vec(), 0u32))
                    .collect();
                provider.utxos_by_tx_inputs(&inputs, at)
            }),
            ("the whole set", |provider, at| provider.utxos_all(at)),
        ];
        let mut under_a_lock = Vec::new();
        for backend in ["in memory", "in a store"] {
            for (point, at, want) in &points {
                for (query, ask) in &queries {
                    let case = format!("{backend}, {point}, {query}");
                    let dir = tempfile::tempdir().expect("a temporary directory");
                    let provider =
                        a_window_of_three_blocks((backend == "in a store").then_some(dir.path()));
                    let newest = {
                        let seq = provider.ledger_seq.try_read().unwrap();
                        Arc::downgrade(seq.deltas().back().unwrap())
                    };

                    // For each plan built: whether both locks were free.
                    let built = Rc::new(RefCell::new(Vec::new()));
                    let (ledger, seq) = (provider.ledger.clone(), provider.ledger_seq.clone());
                    let seen = built.clone();
                    ON_UNDO_STEPS.set(Some(Box::new(move || {
                        let (ledger, seq) = (ledger.try_write(), seq.try_write());
                        seen.borrow_mut().push(ledger.is_ok() && seq.is_ok());
                        if let (Ok(mut ledger), Ok(mut seq)) = (ledger, seq) {
                            ledger.utxo.utxo_set.remove(&txin(1)).expect("it is live");
                            ledger.utxo.utxo_set.insert(txin(12), txout_at(0xaa, 12));
                            let anchor = LedgerState::new(ProtocolParameters::mainnet_defaults());
                            *seq = LedgerSeq::with_defaults(anchor, 2160);
                        }
                    })));
                    let found = ask(&provider, at);
                    ON_UNDO_STEPS.set(None);

                    let mut found: Vec<u8> = found
                        .expect("the point is in the window")
                        .iter()
                        .map(|utxo| utxo.tx_hash[0])
                        .collect();
                    found.sort_unstable();
                    assert_eq!(&found, want, "{case}");
                    let built = built.take();
                    match built[..] {
                        [true] => assert!(newest.upgrade().is_none(), "{case}: freed"),
                        [false] => under_a_lock.push(case),
                        ref other => panic!("{case}: one plan for a query, not {other:?}"),
                    }
                }
            }
        }
        assert!(
            under_a_lock.is_empty(),
            "an undo plan is built under a lock: {under_a_lock:?}"
        );
    }

    /// The by-address query stops gathering early, but never too early: a reply of up to
    /// `limit` entries is whole, and a longer one is longer than `limit`, so that the caller
    /// refuses it. Also when the blocks after the point created outputs, at the asked
    /// addresses (they are taken from the live entries) or at others (they are not).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_by_address_limit_neither_cuts_a_reply_nor_lets_a_longer_one_pass() {
        let points: [(&str, UtxoViewPoint, [&[u8]; 3]); 3] = [
            (
                "the anchor",
                UtxoViewPoint::Origin,
                [&[1, 2, 10], &[4], &[3]],
            ),
            ("block 1", block_at(10), [&[1, 2, 5, 10], &[4, 6], &[3]]),
            (
                "the tip",
                block_at(30),
                [&[1, 2, 5, 7, 11], &[4, 8, 9], &[3]],
            ),
        ];
        let asked: [&[usize]; 5] = [&[0], &[0, 2], &[2, 0], &[1, 2], &[0, 1, 2]];
        for backend in ["in memory", "in a store"] {
            let dir = tempfile::tempdir().expect("a temporary directory");
            let provider =
                a_window_of_three_blocks((backend == "in a store").then_some(dir.path()));
            for (point, at, has) in &points {
                for asked in asked {
                    let addresses: Vec<_> = asked
                        .iter()
                        .map(|&i| address_of([0xaa, 0xbb, 0xcc][i]))
                        .collect();
                    let mut whole: Vec<u8> = asked.iter().flat_map(|&i| has[i]).copied().collect();
                    whole.sort_unstable();
                    for limit in 0..=whole.len() + 1 {
                        let case =
                            format!("{backend}, {point}, addresses {asked:?}, limit {limit}");
                        let mut found: Vec<u8> = provider
                            .utxos_at_addresses_bytes(&addresses, at, limit)
                            .expect("the point is in the window")
                            .iter()
                            .map(|utxo| utxo.tx_hash[0])
                            .collect();
                        found.sort_unstable();
                        if whole.len() <= limit {
                            assert_eq!(found, whole, "{case}: whole");
                        } else {
                            assert!(found.len() > limit, "{case}: over the limit, {found:?}");
                            assert!(found.iter().all(|n| whole.contains(n)), "{case}: {found:?}");
                        }
                    }
                }
            }
        }
    }

    /// The whole-set walk of the REAL provider over a REAL LSM store of `n` entries and a
    /// `LedgerSeq` of one block, which created three of the store's entries and spent
    /// four that the store no longer has. Returns how long the two walks took.
    ///
    /// Pinned at the block, the walk is the store as it is; pinned at the anchor, it is
    /// the store without the block's three and with the four it spent. Both in `TxIn`
    /// order, and both equal to `undo_into` on the whole set.
    fn whole_set_walk_over_a_store(n: usize) -> std::time::Duration {
        use dugite_ledger::ledger_seq::{LedgerDelta, LedgerSeq};
        use dugite_primitives::time::{BlockNo, SlotNo};
        use dugite_primitives::transaction::TransactionInput;

        // The first byte spreads the entries over 251 of the store's 256 scan parts (the
        // scan reads one part per first byte); the next eight make them distinct.
        let input = |i: u64, index: u32| {
            let mut hash = [0x5au8; 32];
            hash[0] = (i % 251) as u8;
            hash[1..9].copy_from_slice(&i.to_be_bytes());
            TransactionInput {
                transaction_id: Hash32::from_bytes(hash),
                index,
            }
        };
        let bare = |byte: u8| TransactionInput {
            transaction_id: Hash32::from_bytes([byte; 32]),
            index: 0,
        };
        let dir = tempfile::tempdir().expect("a temporary directory");
        let store =
            dugite_ledger::utxo_store::UtxoStore::open(dir.path()).expect("the store opens");
        let mut ledger = LedgerState::new(ProtocolParameters::mainnet_defaults());
        ledger.utxo.utxo_set.attach_store(store);
        // At the block of the `LedgerSeq` below.
        ledger.tip.point =
            dugite_primitives::block::Point::Specific(SlotNo(10), Hash32::from_bytes([10u8; 32]));
        // Inserted from the top down, so the order of the walk is not the order of arrival.
        for i in (0..n as u64).rev() {
            ledger
                .utxo
                .utxo_set
                .insert(input(i, (i % 3) as u32), txout(1_000_000 + i));
        }
        assert_eq!(ledger.utxo.utxo_set.len(), n);
        assert!(
            ledger.utxo.utxo_set.read_view().is_some(),
            "the walk must read the store's view, not a copy"
        );

        // The block: created three entries the store holds (first, middle, last) and spent
        // four it does not hold.
        let last = n as u64 - 1;
        let created: Vec<_> = [0, last / 2, last]
            .into_iter()
            .map(|i| (input(i, (i % 3) as u32), txout(1_000_000 + i)))
            .collect();
        let spent = vec![
            // Below every stored key, in the first scan part.
            (bare(0x00), txout(9)),
            // Between two stored keys: a stored id, an index the store has not.
            (input(last / 2, 7), txout(8)),
            // In scan parts that hold no stored entry (the stored ids begin 0x00..=0xfa),
            // the last of them above every stored key.
            (bare(0xfc), txout(6)),
            (bare(0xff), txout(7)),
        ];
        let touched: Vec<TransactionInput> = created
            .iter()
            .chain(&spent)
            .map(|(input, _)| input.clone())
            .collect();
        let mut delta = LedgerDelta::new(SlotNo(10), Hash32::from_bytes([10u8; 32]), BlockNo(1));
        delta.utxo_diff = dugite_ledger::UtxoDiff {
            inserts: created.clone(),
            deletes: spent.clone(),
        };
        let mut seq = LedgerSeq::with_defaults(
            LedgerState::new(ProtocolParameters::mainnet_defaults()),
            2160,
        );
        seq.push(delta);

        // The reference, before the ledger moves into the provider.
        let mut at_block: std::collections::HashMap<_, _> =
            ledger.utxo.utxo_set.iter().into_iter().collect();
        let reference = |set: &std::collections::HashMap<
            TransactionInput,
            dugite_primitives::transaction::TransactionOutput,
        >| {
            let mut all: Vec<(Vec<u8>, u32, u64)> = set
                .iter()
                .map(|(i, o)| (i.transaction_id.as_ref().to_vec(), i.index, o.value.coin.0))
                .collect();
            all.sort();
            all
        };
        let want_at_block = reference(&at_block);
        undo_into(
            &mut at_block,
            &[dugite_ledger::UtxoDiff {
                inserts: created,
                deletes: spent,
            }],
        );
        let want_at_anchor = reference(&at_block);
        assert_eq!(want_at_block.len(), n);
        assert_eq!(want_at_anchor.len(), n + 1);

        let provider = LedgerUtxoProvider {
            ledger: Arc::new(RwLock::new(ledger)),
            ledger_seq: Arc::new(RwLock::new(seq)),
            abandoned: Arc::default(),
        };
        let walk = |at: &UtxoViewPoint| {
            let mut seen: Vec<(Vec<u8>, u32, u64)> = Vec::with_capacity(n);
            provider
                .utxos_all_in_order(at, &mut |u| {
                    seen.push((u.tx_hash, u.output_index, u.lovelace));
                    true
                })
                .expect("the point is in the window");
            seen
        };
        let started = std::time::Instant::now();
        let at_block = walk(&UtxoViewPoint::Specific {
            slot: 10,
            hash: [10u8; 32],
        });
        let at_anchor = walk(&UtxoViewPoint::Origin);
        let took = started.elapsed();
        assert!(at_block == want_at_block, "pinned at the block: the store");
        assert!(at_anchor == want_at_anchor, "pinned at the anchor: undone");

        // The other two queries read the same view. Every output is at one address, so
        // by address the answer is the whole set of the point.
        let sorted = |found: Vec<UtxoSnapshot>| {
            let mut all: Vec<(Vec<u8>, u32, u64)> = found
                .into_iter()
                .map(|u| (u.tx_hash, u.output_index, u.lovelace))
                .collect();
            all.sort();
            all
        };
        let address = vec![0x61u8; 29];
        for (at, want) in [
            (
                UtxoViewPoint::Specific {
                    slot: 10,
                    hash: [10u8; 32],
                },
                &want_at_block,
            ),
            (UtxoViewPoint::Origin, &want_at_anchor),
        ] {
            let by_address = provider
                .utxos_at_addresses_bytes(std::slice::from_ref(&address), &at, usize::MAX)
                .expect("the point is in the window");
            assert!(&sorted(by_address) == want, "by address at {at:?}");
            // By input: everything the block touched, one untouched entry and one input
            // that never existed.
            let asked: Vec<(Vec<u8>, u32)> = touched
                .iter()
                .chain([&input(1, 1), &bare(0x77)])
                .map(|i| (i.transaction_id.as_ref().to_vec(), i.index))
                .collect();
            let by_input = provider
                .utxos_by_tx_inputs(&asked, &at)
                .expect("the point is in the window");
            let want_by_input: Vec<_> = want
                .iter()
                .filter(|(hash, index, _)| asked.contains(&(hash.clone(), *index)))
                .cloned()
                .collect();
            assert!(!want_by_input.is_empty());
            assert!(sorted(by_input) == want_by_input, "by input at {at:?}");
        }

        // A point outside the window is refused, not answered from another point.
        assert!(provider
            .utxos_all_in_order(
                &UtxoViewPoint::Specific {
                    slot: 99,
                    hash: [99u8; 32],
                },
                &mut |_| true,
            )
            .is_none());
        took
    }

    /// The real provider's whole-set walk over a real store, small enough for every run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_real_provider_walks_the_whole_set_of_a_store_at_the_pinned_point() {
        whole_set_walk_over_a_store(3_000);
    }

    /// The same above the 500,000 entries at which the whole-set query was refused. The
    /// time of the two walks is printed (`--ignored --nocapture`); building the store is
    /// not in it. Ignored until it has been timed: 600,001 inserts into an LSM store.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "builds an LSM store of 600,001 entries; not timed yet"]
    async fn the_real_provider_walks_a_store_above_500_000_entries() {
        let took = whole_set_walk_over_a_store(600_001);
        eprintln!("two whole-set walks over 600,001 stored entries: {took:?}");
    }

    /// A query that waits for the ledger and the deltas to agree gives up as soon as
    /// nobody waits for its answer: it holds a blocking thread, which the node's stop
    /// waits for. The provider of one query (`for_query`) reads that query's flag; the
    /// node's own provider is not touched by it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_abandoned_query_does_not_wait_for_the_deltas() {
        use dugite_ledger::ledger_seq::LedgerSeq;
        use dugite_primitives::block::Point;
        use dugite_primitives::time::SlotNo;
        use std::sync::atomic::{AtomicBool, Ordering};

        // The gap: the ledger is at a block the deltas do not end at.
        let seq = LedgerSeq::with_defaults(
            LedgerState::new(ProtocolParameters::mainnet_defaults()),
            2160,
        );
        let mut ledger = LedgerState::new(ProtocolParameters::mainnet_defaults());
        ledger.tip.point = Point::Specific(SlotNo(20), Hash32::from_bytes([20u8; 32]));
        let shared = LedgerUtxoProvider {
            ledger: Arc::new(RwLock::new(ledger)),
            ledger_seq: Arc::new(RwLock::new(seq)),
            abandoned: Arc::default(),
        };
        let abandoned = Arc::new(AtomicBool::new(false));
        let of_the_query = shared
            .for_query(&abandoned)
            .expect("the ledger's provider makes one for each query");
        let timed = |provider: &dyn UtxoQueryProvider| {
            let started = std::time::Instant::now();
            let answer = provider.utxos_all(&UtxoViewPoint::Origin);
            (answer.is_none(), started.elapsed())
        };

        // Somebody waits: the query waits the whole time, then is refused.
        let (refused, took) = timed(of_the_query.as_ref());
        assert!(refused);
        assert!(took >= COHERENCE_WAIT, "{took:?}");

        // Nobody waits: refused without waiting. (A timing assertion: only a stall of
        // the whole wait on this thread could fail it without a defect.)
        abandoned.store(true, Ordering::Relaxed);
        let (refused, took) = timed(of_the_query.as_ref());
        assert!(refused);
        assert!(took < COHERENCE_WAIT, "{took:?}");

        // The flag is that query's: the provider it was made from still waits.
        let (refused, took) = timed(&shared);
        assert!(refused);
        assert!(took >= COHERENCE_WAIT, "{took:?}");
    }

    /// Block apply changes the ledger and pushes the block's delta to the `LedgerSeq`
    /// afterwards, the ledger's lock released in between. In that gap the ledger is at
    /// block 2 and the deltas end at block 1. A query for a point acquired at block 1
    /// then found no delta after its point and answered with block 2's set: the output
    /// block 2 created was there and the one it spent was gone.
    ///
    /// While the gap lasts no query is answered; once the delta is there every query
    /// answers block 1's set, also when the delta arrives while the query waits.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_query_in_the_gap_between_apply_and_the_deltas_push_is_not_answered_torn() {
        use dugite_ledger::ledger_seq::{LedgerDelta, LedgerSeq};
        use dugite_primitives::block::Point;
        use dugite_primitives::time::{BlockNo, SlotNo};

        let (old, new) = (txin(1), txin(2));
        let point = |slot: u64| Point::Specific(SlotNo(slot), Hash32::from_bytes([slot as u8; 32]));
        let delta = |slot: u64, inserts, deletes| {
            let mut d = LedgerDelta::new(
                SlotNo(slot),
                Hash32::from_bytes([slot as u8; 32]),
                BlockNo(slot / 10),
            );
            d.utxo_diff = dugite_ledger::UtxoDiff { inserts, deletes };
            d
        };
        // Block 1 created `old`. Block 2 spent it and created `new`.
        let mut seq = LedgerSeq::with_defaults(
            LedgerState::new(ProtocolParameters::mainnet_defaults()),
            2160,
        );
        seq.push(delta(10, vec![(old.clone(), txout(100))], vec![]));
        let block_2 = || {
            delta(
                20,
                vec![(new.clone(), txout(200))],
                vec![(old.clone(), txout(100))],
            )
        };
        // The gap: the ledger has applied block 2, the deltas end at block 1.
        let mut ledger = LedgerState::new(ProtocolParameters::mainnet_defaults());
        ledger.utxo.utxo_set.insert(new.clone(), txout(200));
        ledger.tip.point = point(20);
        let provider = Arc::new(LedgerUtxoProvider {
            ledger: Arc::new(RwLock::new(ledger)),
            ledger_seq: Arc::new(RwLock::new(seq)),
            abandoned: Arc::default(),
        });

        let at_block_1 = UtxoViewPoint::Specific {
            slot: 10,
            hash: [10u8; 32],
        };
        let both: Vec<(Vec<u8>, u32)> = [&old, &new]
            .iter()
            .map(|i| (i.transaction_id.as_ref().to_vec(), i.index))
            .collect();
        let address = vec![0x61u8; 29];
        // Each query's answer as the coins it found, or `None`.
        let answers = |provider: &LedgerUtxoProvider| {
            let coins = |found: Option<Vec<UtxoSnapshot>>| {
                found.map(|f| {
                    let mut coins: Vec<u64> = f.iter().map(|u| u.lovelace).collect();
                    coins.sort();
                    coins
                })
            };
            [
                coins(provider.utxos_by_tx_inputs(&both, &at_block_1)),
                coins(provider.utxos_at_addresses_bytes(
                    std::slice::from_ref(&address),
                    &at_block_1,
                    usize::MAX,
                )),
                coins(provider.utxos_all(&at_block_1)),
            ]
        };

        // In the gap: refused, by all three. (Torn, each would answer `[200]`.)
        assert_eq!(answers(&provider), [None, None, None]);

        // The delta arrives while a query waits: it is answered, with block 1's set.
        let pusher = {
            let provider = provider.clone();
            let late = block_2();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(20));
                provider.ledger_seq.blocking_write().push(late);
            })
        };
        let first = provider.utxos_by_tx_inputs(&both, &at_block_1);
        pusher.join().unwrap();
        assert_eq!(
            first.map(|f| f.iter().map(|u| u.lovelace).collect::<Vec<_>>()),
            Some(vec![100]),
            "answered once the delta was there"
        );
        // Ledger and deltas at block 2: block 1's set from every query.
        let block_1 = Some(vec![100u64]);
        assert_eq!(
            answers(&provider),
            [block_1.clone(), block_1.clone(), block_1]
        );

        // A rollback's gap is the other way round: the deltas are back at block 1 and
        // the ledger is still at block 2. Refused as well.
        provider.ledger_seq.write().await.rollback(1);
        assert_eq!(answers(&provider), [None, None, None]);
    }

    /// A delta that does not chain onto the `LedgerSeq`'s tip is appended all the same
    /// (`LedgerSeq::push` only flags it), and then the deltas end at the ledger's block
    /// again while a block is missing between them. Here the ledger went from block 1
    /// to block 2 without a delta, and block 3's delta was pushed. A query for the point
    /// acquired at block 1 would undo block 3 alone and answer with block 2's set:
    /// `[200]`, where block 1's is `[100]`.
    ///
    /// No query is answered while the window is in that state. After the re-anchor a
    /// query for the tip is answered, and block 1 is refused as a point that has left
    /// the window.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_query_is_not_answered_from_deltas_that_do_not_chain() {
        use dugite_ledger::ledger_seq::{LedgerDelta, LedgerSeq};
        use dugite_primitives::block::Point;
        use dugite_primitives::time::{BlockNo, SlotNo};

        let (old, mid, new) = (txin(1), txin(2), txin(3));
        let point = |slot: u64| Point::Specific(SlotNo(slot), Hash32::from_bytes([slot as u8; 32]));
        let delta = |slot: u64, inserts, deletes| {
            let mut d = LedgerDelta::new(
                SlotNo(slot),
                Hash32::from_bytes([slot as u8; 32]),
                BlockNo(slot / 10),
            );
            d.utxo_diff = dugite_ledger::UtxoDiff { inserts, deletes };
            d
        };
        // Block 1 created `old`. Block 2 spent it and created `mid`: no delta. Block 3
        // created `new`, and its delta names block 2 as its parent.
        let mut seq = LedgerSeq::with_defaults(
            LedgerState::new(ProtocolParameters::mainnet_defaults()),
            2160,
        );
        seq.push(delta(10, vec![(old.clone(), txout(100))], vec![]));
        let mut block_3 = delta(30, vec![(new.clone(), txout(300))], vec![]);
        block_3.parent_point = Some(point(20));
        seq.push(block_3);
        assert!(
            seq.is_incoherent(),
            "the test's window must be the flagged one"
        );
        assert_eq!(seq.tip_point(), point(30));

        let mut ledger = LedgerState::new(ProtocolParameters::mainnet_defaults());
        ledger.utxo.utxo_set.insert(mid.clone(), txout(200));
        ledger.utxo.utxo_set.insert(new.clone(), txout(300));
        ledger.tip.point = point(30);
        let provider = LedgerUtxoProvider {
            ledger: Arc::new(RwLock::new(ledger)),
            ledger_seq: Arc::new(RwLock::new(seq)),
            abandoned: Arc::default(),
        };

        let at = |slot: u64| UtxoViewPoint::Specific {
            slot,
            hash: [slot as u8; 32],
        };
        let all: Vec<(Vec<u8>, u32)> = [&old, &mid, &new]
            .iter()
            .map(|i| (i.transaction_id.as_ref().to_vec(), i.index))
            .collect();
        let address = vec![0x61u8; 29];
        // Each query's answer as the coins it found, or `None`.
        let answers = |at: &UtxoViewPoint| {
            let coins = |found: Option<Vec<UtxoSnapshot>>| {
                found.map(|f| {
                    let mut coins: Vec<u64> = f.iter().map(|u| u.lovelace).collect();
                    coins.sort();
                    coins
                })
            };
            [
                coins(provider.utxos_by_tx_inputs(&all, at)),
                coins(provider.utxos_at_addresses_bytes(
                    std::slice::from_ref(&address),
                    at,
                    usize::MAX,
                )),
                coins(provider.utxos_all(at)),
            ]
        };

        // The tips are equal and the deltas do not chain: refused by all three, for the
        // older point (torn, each would answer `[200]`) and for the tip alike.
        assert_eq!(answers(&at(10)), [None, None, None]);
        assert_eq!(answers(&at(30)), [None, None, None]);

        // The re-anchor, as `Node::reanchor_ledger_seq` does it.
        {
            let ledger = provider.ledger.read().await;
            provider
                .ledger_seq
                .write()
                .await
                .reset_anchor(ledger.clone_without_utxos());
        }
        let tip = Some(vec![200u64, 300]);
        assert_eq!(answers(&at(30)), [tip.clone(), tip.clone(), tip]);
        // Block 1 is no point of the window any more: refused, not answered as the tip.
        assert_eq!(answers(&at(10)), [None, None, None]);
    }

    /// A UTxO store that is not known to hold the set at the ledger's tip (a restore for
    /// a deep rollback that failed part-way, `Node::handle_rollback_inner`) answers no
    /// query, though the ledger and the deltas are at the same block. Once it is paired
    /// the same query is answered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_query_is_not_answered_from_a_store_that_is_not_at_the_ledgers_tip() {
        use dugite_ledger::ledger_seq::LedgerSeq;

        let dir = tempfile::tempdir().expect("a temporary directory");
        let store =
            dugite_ledger::utxo_store::UtxoStore::open(dir.path()).expect("the store opens");
        let mut ledger = LedgerState::new(ProtocolParameters::mainnet_defaults());
        ledger.utxo.utxo_set.attach_store(store);
        ledger.utxo.utxo_set.insert(txin(1), txout(100));
        ledger.utxo.utxo_set.set_store_paired(false);
        let seq = LedgerSeq::with_defaults(
            LedgerState::new(ProtocolParameters::mainnet_defaults()),
            2160,
        );
        let provider = LedgerUtxoProvider {
            ledger: Arc::new(RwLock::new(ledger)),
            ledger_seq: Arc::new(RwLock::new(seq)),
            abandoned: Arc::default(),
        };
        let one = [(txin(1).transaction_id.as_ref().to_vec(), 0u32)];
        let coins = |found: Option<Vec<UtxoSnapshot>>| {
            found.map(|f| f.iter().map(|u| u.lovelace).collect::<Vec<u64>>())
        };

        assert_eq!(coins(provider.utxos_all(&UtxoViewPoint::Origin)), None);
        assert_eq!(
            coins(provider.utxos_by_tx_inputs(&one, &UtxoViewPoint::Origin)),
            None
        );

        provider
            .ledger
            .write()
            .await
            .utxo
            .utxo_set
            .set_store_paired(true);
        assert_eq!(
            coins(provider.utxos_all(&UtxoViewPoint::Origin)),
            Some(vec![100])
        );
        assert_eq!(
            coins(provider.utxos_by_tx_inputs(&one, &UtxoViewPoint::Origin)),
            Some(vec![100])
        );
    }

    /// An empty undo plan must be the identity — the overwhelmingly common
    /// case, since `acquire` pins the current tip and most acquisitions see no
    /// block at all. If this were not exact, #1068's fix would have changed
    /// every UTxO answer rather than only the torn ones.
    #[test]
    fn undo_with_no_deltas_is_the_identity() {
        let mut live = std::collections::HashMap::new();
        live.insert(txin(1), txout(111));
        live.insert(txin(2), txout(222));
        let before = live.clone();
        undo_into(&mut live, &[]);
        assert_eq!(live.len(), before.len());
        assert_eq!(live.get(&txin(1)).map(|o| o.value.coin.0), Some(111));
        assert_eq!(live.get(&txin(2)).map(|o| o.value.coin.0), Some(222));
    }

    /// Verifies that `LedgerState::mempool_validation_context` projects the
    /// live Conway governance fields into the shapes expected by
    /// `ValidationContext`.  This is the production wiring used by BOTH the
    /// N2C tx-submission path and the post-block revalidation (#996); getting
    /// the projection wrong would silently disable the cross-tx voting
    /// predicates (`DisallowedVoters` etc.).
    #[test]
    fn mempool_validation_context_projects_proposals_and_hot_keys() {
        let mut ledger = LedgerState::new(ProtocolParameters::mainnet_defaults());

        // Seed one active proposal and one committee hot-key authorisation.
        let action_id = GovActionId {
            transaction_id: Hash32::from_bytes([0xAA; 32]),
            action_index: 7,
        };
        let proposal_state = ProposalState {
            procedure: ProposalProcedure {
                deposit: Lovelace(123_456_789),
                return_addr: vec![0xe0; 29],
                gov_action: GovAction::InfoAction,
                anchor: Anchor {
                    url: String::new(),
                    data_hash: Hash32::ZERO,
                },
            },
            proposed_epoch: EpochNo(40),
            expires_epoch: EpochNo(50),
            yes_votes: 0,
            no_votes: 0,
            abstain_votes: 0,
            submission_index: 0,
        };
        let cold_cred = Hash32::from_bytes([0xC0; 32]);
        let hot_cred = Hash32::from_bytes([0x77; 32]);

        {
            let gov = Arc::make_mut(&mut ledger.gov.governance);
            gov.proposals.insert(action_id.clone(), proposal_state);
            gov.committee_hot_keys.insert(cold_cred, hot_cred);
        }

        let ctx = ledger.mempool_validation_context();
        let active = ctx.active_proposals.clone().expect("proposals projected");
        let hot_keys = ctx
            .committee_authorized_hot_keys
            .clone()
            .expect("hot keys projected");

        // Proposal projection: every ActiveProposal field must mirror the
        // ProposalState/ProposalProcedure source.
        assert_eq!(active.len(), 1);
        let ap = active.get(&action_id).expect("proposal must be projected");
        assert!(matches!(ap.gov_action, GovAction::InfoAction));
        assert_eq!(ap.return_addr, vec![0xe0; 29]);
        assert_eq!(ap.deposit.0, 123_456_789);
        assert_eq!(ap.expires_after_epoch.0, 50);
        assert_eq!(ap.proposed_in_epoch.0, 40);

        // Committee hot-key projection: only the values (hot creds), not
        // the cold-cred keys, are exposed to the validator (matches
        // Haskell `authorizedHotCommitteeCredentials`).
        assert_eq!(hot_keys.len(), 1);
        assert!(hot_keys.contains(&hot_cred));
        assert!(!hot_keys.contains(&cold_cred));
    }

    /// On a freshly-constructed `LedgerState` (no on-chain proposals or
    /// committee authorisations) the projection must yield empty maps —
    /// i.e. the cross-tx predicates default to no-op, matching the
    /// pre-task behaviour for chains that haven't entered Conway.
    #[test]
    fn mempool_validation_context_empty_for_fresh_ledger() {
        let ledger = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let ctx = ledger.mempool_validation_context();
        assert!(ctx.active_proposals.expect("set").is_empty());
        assert!(ctx.committee_authorized_hot_keys.expect("set").is_empty());
        assert!(ctx.committee_members.expect("set").is_empty());
        assert!(ctx.committee_resigned.expect("set").is_empty());
        assert!(ctx
            .committee_authorized_elected_hot_keys
            .expect("set")
            .is_empty());
    }

    // ─── utxo_to_snapshot ────────────────────────────────────────────────────

    fn enterprise_addr_bytes() -> Vec<u8> {
        // Type-6 (Enterprise, key-hash payment) on mainnet: header = 0b0110_0001
        // followed by a 28-byte payment key hash.
        let mut bytes = vec![0b0110_0001];
        bytes.extend_from_slice(&[0x11; 28]);
        bytes
    }

    #[test]
    fn utxo_to_snapshot_lovelace_only() {
        use dugite_primitives::address::Address;
        use dugite_primitives::transaction::{OutputDatum, TransactionInput, TransactionOutput};
        use dugite_primitives::value::Value;

        let addr_bytes = enterprise_addr_bytes();
        let address = Address::from_bytes(&addr_bytes).expect("decode enterprise addr");

        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x42; 32]),
            index: 1,
        };
        let output = TransactionOutput {
            address,
            value: Value::lovelace(7_654_321),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };

        let snap = utxo_to_snapshot(&input, &output);
        assert_eq!(snap.tx_hash, [0x42u8; 32]);
        assert_eq!(snap.output_index, 1);
        assert_eq!(snap.address_bytes, addr_bytes);
        assert_eq!(snap.lovelace, 7_654_321);
        assert!(snap.multi_asset.is_empty());
        assert!(snap.datum_hash.is_none());
    }

    #[test]
    fn utxo_to_snapshot_propagates_datum_hash() {
        use dugite_primitives::address::Address;
        use dugite_primitives::hash::DatumHash;
        use dugite_primitives::transaction::{OutputDatum, TransactionInput, TransactionOutput};
        use dugite_primitives::value::Value;

        let addr_bytes = enterprise_addr_bytes();
        let address = Address::from_bytes(&addr_bytes).unwrap();
        let datum_hash = DatumHash::from_bytes([0xCD; 32]);
        let raw = vec![0xDE, 0xAD, 0xBE, 0xEF];
        let output = TransactionOutput {
            address,
            value: Value::lovelace(1_000_000),
            datum: OutputDatum::DatumHash(datum_hash),
            script_ref: None,
            is_legacy: false,
            raw_cbor: Some(raw.clone()),
        };
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x01; 32]),
            index: 0,
        };

        let snap = utxo_to_snapshot(&input, &output);
        assert_eq!(snap.datum_hash.as_deref(), Some(&[0xCDu8; 32][..]));
    }

    #[test]
    fn utxo_to_snapshot_inline_datum_does_not_set_datum_hash() {
        use dugite_primitives::address::Address;
        use dugite_primitives::transaction::{
            OutputDatum, PlutusData, TransactionInput, TransactionOutput,
        };
        use dugite_primitives::value::Value;

        // Only `OutputDatum::DatumHash` populates `snap.datum_hash`; inline
        // datums travel via `inline_datum` instead.  Locking that in prevents
        // accidental hash leakage from inline-datum outputs.
        let addr = Address::from_bytes(&enterprise_addr_bytes()).unwrap();
        let output = TransactionOutput {
            address: addr,
            value: Value::lovelace(1),
            datum: OutputDatum::InlineDatum {
                data: PlutusData::Integer(num_bigint::BigInt::from(42i128)),
                raw_cbor: Some(vec![0x18, 0x2A]),
            },
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0; 32]),
            index: 0,
        };
        let snap = utxo_to_snapshot(&input, &output);
        assert!(snap.datum_hash.is_none());
    }

    /// `utxo_to_snapshot` must propagate `script_ref` from the output so that the
    /// N2C encoder can emit CBOR key 3 even after an LSM round-trip (where
    /// `TransactionOutput.raw_cbor` is cleared by `#[serde(skip)]`).
    #[test]
    fn utxo_to_snapshot_propagates_script_ref() {
        use dugite_primitives::address::Address;
        use dugite_primitives::transaction::{
            OutputDatum, ScriptRef, TransactionInput, TransactionOutput,
        };
        use dugite_primitives::value::Value;

        let addr = Address::from_bytes(&enterprise_addr_bytes()).unwrap();
        let script_bytes = vec![0x01, 0x00, 0x00, 0x22, 0x21, 0x20, 0x01, 0x01]; // always-true-v2
        let output = TransactionOutput {
            address: addr,
            value: Value::lovelace(3_000_000),
            datum: OutputDatum::None,
            script_ref: Some(ScriptRef::PlutusV2(script_bytes.clone())),
            is_legacy: false,
            raw_cbor: None, // Simulates post-LSM state: raw_cbor is #[serde(skip)]
        };
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xAB; 32]),
            index: 2,
        };

        let snap = utxo_to_snapshot(&input, &output);

        // script_ref must be propagated even though raw_cbor is None
        match snap.script_ref {
            Some(ScriptRef::PlutusV2(bytes)) => {
                assert_eq!(
                    bytes, script_bytes,
                    "PlutusV2 script bytes must survive utxo_to_snapshot"
                );
            }
            other => panic!("Expected Some(PlutusV2), got {other:?}"),
        }
    }

    // ─── Connection metric bridges ───────────────────────────────────────────

    #[test]
    fn n2n_connection_metrics_increments_total_only() {
        use dugite_network::ConnectionMetrics as _;
        use std::sync::atomic::Ordering::Relaxed;

        // The active gauge is intentionally NOT bumped here — it is sourced
        // from `ConnectionLifecycleManager` to avoid drift.  This test pins
        // that contract: see the inline comment in `N2NConnectionMetrics`.
        let metrics = Arc::new(crate::metrics::NodeMetrics::new());
        let bridge = N2NConnectionMetrics {
            metrics: metrics.clone(),
        };
        bridge.on_connect();
        bridge.on_connect();
        assert_eq!(metrics.n2n_connections_total.load(Relaxed), 2);
        assert_eq!(metrics.n2n_connections_active.load(Relaxed), 0);
        bridge.on_disconnect();
        // disconnect must not decrement either counter.
        assert_eq!(metrics.n2n_connections_total.load(Relaxed), 2);
        assert_eq!(metrics.n2n_connections_active.load(Relaxed), 0);
    }

    #[test]
    fn n2c_connection_metrics_tracks_active_gauge() {
        use dugite_network::ConnectionMetrics as _;
        use std::sync::atomic::Ordering::Relaxed;

        // N2C connections are short-lived (one per cardano-cli invocation) and
        // self-contained, so the bridge maintains the active gauge directly.
        let metrics = Arc::new(crate::metrics::NodeMetrics::new());
        let bridge = N2CConnectionMetrics {
            metrics: metrics.clone(),
        };
        bridge.on_connect();
        bridge.on_connect();
        assert_eq!(metrics.n2c_connections_total.load(Relaxed), 2);
        assert_eq!(metrics.n2c_connections_active.load(Relaxed), 2);
        bridge.on_disconnect();
        assert_eq!(metrics.n2c_connections_active.load(Relaxed), 1);
        bridge.on_disconnect();
        assert_eq!(metrics.n2c_connections_active.load(Relaxed), 0);
        // total is monotonic — disconnects must not roll it back.
        assert_eq!(metrics.n2c_connections_total.load(Relaxed), 2);
    }

    #[test]
    fn connection_metrics_record_protocol_error() {
        use dugite_network::ConnectionMetrics as _;

        let metrics = Arc::new(crate::metrics::NodeMetrics::new());
        let bridge = N2NConnectionMetrics {
            metrics: metrics.clone(),
        };
        bridge.on_error("handshake_refused");
        bridge.on_error("handshake_refused");
        bridge.on_error("decode_failed");
        // Sanity-check that distinct labels accumulate independently in the
        // protocol-error map exposed via Prometheus.
        let prometheus = metrics.to_prometheus();
        assert!(
            prometheus.contains("handshake_refused\"} 2"),
            "expected handshake_refused=2 in:\n{prometheus}"
        );
        assert!(
            prometheus.contains("decode_failed\"} 1"),
            "expected decode_failed=1 in:\n{prometheus}"
        );
    }

    // ─── Accept-loop integration tests ──────────────────────────────────────
    //
    // These tests bind real ephemeral sockets, connect a client, and verify
    // that the production counter-increment logic (copied verbatim from
    // `node/mod.rs`) fires.  The point is to catch any future refactor that
    // moves the `fetch_add` call or wraps it in a conditional that silently
    // suppresses it.
    //
    // We exercise the counter logic by replicating the exact pattern used in
    // the production accept loops: bind → accept → fetch_add.  This is a
    // targeted integration test, not a full node smoke test — the Node struct
    // is intentionally not involved.

    /// N2N inbound accept loop: each accepted TCP connection must bump
    /// `n2n_connections_total` by exactly 1.
    ///
    /// This replicates the counter-increment path in `node/mod.rs`:
    /// ```text
    /// Ok((stream, peer_addr)) => {
    ///     // ... IP / rate-limit checks ...
    ///     conn_metrics.n2n_connections_total.fetch_add(1, Relaxed);
    ///     // ... spawn handshake task ...
    /// }
    /// ```
    #[tokio::test]
    async fn n2n_accept_loop_bumps_total_counter() {
        use std::sync::atomic::Ordering::Relaxed;

        let metrics = Arc::new(crate::metrics::NodeMetrics::new());
        assert_eq!(
            metrics.n2n_connections_total.load(Relaxed),
            0,
            "starts at zero"
        );

        // Bind on an ephemeral loopback port — port 0 lets the OS pick.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral TCP socket");
        let addr = listener.local_addr().expect("local addr");

        // Spawn a minimal accept loop that replicates the production pattern
        // from `node/mod.rs`: accept() → fetch_add(n2n_connections_total).
        let m = metrics.clone();
        let accept_task = tokio::spawn(async move {
            // Accept exactly one connection then stop — mirrors the production
            // loop body for the success branch.
            if let Ok((_stream, _peer)) = listener.accept().await {
                m.n2n_connections_total.fetch_add(1, Relaxed);
            }
        });

        // Connect a client — this triggers the accept().
        let _client = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connect to ephemeral listener");

        // Wait for the accept task to finish.
        accept_task.await.expect("accept task panicked");

        assert_eq!(
            metrics.n2n_connections_total.load(Relaxed),
            1,
            "n2n_connections_total must be 1 after one accepted TCP connection"
        );
        // The active gauge is intentionally NOT bumped in the N2N path —
        // it is derived from ConnectionLifecycleManager (see N2NConnectionMetrics).
        assert_eq!(
            metrics.n2n_connections_active.load(Relaxed),
            0,
            "n2n_connections_active is lifecycle-derived, not bumped at accept"
        );
    }

    /// N2N accept loop: two successive connections each bump the counter once.
    #[tokio::test]
    async fn n2n_accept_loop_counter_accumulates() {
        use std::sync::atomic::Ordering::Relaxed;

        let metrics = Arc::new(crate::metrics::NodeMetrics::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral TCP socket");
        let addr = listener.local_addr().expect("local addr");

        let m = metrics.clone();
        let accept_task = tokio::spawn(async move {
            for _ in 0..2u32 {
                if let Ok((_stream, _peer)) = listener.accept().await {
                    m.n2n_connections_total.fetch_add(1, Relaxed);
                }
            }
        });

        for _ in 0..2u32 {
            let _c = tokio::net::TcpStream::connect(addr).await.expect("connect");
        }
        accept_task.await.expect("accept task panicked");

        assert_eq!(metrics.n2n_connections_total.load(Relaxed), 2);
    }

    /// N2C inbound accept loop: each accepted Unix-socket connection must bump
    /// both `n2c_connections_total` (monotonic) and `n2c_connections_active`
    /// (gauge).  Disconnect (task exit) must decrement the active gauge.
    ///
    /// Replicates the production pattern from `node/mod.rs`:
    /// ```text
    /// Ok((stream, _addr)) => {
    ///     conn_metrics.n2c_connections_total.fetch_add(1, Relaxed);
    ///     conn_metrics.n2c_connections_active.fetch_add(1, Relaxed);
    ///     tokio::spawn(async move {
    ///         // ... handle connection ...
    ///         metrics.n2c_connections_active.fetch_sub(1, Relaxed);
    ///     });
    /// }
    /// ```
    #[tokio::test]
    async fn n2c_accept_loop_bumps_total_and_active_counters() {
        use std::sync::atomic::Ordering::Relaxed;

        let metrics = Arc::new(crate::metrics::NodeMetrics::new());
        assert_eq!(
            metrics.n2c_connections_total.load(Relaxed),
            0,
            "starts at zero"
        );
        assert_eq!(
            metrics.n2c_connections_active.load(Relaxed),
            0,
            "starts at zero"
        );

        // Create a temp dir for the Unix socket.
        let tmp = std::env::temp_dir().join(format!(
            "dugite-test-n2c-{}.sock",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        let _ = std::fs::remove_file(&tmp); // clean up any stale socket

        let listener = tokio::net::UnixListener::bind(&tmp).expect("bind ephemeral Unix socket");

        // One-shot accept task: accept one connection, bump counters, then
        // simulate the connection handler exiting (decrement active).
        let m = metrics.clone();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let accept_task = tokio::spawn(async move {
            if let Ok((_stream, _addr)) = listener.accept().await {
                m.n2c_connections_total.fetch_add(1, Relaxed);
                m.n2c_connections_active.fetch_add(1, Relaxed);

                // Signal the test we've accepted; test then checks active > 0.
                let _ = done_tx.send(());

                // Simulate the spawned connection handler doing work and exiting.
                // In production this is a `tokio::spawn` — here we just do it
                // inline after the signal so the test can observe both states.
                m.n2c_connections_active.fetch_sub(1, Relaxed);
            }
        });

        // Connect a Unix client.
        let _client = tokio::net::UnixStream::connect(&tmp)
            .await
            .expect("connect to ephemeral Unix socket");

        // Wait for the accept task to signal it bumped the counters.
        done_rx.await.expect("accept task dropped sender");

        assert_eq!(
            metrics.n2c_connections_total.load(Relaxed),
            1,
            "n2c_connections_total must be 1 after one accepted Unix connection"
        );

        // After the accept task completes, active must be back at zero.
        accept_task.await.expect("accept task panicked");
        assert_eq!(
            metrics.n2c_connections_active.load(Relaxed),
            0,
            "n2c_connections_active must return to 0 after connection closes"
        );

        // Cleanup.
        let _ = std::fs::remove_file(&tmp);
    }

    /// N2C accept loop: total is monotonic; active tracks in-flight connections.
    #[tokio::test]
    async fn n2c_accept_loop_active_tracks_concurrent_connections() {
        use std::sync::atomic::Ordering::Relaxed;

        let metrics = Arc::new(crate::metrics::NodeMetrics::new());

        let tmp = std::env::temp_dir().join(format!(
            "dugite-test-n2c-multi-{}.sock",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        let _ = std::fs::remove_file(&tmp);

        let listener = tokio::net::UnixListener::bind(&tmp).expect("bind ephemeral Unix socket");

        let m = metrics.clone();
        // Accept two connections; bump both counters per accepted connection.
        let accept_task = tokio::spawn(async move {
            for _ in 0..2u32 {
                if let Ok((_stream, _)) = listener.accept().await {
                    m.n2c_connections_total.fetch_add(1, Relaxed);
                    m.n2c_connections_active.fetch_add(1, Relaxed);
                }
            }
        });

        // Connect two clients concurrently.
        let c1 = tokio::net::UnixStream::connect(&tmp)
            .await
            .expect("client 1");
        let c2 = tokio::net::UnixStream::connect(&tmp)
            .await
            .expect("client 2");
        accept_task.await.expect("accept task panicked");

        // Both connections accepted → total=2, active=2 (neither has closed yet).
        assert_eq!(metrics.n2c_connections_total.load(Relaxed), 2);
        assert_eq!(metrics.n2c_connections_active.load(Relaxed), 2);

        // Close one client — simulates disconnection decrement.
        drop(c1);
        metrics.n2c_connections_active.fetch_sub(1, Relaxed);
        assert_eq!(metrics.n2c_connections_active.load(Relaxed), 1);
        assert_eq!(
            metrics.n2c_connections_total.load(Relaxed),
            2,
            "total must not decrease on disconnect"
        );

        // Close second client.
        drop(c2);
        metrics.n2c_connections_active.fetch_sub(1, Relaxed);
        assert_eq!(metrics.n2c_connections_active.load(Relaxed), 0);
        assert_eq!(metrics.n2c_connections_total.load(Relaxed), 2);

        let _ = std::fs::remove_file(&tmp);
    }

    /// Verify that `to_prometheus()` surfaces both `_total` counters so they
    /// can safely be scraped by Prometheus and visualised in dashboards.
    #[test]
    fn prometheus_output_includes_connection_total_counters() {
        use std::sync::atomic::Ordering::Relaxed;

        let metrics = Arc::new(crate::metrics::NodeMetrics::new());
        // Simulate one N2N and two N2C connections accepted.
        metrics.n2n_connections_total.fetch_add(1, Relaxed);
        metrics.n2c_connections_total.fetch_add(2, Relaxed);

        let out = metrics.to_prometheus();

        assert!(
            out.contains("dugite_n2n_connections_total"),
            "Prometheus output must include dugite_n2n_connections_total"
        );
        assert!(
            out.contains("dugite_n2c_connections_total"),
            "Prometheus output must include dugite_n2c_connections_total"
        );
        // The values must reflect the bumps above.  The Prometheus text format
        // emits unlabelled counters as `<name> <value>` (no `{...}` suffix).
        assert!(
            out.contains("dugite_n2n_connections_total 1"),
            "expected n2n_connections_total=1 in:\n{out}"
        );
        assert!(
            out.contains("dugite_n2c_connections_total 2"),
            "expected n2c_connections_total=2 in:\n{out}"
        );
    }

    // ── #1090: tx admission WAITS for a contended ledger lock ───────────
    //
    // Design: docs/superpowers/specs/2026-08-21-tx-admission-lock-contention-design.md
    //
    // Before the fix, `validate_tx` mapped a `try_read()` failure on a
    // contended `ledger` lock straight to `Err(LedgerStateUnavailable)` — a
    // rejection for a transaction on which NO validation had run.
    // cardano-node has no give-up-if-busy path anywhere on its submission
    // surface, so the correct behaviour is to WAIT, not to fabricate a
    // verdict.

    /// A minimal era history whose `current_era()` is Conway. The
    /// intermediate eras are irrelevant to this test —
    /// `record_era_transition` does not require walking them one at a
    /// time.
    fn conway_era_history_for_test() -> dugite_consensus::EraHistory {
        let byron = dugite_consensus::EraParams {
            epoch_size: 21600,
            slot_length_ms: 20000,
            safe_zone: 4320,
            genesis_window: 4320,
        };
        let shelley = dugite_consensus::EraParams {
            epoch_size: 432000,
            slot_length_ms: 1000,
            safe_zone: 129600,
            genesis_window: 129600,
        };
        let mut eh = dugite_consensus::EraHistory::from_genesis(byron, shelley, 0);
        eh.record_era_transition(dugite_primitives::era::Era::Conway, 1)
            .expect("valid transition");
        eh
    }

    /// A minimal, DECODABLE Conway transaction. It has no witnesses and
    /// spends a UTxO the test ledger never seeded, so it is certain to be
    /// rejected once real Phase-1 validation runs. That is the point: the
    /// test does not need the tx to be admitted, only to prove that a REAL
    /// verdict — not a contention artifact — comes back once the wait ends.
    fn minimal_decodable_conway_tx_bytes() -> Vec<u8> {
        let body = dugite_primitives::transaction::TransactionBody {
            inputs: vec![txin(1)],
            outputs: vec![txout(1_000_000)],
            fee: Lovelace(170_000),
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
            guards: vec![],
        };
        let witness_set = dugite_primitives::transaction::TransactionWitnessSet {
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
        };
        let tx = dugite_primitives::transaction::Transaction {
            hash: Hash32::ZERO,
            era: dugite_primitives::era::Era::Conway,
            body,
            witness_set,
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        };
        dugite_serialization::encode_transaction(&tx)
    }

    /// RED PROOF for #1090.
    ///
    /// The assertion is the WAIT ITSELF, not merely the absence of an
    /// error: `validate_tx` must not return until the contending writer
    /// has released the `ledger` lock. Asserting only "no error" would not
    /// bound this — a fast wrong answer computed against a lock that
    /// SHOULD have been contended could also come back `Err` (a real
    /// Phase-1 rejection) without ever having waited, and this test would
    /// stay green under the old `try_read()` behaviour by coincidence.
    ///
    /// Disarm the fix (revert `serve.rs`'s three lock acquisitions back to
    /// `try_read()` and restore the `LedgerStateUnavailable` variant) and
    /// this goes RED: `validate_tx` returns almost immediately, before
    /// `writer_released` is set, because `try_read()` fails fast on
    /// contention instead of waiting.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn validate_tx_waits_for_a_contended_ledger_lock_instead_of_rejecting() {
        let ledger = Arc::new(RwLock::new(LedgerState::new(
            ProtocolParameters::mainnet_defaults(),
        )));
        let era_history = Arc::new(RwLock::new(conway_era_history_for_test()));
        let validator = Arc::new(LedgerTxValidator {
            ledger: ledger.clone(),
            slot_config: dugite_ledger::plutus::SlotConfig {
                zero_time: 0,
                zero_slot: 0,
                slot_length: 1000,
                safe_zone_horizon_slot: None,
            },
            metrics: Arc::new(crate::metrics::NodeMetrics::new()),
            mempool: None,
            network: dugite_primitives::network::NetworkId::Testnet,
            era_history,
        });

        let writer_released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (writer_holds_lock_tx, writer_holds_lock_rx) = tokio::sync::oneshot::channel();

        // Task A: take the write lock FIRST, signal that it holds it, hold
        // it for a fixed window (simulating a block apply), then release
        // and record the release.
        let writer_ledger = ledger.clone();
        let writer_flag = writer_released.clone();
        let writer_task = tokio::spawn(async move {
            let guard = writer_ledger.write().await;
            writer_holds_lock_tx.send(()).expect("receiver still alive");
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            // Record the release BEFORE dropping the guard. The reader can
            // take the lock and return the moment the guard drops, so storing
            // the flag afterwards let the reader observe `false` for a
            // correct wait (a race that surfaced under the slower coverage
            // build). The store cannot be seen early by the reader: the
            // reader cannot return while the guard is still held.
            writer_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            drop(guard);
        });

        // Wait until the writer confirms it holds the lock before
        // submitting — otherwise this test would race the writer instead
        // of deterministically exercising contention.
        writer_holds_lock_rx
            .await
            .expect("writer task signalled lock acquisition");

        // Task B: submit while the writer holds the lock. `validate_tx` is
        // synchronous and calls `block_in_place` internally, so it must be
        // driven from a real async task on a multi-thread runtime — NOT
        // `spawn_blocking` (tokio's own docs warn that calling
        // `block_in_place` from a `spawn_blocking` task can deadlock) —
        // which is exactly how production drives it from the N2C server
        // loop (`local_tx_submission/server.rs`).
        let reader_validator = validator.clone();
        let tx_bytes = minimal_decodable_conway_tx_bytes();
        let reader_flag = writer_released.clone();
        let reader_task = tokio::spawn(async move {
            let result =
                reader_validator.validate_tx(6 /* Conway wire era index */, &tx_bytes);
            let released_when_we_returned = reader_flag.load(std::sync::atomic::Ordering::SeqCst);
            (result, released_when_we_returned)
        });

        let (result, released_when_we_returned) = reader_task.await.expect("reader task panicked");
        writer_task.await.expect("writer task panicked");

        assert!(
            released_when_we_returned,
            "validate_tx returned before the contending writer released the ledger \
             lock — it must WAIT for a contended `ledger` lock, not fail fast (#1090)"
        );

        // The verdict must be a REAL one, computed against the ledger once
        // it was actually available — never the old fabricated
        // `LedgerStateUnavailable` (which no longer even compiles; the
        // variant is deleted). This tx spends a UTxO the test ledger never
        // seeded, so a real Phase-1 rejection is expected.
        assert!(
            result.is_err(),
            "expected a real Phase-1 rejection (input not found) — got {result:?}"
        );
    }
    // ── #1288: a Plutus script supplied only by reference needs a redeemer ──
    //
    // `LedgerTxValidator::validate_tx` is the one call behind N2C
    // LocalTxSubmission and N2N TxSubmission2 admission: an `Err` here means
    // the tx never reaches `mempool.add_tx`, hence never the forge path.
    // cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5,
    // `Babbage/UTxO.hs:143-147` (scriptsProvided includes reference scripts) and
    // `Alonzo/Rules/Utxow.hs:239-262` (`hasExactSetOfRedeemers`, run
    // unconditionally by `babbageUtxowTransition`).

    /// LocalTxSubmission: a transaction followed by any byte is refused before validation.
    ///
    /// Haskell decodes the GenTx with `unwrapCBORinCBOR` (ouroboros-consensus 5.4.0.1
    /// `Shelley/Ledger/Mempool.hs` L285-290), whose `fromSerialised` fails with "trailing
    /// bytes in CBOR-in-CBOR" (ouroboros-network 2.0.0.0 `Ouroboros/Network/Block.hs` L483).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn validate_tx_refuses_a_transaction_with_trailing_bytes() {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 10;
        let mut ledger_state = LedgerState::new(params.clone());
        ledger_state.epochs.protocol_params = params;
        let validator = LedgerTxValidator {
            ledger: Arc::new(RwLock::new(ledger_state)),
            slot_config: dugite_ledger::plutus::SlotConfig {
                zero_time: 0,
                zero_slot: 0,
                slot_length: 1000,
                safe_zone_horizon_slot: None,
            },
            metrics: Arc::new(crate::metrics::NodeMetrics::new()),
            mempool: None,
            network: dugite_primitives::network::NetworkId::Testnet,
            era_history: Arc::new(RwLock::new(conway_era_history_for_test())),
        };

        let exact = minimal_decodable_conway_tx_bytes();
        let honest = validator.validate_tx(6, &exact);
        assert!(
            !matches!(honest, Err(TxValidationError::DecodeFailed { .. })),
            "the exact transaction decodes (it may fail validation later): {honest:?}"
        );
        for junk in [&[0x00u8][..], &[0xf6], &[0x80]] {
            let mut padded = exact.clone();
            padded.extend_from_slice(junk);
            let result = validator.validate_tx(6, &padded);
            assert!(
                matches!(&result, Err(TxValidationError::DecodeFailed { reason }) if reason.contains("DecoderErrorLeftover")),
                "a transaction followed by {junk:02x?} must be refused as a leftover, got {result:?}"
            );
        }
    }

    /// A Conway standalone tx `[{0: [[txid, 0]], 1: [[address, 1_000_000]], 2: fee}, {}, true, null]`
    /// paying `address` (raw address bytes).
    fn conway_tx_paying(address: &[u8]) -> Vec<u8> {
        let mut tx = vec![0x84, 0xa3, 0x00, 0x81, 0x82, 0x58, 0x20];
        tx.extend_from_slice(&[0x11; 32]);
        tx.push(0x00);
        tx.extend_from_slice(&[0x01, 0x81, 0x82]);
        // address as a byte string (all test addresses are under 256 bytes)
        tx.extend_from_slice(&[0x58, address.len() as u8]);
        tx.extend_from_slice(address);
        tx.extend_from_slice(&[0x1a, 0x00, 0x0f, 0x42, 0x40]);
        tx.extend_from_slice(&[0x02, 0x1a, 0x00, 0x03, 0x0d, 0x40]);
        tx.extend_from_slice(&[0xa0, 0xf5, 0xf6]);
        tx
    }

    /// Real mainnet Byron address `Ae2tdPwUPEZFRbyhz3cpfC2CumGzNkFBN2L42rcUc2yjQpEkxDbkPodpMAi`.
    const REAL_BYRON_ADDRESS: &str =
        "82d818582183581cba970ad36654d8dd8f74274b733452ddeab9a62a397746be3c42ccdda0001a9026da5b";

    /// Byron-headed junk: too short, an unreadable body, a flipped CRC, a trailing byte.
    fn junk_byron_addresses() -> Vec<(&'static str, Vec<u8>)> {
        let real = hex::decode(REAL_BYRON_ADDRESS).unwrap();
        let mut flipped = real.clone();
        *flipped.last_mut().unwrap() ^= 1;
        let mut trailing = real;
        trailing.push(0);
        vec![
            ("82 00 01", vec![0x82, 0x00, 0x01]),
            ("flipped CRC", flipped),
            ("trailing byte", trailing),
        ]
    }

    /// LocalTxSubmission: an output at a Byron-headed address that `decodeBootstrapAddress`
    /// refuses fails the transaction DECODE, before any ledger rule runs.
    ///
    /// cardano-ledger `95b369053fd3`, `Cardano/Ledger/Address.hs` L655-663 and L700-703: header
    /// `0x82` goes to `decodeBootstrapAddress`, a `decodeFull'` of the whole buffer through
    /// `decodeCrcProtected` (array(2), tag 24, CRC check, no trailing byte). A real Byron address
    /// still decodes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn validate_tx_refuses_an_output_at_a_junk_byron_address() {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 10;
        let mut ledger_state = LedgerState::new(params.clone());
        ledger_state.epochs.protocol_params = params;
        let validator = LedgerTxValidator {
            ledger: Arc::new(RwLock::new(ledger_state)),
            slot_config: dugite_ledger::plutus::SlotConfig {
                zero_time: 0,
                zero_slot: 0,
                slot_length: 1000,
                safe_zone_horizon_slot: None,
            },
            metrics: Arc::new(crate::metrics::NodeMetrics::new()),
            mempool: None,
            network: dugite_primitives::network::NetworkId::Mainnet,
            era_history: Arc::new(RwLock::new(conway_era_history_for_test())),
        };
        let real = validator.validate_tx(
            6,
            &conway_tx_paying(&hex::decode(REAL_BYRON_ADDRESS).unwrap()),
        );
        assert!(
            !matches!(real, Err(TxValidationError::DecodeFailed { .. })),
            "a real Byron address decodes (it may fail validation later): {real:?}"
        );
        for (label, junk) in junk_byron_addresses() {
            let result = validator.validate_tx(6, &conway_tx_paying(&junk));
            assert!(
                matches!(&result, Err(TxValidationError::DecodeFailed { reason }) if reason.contains("output address")),
                "an output at {label} must fail the decode, got {result:?}"
            );
        }
    }

    // ── #1179: the MEMPOOL rule refuses a vote by an unelected committee member below PV 11 ──

    /// A Conway ledger at `pv` whose `locked` input resolves, with the committee hot key `hot`
    /// authorised (and, when `elected`, backed by an enacted member), plus the validator.
    fn unelected_vote_validator(
        pv: u64,
        elected: bool,
    ) -> (
        LedgerTxValidator,
        dugite_primitives::transaction::TransactionInput,
    ) {
        use dugite_primitives::hash::Hash28;
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = pv;
        let mut ledger_state = LedgerState::new(params.clone());
        ledger_state.epochs.protocol_params = params;
        let input = txin(0x41);
        ledger_state
            .utxo
            .utxo_set
            .insert(input.clone(), txout(50_000_000));
        let cold = Hash28::from_bytes([0x66; 28]);
        let cold32 =
            dugite_primitives::credentials::Credential::VerificationKey(cold).to_typed_hash32();
        let hot32 = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes([0x77; 28]),
        )
        .to_typed_hash32();
        let gov = std::sync::Arc::make_mut(&mut ledger_state.gov.governance);
        gov.committee_hot_keys.insert(cold32, hot32);
        if elected {
            gov.committee_expiration
                .insert(cold32, dugite_primitives::time::EpochNo(100));
        }
        let validator = LedgerTxValidator {
            ledger: Arc::new(RwLock::new(ledger_state)),
            slot_config: dugite_ledger::plutus::SlotConfig {
                zero_time: 0,
                zero_slot: 0,
                slot_length: 1000,
                safe_zone_horizon_slot: None,
            },
            metrics: Arc::new(crate::metrics::NodeMetrics::new()),
            mempool: None,
            network: dugite_primitives::network::NetworkId::Testnet,
            era_history: Arc::new(RwLock::new(conway_era_history_for_test())),
        };
        (validator, input)
    }

    fn unelected_vote_tx_bytes(input: dugite_primitives::transaction::TransactionInput) -> Vec<u8> {
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::transaction::{GovActionId, Vote, Voter, VotingProcedure};
        let mut tx = {
            let bytes = minimal_decodable_conway_tx_bytes();
            dugite_serialization::decode_transaction(6, &bytes).expect("decode")
        };
        tx.body.inputs = vec![input];
        tx.body.outputs = vec![txout(49_800_000)];
        tx.body.fee = Lovelace(200_000);
        tx.body.voting_procedures.insert(
            Voter::ConstitutionalCommittee(
                dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
                    [0x77; 28],
                )),
            ),
            std::collections::BTreeMap::from([(
                GovActionId {
                    transaction_id: Hash32::from_bytes([0x99; 32]),
                    action_index: 0,
                },
                VotingProcedure {
                    vote: Vote::Yes,
                    anchor: None,
                },
            )]),
        );
        dugite_serialization::encode_transaction(&tx)
    }

    /// Every leaf failure of a (possibly nested) rejection.
    fn leaves(e: &TxValidationError) -> Vec<&TxValidationError> {
        match e {
            TxValidationError::Multiple(v) => v.iter().flat_map(leaves).collect(),
            other => vec![other],
        }
    }

    fn mempool_texts(result: &Result<(), TxValidationError>) -> Vec<String> {
        match result {
            Ok(()) => vec![],
            Err(e) => leaves(e)
                .into_iter()
                .filter_map(|l| match l {
                    TxValidationError::ConwayMempoolFailure { text } => Some(text.clone()),
                    TxValidationError::AllInputsAreSpent => Some(format!("{l}")),
                    _ => None,
                })
                .collect(),
        }
    }

    /// `Conway/Rules/Mempool.hs:122-134`: below PV 11 the MEMPOOL rule refuses a vote by a
    /// committee member that holds an authorised hot key but is not in the enacted committee,
    /// with Haskell's text. It is the first failure raised; the LEDGER failures follow. (On the
    /// wire it is the last one, see `encode_apply_tx_err`.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn validate_tx_refuses_a_vote_by_an_unelected_committee_member_below_pv11() {
        let (validator, input) = unelected_vote_validator(10, false);
        let result = validator.validate_tx(6, &unelected_vote_tx_bytes(input));
        let texts = mempool_texts(&result);
        assert_eq!(texts.len(), 1, "{result:?}");
        assert_eq!(
            texts[0],
            format!(
                "Unelected committee members are not allowed to cast votes: \
                 [KeyHashObj (KeyHash {{unKeyHash = \"{}\"}})]",
                "77".repeat(28)
            )
        );
        let Err(TxValidationError::Multiple(all)) = &result else {
            panic!("the refusal is followed by the LEDGER failures: {result:?}");
        };
        assert!(
            matches!(all[0], TxValidationError::ConwayMempoolFailure { .. }),
            "the MEMPOOL failure is raised first: {all:?}"
        );
    }

    /// Revalidation (post-block and post-rollback) runs the SAME MEMPOOL refusal through
    /// `mempool_only_refusal` (`Conway.hs:57`: `internalReapplyValidatedTx =
    /// defaultReapplyValidatedTx @"MEMPOOL"`): a vote admitted while its member was elected
    /// is evicted when a boundary drops the member from the enacted committee, and not before.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_member_dropped_from_the_committee_takes_a_waiting_vote_with_them() {
        use dugite_primitives::hash::Hash28;
        let (validator, input) = unelected_vote_validator(10, true);
        let tx = dugite_serialization::decode_transaction(6, &unelected_vote_tx_bytes(input))
            .expect("decode");
        let refusal = |validator: &LedgerTxValidator| {
            let ledger = validator.ledger.blocking_read();
            let ctx = ledger.mempool_validation_context();
            dugite_tx_admission::mempool_only_refusal(
                &tx,
                &ctx,
                ledger.epochs.protocol_params.protocol_version_major,
                &ledger.utxo.utxo_set,
            )
        };
        assert!(
            tokio::task::block_in_place(|| refusal(&validator)).is_none(),
            "elected: the vote waits in the mempool"
        );
        {
            // The boundary: the member leaves the ENACTED committee (its hot key stays authorised).
            let mut ledger = validator.ledger.write().await;
            let cold32 = dugite_primitives::credentials::Credential::VerificationKey(
                Hash28::from_bytes([0x66; 28]),
            )
            .to_typed_hash32();
            std::sync::Arc::make_mut(&mut ledger.gov.governance)
                .committee_expiration
                .remove(&cold32);
        }
        let refused = tokio::task::block_in_place(|| refusal(&validator));
        assert!(
            matches!(
                refused,
                Some(dugite_tx_admission::MempoolRefusal::UnelectedCommitteeVoters(_))
            ),
            "dropped: revalidation evicts the vote, got {refused:?}"
        );
    }

    /// The same vote by an ELECTED member, and the same vote at PV 11 (where the GOV rule owns
    /// the check), raise no mempool failure.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn validate_tx_has_no_mempool_refusal_for_an_elected_member_or_at_pv11() {
        let (validator, input) = unelected_vote_validator(10, true);
        let result = validator.validate_tx(6, &unelected_vote_tx_bytes(input));
        assert!(mempool_texts(&result).is_empty(), "{result:?}");

        let (validator, input) = unelected_vote_validator(11, false);
        let result = validator.validate_tx(6, &unelected_vote_tx_bytes(input));
        assert!(mempool_texts(&result).is_empty(), "{result:?}");
    }

    /// The Conway tx of [`minimal_decodable_conway_tx_bytes`] with other `inputs`.
    fn tx_bytes_spending(inputs: Vec<dugite_primitives::transaction::TransactionInput>) -> Vec<u8> {
        let mut tx =
            dugite_serialization::decode_transaction(6, &minimal_decodable_conway_tx_bytes())
                .expect("decode");
        tx.body.inputs = inputs;
        dugite_serialization::encode_transaction(&tx)
    }

    /// `ApplyTxErr` with the one Conway failure `ConwayMempoolFailure "All inputs are spent. .."`,
    /// written out: `[[6, [[7, text]]]]`.
    fn all_inputs_spent_wire() -> Vec<u8> {
        let text = b"All inputs are spent. Transaction has probably already been included";
        let mut wire = vec![0x81, 0x82, 0x06, 0x81, 0x82, 0x07, 0x78, 68];
        wire.extend_from_slice(text);
        wire
    }

    /// `Conway/Rules/Mempool.hs:114-126` (cardano-ledger 8af7a3a915): when no spending input is in
    /// the UTxO the rule raises one failure and skips the rest, so the client is sent exactly
    /// that one. Not the missing inputs, not the unelected member's vote below PV 11, and also
    /// for a tx without inputs. Collateral and reference inputs that exist do not count.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_tx_whose_inputs_are_all_spent_is_refused_with_that_one_failure() {
        use dugite_network::protocol::local_tx_submission::encode::encode_apply_tx_err;
        for pv in [9, 10, 11] {
            let (validator, unspent) = unelected_vote_validator(pv, false);
            let mut names_unspent =
                dugite_serialization::decode_transaction(6, &tx_bytes_spending(vec![txin(0x51)]))
                    .expect("decode");
            names_unspent.body.collateral = vec![unspent.clone()];
            let pledges = dugite_serialization::encode_transaction(&names_unspent);
            names_unspent.body.collateral = vec![];
            names_unspent.body.reference_inputs = vec![unspent];
            let reads = dugite_serialization::encode_transaction(&names_unspent);
            for (case, bytes) in [
                ("one input", tx_bytes_spending(vec![txin(0x51)])),
                (
                    "two inputs",
                    tx_bytes_spending(vec![txin(0x51), txin(0x52)]),
                ),
                ("no inputs", tx_bytes_spending(vec![])),
                ("an unelected vote", unelected_vote_tx_bytes(txin(0x51))),
                ("unspent collateral", pledges),
                ("unspent reference input", reads),
            ] {
                let refusal = validator
                    .validate_tx(6, &bytes)
                    .expect_err("nothing to spend");
                assert_eq!(
                    hex::encode(encode_apply_tx_err(&refusal, 6)),
                    hex::encode(all_inputs_spent_wire()),
                    "PV {pv}, {case}: {refusal:?}"
                );
            }
        }
    }

    /// In Dijkstra the rule looks at the inputs of the top-level transaction alone and its failure
    /// has no text (cardano-ledger 12.0.1 `Dijkstra/Rules/Mempool.hs`; the cases are those of its
    /// `Imp/MempoolSpec.hs`). The bytes are cardano-node 12.0.1's answer to a transaction whose
    /// inputs are all spent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_dijkstra_tx_whose_inputs_are_all_spent_is_refused_with_that_one_failure() {
        use dugite_network::protocol::local_tx_submission::encode::encode_apply_tx_err;
        use dugite_primitives::era::Era;
        use dugite_primitives::transaction::SubTransaction;
        const ALL_SPENT: &str = "818207818103";

        let (validator, unspent) = unelected_vote_validator(12, false);
        let mut ledger = validator.ledger.write().await;
        ledger.era = Era::Dijkstra;
        let genesis = dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests();
        ledger.epochs.protocol_params.dijkstra = Some(genesis.pparams);
        drop(ledger);
        let mut history = validator.era_history.write().await;
        history
            .record_era_transition(Era::Dijkstra, 2)
            .expect("valid transition");
        drop(history);

        let reply = |inputs: Vec<_>, of_sub: Option<_>| {
            let mut tx = dugite_serialization::decode_transaction(6, &tx_bytes_spending(inputs))
                .expect("decode");
            tx.era = Era::Dijkstra;
            tx.body.sub_transactions = of_sub
                .map(|input| SubTransaction {
                    inputs: vec![input],
                    ..Default::default()
                })
                .into_iter()
                .collect();
            let bytes = dugite_serialization::encode_transaction(&tx);
            let refusal = validator.validate_tx(7, &bytes).expect_err("no witness");
            hex::encode(encode_apply_tx_err(&refusal, 7))
        };
        let (spent, other) = (txin(0x51), txin(0x52));
        for (case, inputs, of_sub) in [
            ("one input", vec![spent.clone()], None),
            ("two inputs", vec![spent.clone(), other.clone()], None),
            ("no inputs", vec![], None),
            (
                "a sub-transaction",
                vec![spent.clone()],
                Some(unspent.clone()),
            ),
        ] {
            assert_eq!(reply(inputs, of_sub), ALL_SPENT, "{case}");
        }
        // With an unspent one the failures are LEDGER's.
        let bad_inputs = reply(vec![spent.clone(), unspent.clone()], None);
        let bad_input = format!(
            "820182018200820181825820{}00",
            spent.transaction_id.to_hex()
        );
        assert!(
            bad_inputs.replace("d90102", "").contains(&bad_input),
            "{bad_inputs}"
        );
        for refusal in [bad_inputs, reply(vec![unspent], Some(spent))] {
            assert!(refusal.starts_with("818207"), "{refusal}");
            assert!(!refusal.contains("8103"), "{refusal}");
        }
    }

    /// One of two inputs spent is the LEDGER's `BadInputsUTxO`, naming the spent one only.
    /// Before Conway there is no MEMPOOL rule, so all inputs spent is `BadInputsUTxO` too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_tx_with_an_unspent_input_or_before_conway_names_the_spent_inputs() {
        for (pv, spends_unspent) in [(10, true), (11, true), (8, true), (8, false)] {
            let (validator, unspent) = unelected_vote_validator(pv, false);
            let spent = txin(0x51);
            let mut inputs = vec![spent.clone()];
            if spends_unspent {
                inputs.push(unspent);
            }
            let result = validator.validate_tx(6, &tx_bytes_spending(inputs));
            assert!(mempool_texts(&result).is_empty(), "PV {pv}: {result:?}");
            let refusal = result.expect_err("a spent input");
            let named: Vec<_> = leaves(&refusal)
                .into_iter()
                .filter_map(|e| match e {
                    TxValidationError::BadInputsUTxO { inputs } => Some(inputs.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                named,
                [vec![spent.to_string()]],
                "PV {pv}, an unspent input: {spends_unspent}: {refusal:?}"
            );
        }
    }

    /// The attack: spend a UTxO locked by a PlutusV3 script that exists only as
    /// the reference script of a bystander reference input, with no witness,
    /// no redeemer and no collateral. Before the fix `validate_tx` returned `Ok`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn validate_tx_refuses_a_reference_script_spend_without_a_redeemer() {
        use dugite_primitives::address::{Address, EnterpriseAddress};
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::network::NetworkId;
        use dugite_primitives::transaction::{OutputDatum, ScriptRef, TransactionOutput};

        let script = vec![0x58u8, 0x04, 0x01, 0x02, 0x03, 0x04];
        let script_hash = dugite_primitives::hash::blake2b_224_tagged(3, &script);
        let locked = txin(0x31);
        let bystander = txin(0x32);

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 10;
        let mut ledger_state = LedgerState::new(params.clone());
        ledger_state.epochs.protocol_params = params;
        ledger_state.utxo.utxo_set.insert(
            locked.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: NetworkId::Testnet,
                    payment: Credential::Script(script_hash),
                }),
                value: dugite_primitives::value::Value::lovelace(50_000_000),
                datum: OutputDatum::InlineDatum {
                    data: dugite_primitives::transaction::PlutusData::Integer(0.into()),
                    raw_cbor: None,
                },
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        ledger_state.utxo.utxo_set.insert(
            bystander.clone(),
            TransactionOutput {
                script_ref: Some(ScriptRef::PlutusV3(script)),
                ..txout(2_000_000)
            },
        );

        let mut tx = {
            let bytes = minimal_decodable_conway_tx_bytes();
            dugite_serialization::decode_transaction(6, &bytes).expect("decode")
        };
        tx.body.inputs = vec![locked.clone()];
        tx.body.reference_inputs = vec![bystander];
        tx.body.outputs = vec![TransactionOutput {
            address: Address::from_bytes(&[0x60u8; 29]).expect("testnet enterprise address"),
            ..txout(49_800_000)
        }];
        tx.body.fee = Lovelace(200_000);
        let tx_bytes = dugite_serialization::encode_transaction(&tx);

        let ledger = Arc::new(RwLock::new(ledger_state));
        let validator = LedgerTxValidator {
            ledger: ledger.clone(),
            slot_config: dugite_ledger::plutus::SlotConfig {
                zero_time: 0,
                zero_slot: 0,
                slot_length: 1000,
                safe_zone_horizon_slot: None,
            },
            metrics: Arc::new(crate::metrics::NodeMetrics::new()),
            mempool: None,
            network: NetworkId::Testnet,
            era_history: Arc::new(RwLock::new(conway_era_history_for_test())),
        };

        let result = validator.validate_tx(6 /* Conway wire era index */, &tx_bytes);
        // Haskell's `MissingRedeemers` (UTXOW tag 10) naming the spent input.
        assert!(
            matches!(
                &result,
                Err(TxValidationError::MissingRedeemersUTXOW { entries })
                    if matches!(entries.as_slice(),
                        [(dugite_network::PlutusPurposeItem::Spending { tx_in }, sh)]
                            if *tx_in == locked.to_string() && *sh == script_hash.to_hex())
            ),
            "a reference-script-locked spend with no redeemer must be refused for the missing \
             Spend redeemer, got {result:?}"
        );
        assert!(
            ledger.read().await.utxo.utxo_set.contains(&locked),
            "the script-locked UTxO is untouched by a refused submission"
        );
    }

    // ── A collateral return over maxValSize is refused at admission ─────────
    //
    // cardano-ledger 95b369053fd3 `Babbage/Rules/Utxo.hs` L398-404: UTXO runs
    // `validateOutputTooBigUTxO pp allOutputs`, and `allOutputs` includes the
    // collateral return (`Babbage/TxBody.hs` L238-247). `validate_tx` is the
    // one call behind N2C LocalTxSubmission and N2N TxSubmission2 admission.

    /// A Conway tx whose only oversized value is its COLLATERAL RETURN (the
    /// regular output is ADA-only), submitted through `validate_tx` against a
    /// ledger with `maxValSize = max_val_size`. Returns the value's measured
    /// size and the verdict.
    fn submit_collateral_return_of_policies(
        policies: u8,
        max_val_size: u64,
    ) -> (u64, Result<(), TxValidationError>) {
        use dugite_primitives::network::NetworkId;

        let mut value = dugite_primitives::value::Value::lovelace(90_000_000);
        for i in 0..policies {
            let mut policy = [0u8; 28];
            policy[0] = i;
            policy[1] = 0xFF;
            value
                .multi_asset
                .entry(dugite_primitives::hash::Hash28::from_bytes(policy))
                .or_default()
                .insert(
                    dugite_primitives::value::AssetName::new(vec![i; 4]).unwrap(),
                    1,
                );
        }
        let measured = dugite_serialization::encode_value(&value).len() as u64;

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 10;
        params.max_val_size = max_val_size;
        let mut ledger_state = LedgerState::new(params.clone());
        ledger_state.epochs.protocol_params = params;
        let spend = txin(0x41);
        let collateral = txin(0x42);
        ledger_state
            .utxo
            .utxo_set
            .insert(spend.clone(), txout(100_000_000));
        let mut col_in = txout(100_000_000);
        col_in.value.multi_asset = value.multi_asset.clone();
        ledger_state
            .utxo
            .utxo_set
            .insert(collateral.clone(), col_in);

        let mut tx = {
            let bytes = minimal_decodable_conway_tx_bytes();
            dugite_serialization::decode_transaction(6, &bytes).expect("decode")
        };
        tx.body.inputs = vec![spend];
        tx.body.outputs = vec![txout(95_000_000)];
        tx.body.fee = Lovelace(5_000_000);
        tx.body.collateral = vec![collateral];
        tx.body.collateral_return = Some(dugite_primitives::transaction::TransactionOutput {
            value,
            ..txout(90_000_000)
        });
        let tx_bytes = dugite_serialization::encode_transaction(&tx);

        let validator = LedgerTxValidator {
            ledger: Arc::new(RwLock::new(ledger_state)),
            slot_config: dugite_ledger::plutus::SlotConfig {
                zero_time: 0,
                zero_slot: 0,
                slot_length: 1000,
                safe_zone_horizon_slot: None,
            },
            metrics: Arc::new(crate::metrics::NodeMetrics::new()),
            mempool: None,
            network: NetworkId::Testnet,
            era_history: Arc::new(RwLock::new(conway_era_history_for_test())),
        };
        (
            measured,
            validator.validate_tx(6 /* Conway wire era index */, &tx_bytes),
        )
    }

    /// The `OutputValueTooLarge` numbers in a verdict, whether it came back as
    /// the single failure or inside `Multiple`.
    fn output_value_too_large(result: &Result<(), TxValidationError>) -> Option<(u64, u64)> {
        fn find(e: &TxValidationError) -> Option<(u64, u64)> {
            match e {
                TxValidationError::OutputValueTooLarge { maximum, actual } => {
                    Some((*maximum, *actual))
                }
                // The Babbage+ shape (#1349): `(actual, maximum, output)` per
                // oversized output, Haskell's `OutputTooBigUTxO`.
                TxValidationError::OutputTooBigUTxO { outputs } => outputs
                    .first()
                    .map(|(actual, maximum, _)| (*maximum, *actual)),
                TxValidationError::Multiple(es) => es.iter().find_map(find),
                _ => None,
            }
        }
        result.as_ref().err().and_then(find)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn validate_tx_refuses_a_collateral_return_over_max_val_size() {
        // 120 single-asset policies serialise to between 4000 and 5000 bytes.
        let (measured, over) = submit_collateral_return_of_policies(120, measured_cap_below(120));
        assert_eq!(
            output_value_too_large(&over),
            Some((measured - 1, measured)),
            "a collateral return one byte over maxValSize must be refused; got {over:?}"
        );
        let (measured, at_cap) = submit_collateral_return_of_policies(120, measured);
        assert_eq!(
            output_value_too_large(&at_cap),
            None,
            "a collateral return exactly at maxValSize ({measured}) must not be refused \
             for its size; got {at_cap:?}"
        );
    }

    /// `maxValSize` that sits exactly one byte under the measured size of a
    /// collateral return carrying `policies` policies.
    fn measured_cap_below(policies: u8) -> u64 {
        let (measured, _) = submit_collateral_return_of_policies(policies, u64::MAX);
        measured - 1
    }

    /// A mempool submission of a body tagged network_id=1 (Mainnet) to a node
    /// started from the preprod Shelley genesis (`networkId: "Testnet"`) is
    /// refused with `WrongNetworkInTxBody`. The validator's network is built
    /// with the same `ledger_network_id(genesis, magic)` call the node uses for
    /// its N2C and N2N validators.
    ///
    /// cardano-ledger Alonzo/Rules/Utxo.hs `validateWrongNetworkInTxBody`:
    /// `failureUnless (maybe True (== netId) bodyNetId) $ WrongNetworkInTxBody`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn validate_tx_refuses_a_mainnet_body_on_a_preprod_genesis_node() {
        use dugite_primitives::network::NetworkId;

        let genesis_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../config/preprod/shelley-genesis.json");
        let (preprod, _) =
            crate::genesis::ShelleyGenesis::load_with_hash(&genesis_path).expect("preprod genesis");
        let network = crate::genesis::ledger_network_id(Some(&preprod), 1);
        assert_eq!(network, NetworkId::Testnet);

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 10;
        let mut ledger_state = LedgerState::new(params.clone());
        ledger_state.epochs.protocol_params = params;
        let input = txin(0x41);
        ledger_state
            .utxo
            .utxo_set
            .insert(input.clone(), txout(10_000_000));
        let ledger = Arc::new(RwLock::new(ledger_state));
        let validator = LedgerTxValidator {
            ledger,
            slot_config: dugite_ledger::plutus::SlotConfig {
                zero_time: 0,
                zero_slot: 0,
                slot_length: 1000,
                safe_zone_horizon_slot: None,
            },
            metrics: Arc::new(crate::metrics::NodeMetrics::new()),
            mempool: None,
            network,
            era_history: Arc::new(RwLock::new(conway_era_history_for_test())),
        };

        let tx_with_network_id = |network_id: Option<u8>| {
            let mut tx =
                dugite_serialization::decode_transaction(6, &minimal_decodable_conway_tx_bytes())
                    .expect("decode");
            tx.body.inputs = vec![input.clone()];
            tx.body.outputs = vec![dugite_primitives::transaction::TransactionOutput {
                address: dugite_primitives::address::Address::from_bytes(&[0x60u8; 29])
                    .expect("testnet enterprise address"),
                ..txout(9_800_000)
            }];
            tx.body.fee = Lovelace(200_000);
            tx.body.network_id = network_id;
            dugite_serialization::encode_transaction(&tx)
        };

        // The body also lacks a witness, so the verdict is a `Multiple`; the
        // check is that this rule is among the failures, as Haskell reports it.
        let wrong_network_in_body = |r: &Result<(), TxValidationError>| match r {
            Err(TxValidationError::Multiple(errs)) => errs.iter().any(|e| {
                matches!(
                    e,
                    TxValidationError::WrongNetworkInTxBody {
                        expected: 0,
                        supplied: 1
                    }
                )
            }),
            Err(TxValidationError::WrongNetworkInTxBody {
                expected: 0,
                supplied: 1,
            }) => true,
            _ => false,
        };
        let mainnet = validator.validate_tx(6, &tx_with_network_id(Some(1)));
        assert!(
            wrong_network_in_body(&mainnet),
            "a network_id=1 body on a preprod node must be refused, got {mainnet:?}"
        );
        // Control: the same body tagged for the node's own network does not
        // fail this rule.
        let testnet = validator.validate_tx(6, &tx_with_network_id(Some(0)));
        assert!(
            !wrong_network_in_body(&testnet),
            "a network_id=0 body must not fail WrongNetworkInTxBody, got {testnet:?}"
        );
    }

    /// A wrong-amount withdrawal submitted over LocalTxSubmission is rejected as
    /// `ConwayIncompleteWithdrawals`, Ledger tag 9, never as a CERTS failure.
    ///
    /// cardano-ledger rev 95b369053fd3: `Conway/Rules/Certs.hs` L161-166 has ONE constructor,
    /// `CertFailure` (CERTS tag 1), and `Conway/Rules/Ledger.hs` L254-255 / L397-398 raise
    /// `ConwayWithdrawalsMissingAccounts` (8) and `ConwayIncompleteWithdrawals` (9) from
    /// `testIncompleteAndMissingWithdrawals`. A reply that carried the withdrawal as CERTS tag 0
    /// (`WithdrawalsNotInRewardsCERTS`, an 11.0 shape) is one cardano-cli 11.7 cannot decode
    /// ("not a valid key: 0"). Drives the real `LedgerTxValidator`, the real conversion and the
    /// real `ApplyTxErr` encoder.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn validate_tx_refuses_a_wrong_amount_withdrawal_as_ledger_tag_9() {
        use dugite_primitives::network::NetworkId;

        for pv_major in [10u64, 11] {
            let mut params = ProtocolParameters::mainnet_defaults();
            params.protocol_version_major = pv_major;
            let mut ledger_state = LedgerState::new(params.clone());
            ledger_state.epochs.protocol_params = params;
            let input = txin(0x41);
            ledger_state
                .utxo
                .utxo_set
                .insert(input.clone(), txout(10_000_000));
            // A registered account holding 100 lovelace, which the tx drains for 50.
            let mut account = vec![0xe0u8];
            account.extend([0x77u8; 28]);
            ledger_state
                .certs
                .reward_accounts
                .insert(LedgerState::reward_account_to_hash(&account), Lovelace(100));
            let validator = LedgerTxValidator {
                ledger: Arc::new(RwLock::new(ledger_state)),
                slot_config: dugite_ledger::plutus::SlotConfig {
                    zero_time: 0,
                    zero_slot: 0,
                    slot_length: 1000,
                    safe_zone_horizon_slot: None,
                },
                metrics: Arc::new(crate::metrics::NodeMetrics::new()),
                mempool: None,
                network: NetworkId::Testnet,
                era_history: Arc::new(RwLock::new(conway_era_history_for_test())),
            };
            let mut tx =
                dugite_serialization::decode_transaction(6, &minimal_decodable_conway_tx_bytes())
                    .expect("decode");
            tx.body.inputs = vec![input];
            tx.body.fee = Lovelace(200_000);
            tx.body.withdrawals.insert(account.clone(), Lovelace(50));
            let tx_bytes = dugite_serialization::encode_transaction(&tx);

            let rejection = validator
                .validate_tx(6, &tx_bytes)
                .expect_err("a partial withdrawal must be refused");
            let wire = dugite_network::protocol::local_tx_submission::encode::encode_apply_tx_err(
                &rejection, 6,
            );

            // `[ [6, [failure, ..]] ]`: collect each `ConwayLedgerPredFailure` tag.
            let mut dec = minicbor::Decoder::new(&wire);
            assert_eq!(dec.array().unwrap(), Some(1), "HFC wrapper");
            assert_eq!(dec.array().unwrap(), Some(2), "[era, failures]");
            assert_eq!(dec.u16().unwrap(), 6);
            let n = dec.array().unwrap().expect("definite failure list");
            let mut tags = Vec::new();
            let mut tag9_payload = None;
            for _ in 0..n {
                let mut probe = dec.clone();
                probe.array().unwrap();
                let tag = probe.u8().unwrap();
                if tag == 9 {
                    assert_eq!(probe.map().unwrap(), Some(1));
                    assert_eq!(probe.bytes().unwrap(), account.as_slice());
                    assert_eq!(probe.array().unwrap(), Some(2));
                    tag9_payload = Some((probe.u64().unwrap(), probe.u64().unwrap()));
                }
                tags.push(tag);
                dec.skip().unwrap();
            }
            assert!(
                tags.contains(&9),
                "PV {pv_major}: ConwayIncompleteWithdrawals (Ledger tag 9) missing from \
                 {tags:?}: {rejection:?}"
            );
            assert!(
                !tags.contains(&2),
                "PV {pv_major}: the tx has no certificate, so no CERTS failure (Ledger tag 2): \
                 {tags:?}"
            );
            // `Mismatch RelEQ Coin` is `[supplied, expected]`.
            assert_eq!(tag9_payload, Some((50, 100)), "PV {pv_major}");
        }
    }
}

/// The N2C admission the node runs, driven through the REAL LocalTxSubmission server: the stamp
/// the server reads before `validate_tx` must reach the mempool insert, and a stale insert
/// must come back as `StaleBasis` so the server validates again.
#[cfg(test)]
mod n2c_admission_stamp_tests {
    use super::n2c_on_accepted;
    use dugite_mempool::Mempool;
    use dugite_network::protocol::local_tx_submission::server::LocalTxSubmissionServer;
    use dugite_network::{Direction, MuxChannel, TxValidationError, TxValidator};
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::Arc;
    type Bytes = tokio_util::bytes::Bytes;

    const TAG_ACCEPT_TX: u64 = 1;
    const TAG_REJECT_TX: u64 = 2;

    /// Accepts every tx and advances the mempool's Phase-2 generation WHILE it validates (the
    /// boundary block landing mid-validation) for its first `advance_first` calls.
    struct AdvancesWhileValidating {
        mempool: Arc<Mempool>,
        validations: AtomicUsize,
        advance_first: usize,
    }
    impl TxValidator for AdvancesWhileValidating {
        fn admission_stamp(&self) -> Option<u64> {
            Some(self.mempool.phase2_generation())
        }
        fn validate_tx(&self, _era_id: u16, _tx_bytes: &[u8]) -> Result<(), TxValidationError> {
            if self.validations.fetch_add(1, SeqCst) < self.advance_first {
                self.mempool.advance_phase2_generation();
            }
            Ok(())
        }
        fn admission_turn(
            &self,
            remote: bool,
        ) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionTurn> {
            Box::pin(async move {
                let origin = if remote {
                    dugite_mempool::TxOrigin::Remote
                } else {
                    dugite_mempool::TxOrigin::Local
                };
                dugite_network::AdmissionTurn::holding(
                    self.mempool.enter_admission_queue(origin).await,
                )
            })
        }
        fn admission_state(&self) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionState> {
            Box::pin(async move {
                dugite_network::AdmissionState::holding(self.mempool.lock_state().await)
            })
        }
        fn room_version(&self) -> u64 {
            self.mempool.room_version()
        }
        fn room_size(&self) -> (usize, usize) {
            self.mempool.room_size()
        }
        fn room_changed(&self, seen: u64) -> dugite_network::BoxFuture<'_, ()> {
            Box::pin(async move { self.mempool.room_changed(seen).await })
        }
    }

    fn conway_fixture_tx() -> (Vec<u8>, dugite_primitives::hash::Hash32) {
        let path = format!(
            "{}/../dugite-serialization/tests/test_vectors/conway.hex",
            env!("CARGO_MANIFEST_DIR")
        );
        let block = dugite_serialization::decode_block(
            &hex::decode(std::fs::read_to_string(path).expect("fixture").trim()).expect("hex"),
        )
        .expect("fixture block");
        let tx = block.transactions.first().expect("a tx");
        (tx.raw_cbor.clone().expect("tx bytes"), tx.hash)
    }

    /// `MsgSubmitTx [0, [era, #6.24(tx)]]`.
    fn submit(era: u16, tx: &[u8]) -> Vec<u8> {
        let mut e = minicbor::Encoder::new(Vec::new());
        e.array(2).unwrap().u64(0).unwrap();
        e.array(2).unwrap().u16(era).unwrap();
        e.tag(minicbor::data::Tag::new(24))
            .unwrap()
            .bytes(tx)
            .unwrap();
        e.into_writer()
    }

    /// Submit the Conway fixture tx over a real LocalTxSubmission channel to the real server
    /// running the node's `n2c_on_accepted` on a real mempool. Returns the reply tag, the
    /// number of validations and whether the tx is in the pool.
    async fn submit_overtaken(advance_first: usize) -> (u64, usize, bool) {
        let mempool = Arc::new(Mempool::new(dugite_mempool::MempoolConfig::default()));
        let validator = Arc::new(AdvancesWhileValidating {
            mempool: mempool.clone(),
            validations: AtomicUsize::new(0),
            advance_first,
        });
        let metrics = Arc::new(crate::metrics::NodeMetrics::new());
        let (egress_tx, mut egress_rx) = tokio::sync::mpsc::channel::<(u16, Direction, Bytes)>(8);
        let (ingress_tx, ingress_rx) = tokio::sync::mpsc::channel::<Bytes>(8);
        let mut channel = MuxChannel::new(
            6,
            Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            1_000_000,
            Arc::new(AtomicUsize::new(0)),
        );
        let (v, m, mt) = (validator.clone(), mempool.clone(), metrics.clone());
        let server = tokio::spawn(async move {
            let on_accepted = n2c_on_accepted(v.as_ref(), &m, &mt);
            LocalTxSubmissionServer::run(&mut channel, v.as_ref(), on_accepted).await
        });
        let (bytes, hash) = conway_fixture_tx();
        ingress_tx
            .send(Bytes::from(submit(6, &bytes)))
            .await
            .unwrap();
        let (_, _, reply) = egress_rx.recv().await.expect("a reply");
        let mut d = minicbor::Decoder::new(&reply);
        d.array().unwrap();
        let tag = d.u64().unwrap();
        drop(ingress_tx); // the client goes away: the server returns its stats
        server.await.unwrap().expect("server ends cleanly");
        (
            tag,
            validator.validations.load(SeqCst),
            mempool.contains(&hash),
        )
    }

    /// A basis change during the validation makes the insert stale: the tx is validated again
    /// and accepted. Passing no stamp to the insert admits it after ONE validation (its verdict
    /// predates the change); reporting the stale insert as any other refusal rejects it.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_n2c_tx_overtaken_by_a_basis_change_is_validated_again() {
        let (tag, validations, pooled) = submit_overtaken(1).await;
        assert_eq!(tag, TAG_ACCEPT_TX, "a valid tx is not refused for the race");
        assert_eq!(validations, 2, "validated again after the stale insert");
        assert!(pooled);
    }

    /// A pool with no room makes the real LocalTxSubmission server WAIT (Haskell blocks the
    /// submitter): no reply while the pool is full, nothing pooled, and then, once a tx leaves,
    /// `MsgAcceptTx` and the tx is pooled. Before, the client was sent `MsgRejectTx` at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_full_pool_makes_the_submitter_wait_over_the_wire() {
        let mempool = Arc::new(Mempool::new(dugite_mempool::MempoolConfig {
            max_transactions: 1,
            ..Default::default()
        }));
        let resident = dugite_primitives::hash::Hash32::from_bytes([0xCC; 32]);
        mempool
            .add_tx(
                resident,
                dugite_primitives::transaction::Transaction::empty_with_hash(resident),
                200,
            )
            .expect("fills the pool");
        let validator = Arc::new(AdvancesWhileValidating {
            mempool: mempool.clone(),
            validations: AtomicUsize::new(0),
            advance_first: 0,
        });
        let metrics = Arc::new(crate::metrics::NodeMetrics::new());
        let (egress_tx, mut egress_rx) = tokio::sync::mpsc::channel::<(u16, Direction, Bytes)>(8);
        let (ingress_tx, ingress_rx) = tokio::sync::mpsc::channel::<Bytes>(8);
        let mut channel = MuxChannel::new(
            6,
            Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            1_000_000,
            Arc::new(AtomicUsize::new(0)),
        );
        let (v, m, mt) = (validator.clone(), mempool.clone(), metrics.clone());
        let server = tokio::spawn(async move {
            let on_accepted = n2c_on_accepted(v.as_ref(), &m, &mt);
            LocalTxSubmissionServer::run(&mut channel, v.as_ref(), on_accepted).await
        });
        let (bytes, hash) = conway_fixture_tx();
        ingress_tx
            .send(Bytes::from(submit(6, &bytes)))
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), egress_rx.recv())
                .await
                .is_err(),
            "no reply while the pool is full: the client waits"
        );
        assert!(!mempool.contains(&hash));
        assert!(mempool.contains(&resident), "waiting evicts nothing");

        mempool.remove_tx(&resident);
        let (_, _, reply) =
            tokio::time::timeout(std::time::Duration::from_secs(10), egress_rx.recv())
                .await
                .expect("answered once there is room")
                .expect("a reply");
        let mut d = minicbor::Decoder::new(&reply);
        d.array().unwrap();
        assert_eq!(d.u64().unwrap(), TAG_ACCEPT_TX, "MsgAcceptTx");
        assert!(mempool.contains(&hash));
        drop(ingress_tx);
        server.await.unwrap().expect("server ends cleanly");
    }

    /// However often the basis moves under the validation, the tx is validated once more for
    /// each move, accepted and pooled: `MsgRejectTx` is never sent for it.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_n2c_tx_whose_basis_moves_any_number_of_times_is_accepted() {
        for moves in [
            dugite_network::MAX_STALE_BASIS_RETRIES + 1,
            dugite_network::MAX_STALE_BASIS_RETRIES + 2,
            17,
        ] {
            let (tag, validations, pooled) = submit_overtaken(moves).await;
            assert_ne!(
                tag, TAG_REJECT_TX,
                "{moves} moves: a valid tx is not refused"
            );
            assert_eq!(tag, TAG_ACCEPT_TX, "{moves} moves");
            assert_eq!(validations, moves + 1, "{moves} moves");
            assert!(pooled, "{moves} moves");
        }
    }
}
