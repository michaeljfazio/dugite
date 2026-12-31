use dugite_primitives::address::Address;
use dugite_primitives::hash::TransactionHash;
use dugite_primitives::transaction::{TransactionInput, TransactionOutput};
use dugite_primitives::value::Lovelace;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

use crate::utxo_store::UtxoStore;

/// Default for `indexing_enabled` during serde deserialization.
/// Returns `true` so that address indexing is active by default after loading.
fn default_indexing_enabled() -> bool {
    true
}

// ---------------------------------------------------------------------------
// UtxoLookup trait — abstraction over UTxO lookup
// ---------------------------------------------------------------------------

/// Read-only UTxO lookup interface.
///
/// This trait allows the transaction validation pipeline to work against both
/// the authoritative on-chain `UtxoSet` and the `CompositeUtxoView` (which
/// overlays unconfirmed mempool outputs on top of the on-chain set).
///
/// All `validate_transaction_*` functions are generic over this trait so that
/// the mempool validator can pass a composite view without modifying the live
/// ledger state.
pub trait UtxoLookup {
    /// Look up a UTxO by spending input reference.
    fn lookup(&self, input: &TransactionInput) -> Option<TransactionOutput>;

    /// Check if a UTxO exists.
    fn contains(&self, input: &TransactionInput) -> bool {
        self.lookup(input).is_some()
    }
}

impl UtxoLookup for UtxoSet {
    fn lookup(&self, input: &TransactionInput) -> Option<TransactionOutput> {
        UtxoSet::lookup(self, input)
    }

    fn contains(&self, input: &TransactionInput) -> bool {
        UtxoSet::contains(self, input)
    }
}

// ---------------------------------------------------------------------------
// CompositeUtxoView — on-chain UTxO set + virtual mempool overlay
// ---------------------------------------------------------------------------

/// A read-only composite UTxO view that consults the on-chain `UtxoSet` first
/// and falls back to a virtual overlay (from the mempool) on a miss.
///
/// This allows chained (dependent) transactions to be validated against pending
/// mempool outputs without modifying the live ledger state, matching the
/// behaviour of Haskell cardano-node's virtual UTxO.
///
/// # Thread safety
/// `CompositeUtxoView` holds a shared reference to the on-chain `UtxoSet` and
/// an owned snapshot of the mempool's virtual UTxO entries.  Lookups are
/// read-only and therefore safe for concurrent use.
pub struct CompositeUtxoView<'a, U = UtxoSet> {
    /// Primary: the authoritative on-chain UTxO set (behind a read-lock borrow), or a view of it.
    on_chain: &'a U,
    /// Fallback: a snapshot of virtual UTxO entries from pending mempool txs.
    /// Keyed by `TransactionInput { transaction_id = mempool_tx_hash, index }`.
    virtual_utxo: HashMap<TransactionInput, TransactionOutput>,
}

impl<'a, U: UtxoLookup> CompositeUtxoView<'a, U> {
    /// Create a composite view from an on-chain `UtxoSet` reference and a
    /// virtual UTxO snapshot taken from the mempool.
    pub fn new(
        on_chain: &'a U,
        virtual_utxo: HashMap<TransactionInput, TransactionOutput>,
    ) -> Self {
        CompositeUtxoView {
            on_chain,
            virtual_utxo,
        }
    }
}

impl<U: UtxoLookup> UtxoLookup for CompositeUtxoView<'_, U> {
    /// Look up an input: check on-chain first, then the virtual overlay.
    fn lookup(&self, input: &TransactionInput) -> Option<TransactionOutput> {
        self.on_chain
            .lookup(input)
            .or_else(|| self.virtual_utxo.get(input).cloned())
    }

    fn contains(&self, input: &TransactionInput) -> bool {
        self.on_chain.contains(input) || self.virtual_utxo.contains_key(input)
    }
}

/// The UTxO set: maps transaction inputs to their unspent outputs.
///
/// Supports two backends:
/// - **In-memory** (`HashMap`): used for tests and legacy mode
/// - **On-disk** (`UtxoStore` backed by `dugite-lsm`): used in production,
///   dramatically reduces memory usage for large UTxO sets (mainnet ~20M entries)
///
/// When an `UtxoStore` is attached, all operations delegate to it and the
/// in-memory `utxos` HashMap is unused. The store is `#[serde(skip)]` — it is
/// managed separately during snapshot save/load.
#[derive(Debug, Serialize, Deserialize)]
pub struct UtxoSet {
    utxos: Entries,
    /// Secondary index: address → set of TransactionInputs at that address.
    /// Skipped during serialization and rebuilt on load via `rebuild_address_index()`.
    #[serde(skip)]
    address_index: HashMap<Address, Vec<TransactionInput>>,
    /// When false, address index operations are skipped (for fast replay).
    /// Call `rebuild_address_index()` after re-enabling.
    #[serde(skip, default = "default_indexing_enabled")]
    indexing_enabled: bool,
    /// Optional LSM-tree backed store. When present, all operations delegate to it.
    /// The in-memory `utxos` HashMap is unused when this is set.
    #[serde(skip)]
    store: Option<UtxoStore>,
    /// Undo journal: while `Some`, every `insert` / `remove` records the
    /// entry's PRIOR value (`None` = absent), oldest first, so
    /// [`Self::rollback_journal`] can restore the set exactly. Opened by
    /// [`Self::begin_journal`] around a block apply whose failure must leave
    /// no trace. Never persisted.
    #[serde(skip)]
    journal: Option<Vec<(TransactionInput, Option<TransactionOutput>)>>,
    /// Whether the attached store is known to hold the UTxO set at the
    /// ledger tip. See [`Self::store_is_paired`]. Never persisted: it is
    /// established at every open.
    #[serde(skip)]
    store_paired: bool,
    /// Set by `LedgerState::attach_utxo_store` when it filled an empty store
    /// from this set's inline UTxOs. Consumed by the restore that follows the
    /// attach. Never persisted.
    #[serde(skip)]
    drained_at_attach: bool,
    /// This state has no UTxO set, see [`Self::absent`]. Never persisted.
    #[serde(skip)]
    absent: bool,
    /// What lookups are answered from, see [`Self::of_view`]. Never persisted.
    #[serde(skip)]
    view: Option<std::sync::Arc<crate::utxo_store::UtxoReadView>>,
}

/// The entries of a set without a store. It is saved as a map, whichever it is.
#[derive(Debug, Clone)]
enum Entries {
    Own(HashMap<TransactionInput, TransactionOutput>),
    /// See [`UtxoSet::share`].
    Shared(imbl::HashMap<TransactionInput, Arc<TransactionOutput>>),
}

impl Default for Entries {
    fn default() -> Self {
        Entries::Own(HashMap::new())
    }
}

impl Entries {
    fn get(&self, input: &TransactionInput) -> Option<&TransactionOutput> {
        match self {
            Entries::Own(entries) => entries.get(input),
            Entries::Shared(entries) => entries.get(input).map(|output| &**output),
        }
    }

    fn insert(&mut self, input: TransactionInput, output: TransactionOutput) {
        match self {
            Entries::Own(entries) => drop(entries.insert(input, output)),
            Entries::Shared(entries) => drop(entries.insert(input, Arc::new(output))),
        }
    }

    fn remove(&mut self, input: &TransactionInput) -> Option<TransactionOutput> {
        match self {
            Entries::Own(entries) => entries.remove(input),
            Entries::Shared(entries) => entries.remove(input).map(Arc::unwrap_or_clone),
        }
    }

    fn len(&self) -> usize {
        match self {
            Entries::Own(entries) => entries.len(),
            Entries::Shared(entries) => entries.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn iter(&self) -> Box<dyn Iterator<Item = (&TransactionInput, &TransactionOutput)> + '_> {
        match self {
            Entries::Own(entries) => Box::new(entries.iter()),
            Entries::Shared(entries) => Box::new(entries.iter().map(|(i, o)| (i, &**o))),
        }
    }
}

impl Serialize for Entries {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter())
    }
}

impl<'de> Deserialize<'de> for Entries {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        HashMap::deserialize(deserializer).map(Entries::Own)
    }
}

impl UtxoSet {
    pub fn new() -> Self {
        UtxoSet {
            utxos: Entries::default(),
            address_index: HashMap::new(),
            indexing_enabled: true,
            store: None,
            journal: None,
            store_paired: false,
            drained_at_attach: false,
            absent: false,
            view: None,
        }
    }

    /// The set of a state that has none, as every state a `LedgerSeq` rebuilds: the outputs are
    /// in the live ledger only. That is not an empty set, in which every input would be unknown,
    /// so asking it for an output, or changing it, panics. [`Self::attach_store`] gives the state
    /// a set.
    pub fn absent() -> Self {
        UtxoSet {
            absent: true,
            ..Self::new()
        }
    }

    /// The set of a state that was copied from the live ledger, whose store `view` is of: it
    /// answers lookups from there. Anything else panics, as on [`Self::absent`].
    pub fn of_view(view: crate::utxo_store::UtxoReadView) -> Self {
        UtxoSet {
            view: Some(std::sync::Arc::new(view)),
            ..Self::absent()
        }
    }

    /// The set as it is now, to look outputs up in while blocks are applied to this one. It has no
    /// index of addresses. Without a store it is a full copy unless [`Self::share`] was called.
    pub fn as_it_is(&self) -> Self {
        if let Some(view) = &self.view {
            return UtxoSet {
                view: Some(view.clone()),
                ..Self::absent()
            };
        }
        match self.read_view() {
            Some(view) => Self::of_view(view),
            None => UtxoSet {
                utxos: self.utxos.clone(),
                indexing_enabled: false,
                ..Self::new()
            },
        }
    }

    /// Make [`Self::as_it_is`] cheap for a set in memory, for a node that runs: from here on
    /// a copy shares its entries. A change costs more then, so a replay goes without. Nothing to
    /// do with a store.
    pub fn share(&mut self) {
        if let Entries::Own(entries) = &mut self.utxos {
            let entries = std::mem::take(entries).into_iter();
            self.utxos = Entries::Shared(entries.map(|(i, o)| (i, Arc::new(o))).collect());
        }
    }

    /// Whether this is the set of a state that has none ([`Self::absent`]).
    pub fn is_absent(&self) -> bool {
        self.absent
    }

    fn assert_present(&self) {
        assert!(
            !self.absent,
            "this ledger state has no UTxO set: read the live ledger's"
        );
    }

    /// Start recording an undo journal (see [`Self::rollback_journal`]).
    /// Replaces any journal already open.
    pub fn begin_journal(&mut self) {
        self.journal = Some(Vec::new());
    }

    /// Stop recording and drop the journal: the changes made since
    /// [`Self::begin_journal`] are kept.
    pub fn commit_journal(&mut self) {
        self.journal = None;
    }

    /// Stop recording and undo every change made since
    /// [`Self::begin_journal`], newest first, so each entry (with the address
    /// index, and the LSM store when one is attached) is back to its value
    /// before the first change. No-op when no journal is open.
    pub fn rollback_journal(&mut self) {
        let Some(entries) = self.journal.take() else {
            return;
        };
        for (input, prior) in entries.into_iter().rev() {
            match prior {
                Some(output) => self.insert(input, output),
                None => {
                    self.remove(&input);
                }
            }
        }
    }

    /// `true` while an undo journal is open.
    pub fn journal_is_open(&self) -> bool {
        self.journal.is_some()
    }

    /// Attach an LSM-backed UtxoStore. All subsequent operations will delegate to it.
    /// Any existing in-memory UTxOs are NOT migrated — this is intended for use when
    /// the store already contains the full UTxO set (e.g., after loading from snapshot).
    ///
    /// The store is marked paired only when both it and this set are empty
    /// (they then hold the same, empty, set). Otherwise its contents are
    /// whatever was last written to it. See [`Self::store_is_paired`].
    pub fn attach_store(&mut self, store: UtxoStore) {
        self.store_paired = !store.holds_entries() && self.utxos.is_empty();
        self.store = Some(store);
        self.absent = false;
        // Clear in-memory data to free RAM
        self.utxos = Entries::default();
    }

    /// Detach and return the LSM-backed store, reverting to in-memory mode.
    pub fn detach_store(&mut self) -> Option<UtxoStore> {
        self.store_paired = false;
        self.drained_at_attach = false;
        self.store.take()
    }

    /// Whether this set provably holds the UTxO set at the ledger tip.
    ///
    /// The in-memory set always does: it is saved and loaded with the ledger
    /// state. An attached on-disk store does only once something has shown
    /// it: a restore from a snapshot labelled with the ledger tip, or being
    /// filled from the ledger's own set while it was empty.
    /// Until then the store may be ahead of the ledger (a crash after
    /// blocks were applied past the last ledger snapshot), and a validating
    /// apply against it rejects honest blocks whose inputs it has already
    /// spent.
    pub fn store_is_paired(&self) -> bool {
        self.store.is_none() || self.store_paired
    }

    /// Record whether the attached store holds the UTxO set at the ledger
    /// tip. See [`Self::store_is_paired`].
    pub fn set_store_paired(&mut self, paired: bool) {
        self.store_paired = paired;
        if !paired {
            self.drained_at_attach = false;
        }
    }

    /// Record that the attached store was just filled from this set's inline
    /// UTxOs while it was empty, so it holds exactly the set at the ledger tip.
    pub fn set_drained_at_attach(&mut self, drained: bool) {
        self.drained_at_attach = drained;
    }

    /// Whether the attached store was filled from the inline set at attach.
    /// Reading it consumes it: it describes the store only until the first
    /// restore decision.
    pub fn take_drained_at_attach(&mut self) -> bool {
        std::mem::take(&mut self.drained_at_attach)
    }

    /// Get a reference to the attached UtxoStore (if any).
    pub fn store(&self) -> Option<&UtxoStore> {
        self.store.as_ref()
    }

    /// Get a mutable reference to the attached UtxoStore (if any).
    pub fn store_mut(&mut self) -> Option<&mut UtxoStore> {
        self.store.as_mut()
    }

    /// Whether this UtxoSet is backed by an on-disk UtxoStore.
    pub fn has_store(&self) -> bool {
        self.store.is_some()
    }

    /// Enable or disable address index maintenance.
    /// When disabled, `insert()` and `remove()` skip address index updates.
    /// Call `rebuild_address_index()` after re-enabling.
    pub fn set_indexing_enabled(&mut self, enabled: bool) {
        self.indexing_enabled = enabled;
        if let Some(ref mut store) = self.store {
            store.set_indexing_enabled(enabled);
        }
    }

    /// Rebuild the address index from the UTxO map.
    /// Must be called after deserialization since the index is not serialized.
    pub fn rebuild_address_index(&mut self) {
        self.rebuild_address_index_with(|_, _| ());
    }

    /// [`Self::rebuild_address_index`], showing `visit` every entry on the way
    /// ([`UtxoStore::rebuild_address_index_with`]).
    pub fn rebuild_address_index_with<F>(&mut self, mut visit: F)
    where
        F: FnMut(&TransactionInput, &TransactionOutput),
    {
        if let Some(ref mut store) = self.store {
            store.rebuild_address_index_with(visit);
            return;
        }
        self.address_index.clear();
        for (input, output) in self.utxos.iter() {
            visit(input, output);
            self.address_index
                .entry(output.address.clone())
                .or_default()
                .push(input.clone());
        }
    }

    pub fn len(&self) -> usize {
        if let Some(ref store) = self.store {
            return store.len();
        }
        self.utxos.len()
    }

    pub fn is_empty(&self) -> bool {
        if let Some(ref store) = self.store {
            return store.is_empty();
        }
        self.utxos.is_empty()
    }

    /// Number of addresses in the secondary index
    pub fn address_index_size(&self) -> usize {
        if let Some(ref store) = self.store {
            return store.address_index_size();
        }
        self.address_index.len()
    }

    /// Look up a UTxO by input reference.
    /// Returns an owned value (cloned from HashMap or deserialized from LSM).
    pub fn lookup(&self, input: &TransactionInput) -> Option<TransactionOutput> {
        if let Some(view) = &self.view {
            return view.lookup(input);
        }
        self.assert_present();
        if let Some(ref store) = self.store {
            return store.lookup(input);
        }
        self.utxos.get(input).cloned()
    }

    /// The inputs the address index has for `address`, copied; no output is read. See
    /// [`UtxoStore::inputs_at_address`].
    pub fn inputs_at_address(&self, address: &Address) -> Vec<TransactionInput> {
        self.assert_present();
        if let Some(ref store) = self.store {
            return store.inputs_at_address(address);
        }
        self.address_index.get(address).cloned().unwrap_or_default()
    }

    /// List every `(input, output)` pair whose output address matches
    /// `addr`. Issue #672 — `QueryService.SearchUtxos` follow-up.
    ///
    /// Honours the secondary `address_index` when present (rebuilt via
    /// `rebuild_address_index()` after snapshot load). Returns an empty
    /// Vec when indexing was disabled at load time.
    pub fn outputs_for_address(
        &self,
        addr: &Address,
    ) -> Vec<(TransactionInput, TransactionOutput)> {
        self.assert_present();
        if let Some(ref store) = self.store {
            return store.outputs_for_address(addr);
        }
        let Some(inputs) = self.address_index.get(addr) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(inputs.len());
        for input in inputs {
            if let Some(output) = self.utxos.get(input).cloned() {
                out.push((input.clone(), output));
            }
        }
        out
    }

    /// List every `(input, output)` pair whose output address carries the
    /// supplied payment credential. Capped at `max_items`. Issue #672 —
    /// `QueryService.SearchUtxos` follow-up.
    ///
    /// Walks `address_index` keys filtering by `payment_credential()`.
    /// Cost is O(distinct addresses) — acceptable for ad-hoc RPC
    /// queries, not for hot paths. LSM store fallback returns empty
    /// (the address_index inside UtxoStore is keyed by Address and
    /// would need its own payment-credential secondary index for an
    /// efficient lookup; deferred).
    pub fn outputs_for_payment_credential(
        &self,
        cred: &dugite_primitives::credentials::Credential,
        max_items: usize,
    ) -> Vec<(TransactionInput, TransactionOutput)> {
        self.assert_present();
        if self.store.is_some() {
            // LSM-store path: no payment-credential secondary index
            // exists yet. Return empty rather than scanning the whole
            // store. Tracked as a follow-up alongside an asset index.
            return Vec::new();
        }
        let mut out: Vec<(TransactionInput, TransactionOutput)> = Vec::new();
        for (addr, inputs) in &self.address_index {
            if addr.payment_credential() != Some(cred) {
                continue;
            }
            for input in inputs {
                if out.len() >= max_items {
                    return out;
                }
                if let Some(output) = self.utxos.get(input).cloned() {
                    out.push((input.clone(), output));
                }
            }
        }
        out
    }

    /// Return every UTxO whose output value contains an asset matching
    /// `(policy, asset_name?)`. Capped at `max_items` results.
    ///
    /// Unindexed full scan — O(N) over the in-memory UTxO set. LSM
    /// store fallback returns empty (full scan would materialise
    /// multi-GB of data; would need an asset secondary index).
    pub fn outputs_for_asset(
        &self,
        policy: &dugite_primitives::hash::PolicyId,
        asset_name: Option<&[u8]>,
        max_items: usize,
    ) -> Vec<(TransactionInput, TransactionOutput)> {
        self.assert_present();
        if self.store.is_some() {
            return Vec::new();
        }
        let mut out: Vec<(TransactionInput, TransactionOutput)> = Vec::new();
        for (input, output) in self.utxos.iter() {
            if out.len() >= max_items {
                break;
            }
            if output_matches_asset(output, policy, asset_name) {
                out.push((input.clone(), output.clone()));
            }
        }
        out
    }

    /// Insert a new UTxO
    pub fn insert(&mut self, input: TransactionInput, output: TransactionOutput) {
        self.assert_present();
        if self.journal.is_some() {
            let prior = self.lookup(&input);
            if let Some(j) = self.journal.as_mut() {
                j.push((input.clone(), prior));
            }
        }
        if let Some(ref mut store) = self.store {
            store.insert(input, output);
            return;
        }
        if self.indexing_enabled {
            let entry = self
                .address_index
                .entry(output.address.clone())
                .or_default();
            // Guard against duplicate index entries when an existing TxIn is
            // re-inserted (e.g. replay/rollback-restore) — without this,
            // `utxos_at_address` would return the same UTxO more than once.
            if !entry.contains(&input) {
                entry.push(input.clone());
            }
        }
        self.utxos.insert(input, output);
    }

    /// Remove a UTxO (mark as spent)
    pub fn remove(&mut self, input: &TransactionInput) -> Option<TransactionOutput> {
        let removed = self.remove_unjournaled(input);
        if let (Some(j), Some(output)) = (self.journal.as_mut(), removed.as_ref()) {
            j.push((input.clone(), Some(output.clone())));
        }
        removed
    }

    fn remove_unjournaled(&mut self, input: &TransactionInput) -> Option<TransactionOutput> {
        self.assert_present();
        if let Some(ref mut store) = self.store {
            return store.remove(input);
        }
        if let Some(output) = self.utxos.remove(input) {
            if self.indexing_enabled {
                if let Some(inputs) = self.address_index.get_mut(&output.address) {
                    inputs.retain(|i| i != input);
                    if inputs.is_empty() {
                        self.address_index.remove(&output.address);
                    }
                }
            }
            Some(output)
        } else {
            None
        }
    }

    /// Check if a UTxO exists
    pub fn contains(&self, input: &TransactionInput) -> bool {
        if let Some(view) = &self.view {
            return view.contains(input);
        }
        self.assert_present();
        if let Some(ref store) = self.store {
            return store.contains(input);
        }
        self.utxos.get(input).is_some()
    }

    /// Apply a transaction: consume inputs, produce outputs
    pub fn apply_transaction(
        &mut self,
        tx_hash: &TransactionHash,
        inputs: &[TransactionInput],
        outputs: &[TransactionOutput],
    ) -> Result<(), UtxoError> {
        self.assert_present();
        if let Some(ref mut store) = self.store {
            return store.apply_transaction(tx_hash, inputs, outputs);
        }
        // Validate all inputs exist
        for input in inputs {
            if !self.contains(input) {
                return Err(UtxoError::InputNotFound(input.clone()));
            }
        }

        // Remove spent inputs
        for input in inputs {
            self.remove(input);
        }

        // Add new outputs
        for (idx, output) in outputs.iter().enumerate() {
            let new_input = TransactionInput {
                transaction_id: *tx_hash,
                index: idx as u32,
            };
            self.insert(new_input, output.clone());
        }

        Ok(())
    }

    /// Rollback a transaction: restore inputs, remove outputs
    pub fn rollback_transaction(
        &mut self,
        tx_hash: &TransactionHash,
        inputs: &[(TransactionInput, TransactionOutput)],
        output_count: usize,
    ) {
        if let Some(ref mut store) = self.store {
            store.rollback_transaction(tx_hash, inputs, output_count);
            return;
        }
        // Remove outputs that were added
        for idx in 0..output_count {
            let input = TransactionInput {
                transaction_id: *tx_hash,
                index: idx as u32,
            };
            self.remove(&input);
        }

        // Restore spent inputs
        for (input, output) in inputs {
            self.insert(input.clone(), output.clone());
        }
    }

    /// Calculate total ADA in the UTxO set
    pub fn total_lovelace(&self) -> Lovelace {
        self.assert_present();
        if let Some(ref store) = self.store {
            return store.total_lovelace();
        }
        self.utxos.iter().fold(Lovelace(0), |acc, (_, output)| {
            Lovelace(acc.0.saturating_add(output.value.coin.0))
        })
    }

    /// Get all UTxOs at a specific address.
    /// Returns owned tuples (compatible with both in-memory and on-disk backends).
    pub fn utxos_at_address(
        &self,
        address: &Address,
    ) -> Vec<(TransactionInput, TransactionOutput)> {
        self.assert_present();
        if let Some(ref store) = self.store {
            return store.utxos_at_address(address);
        }
        match self.address_index.get(address) {
            Some(inputs) => inputs
                .iter()
                .filter_map(|input| {
                    self.utxos
                        .get(input)
                        .map(|output| (input.clone(), output.clone()))
                })
                .collect(),
            None => Vec::new(),
        }
    }

    /// Iterate over all UTxOs.
    /// Returns owned tuples (compatible with both in-memory and on-disk backends).
    /// For on-disk stores, this performs a full LSM scan — use sparingly.
    ///
    /// Prefer [`scan_all`] for hot paths: this helper materialises the whole
    /// set in a single `Vec`, which at preview scale (~3M UTxOs) is multiple
    /// GB and was implicated in the #403 post-replay OOM hang. Retained for
    /// test callers that want a concrete collection.
    ///
    /// [`scan_all`]: Self::scan_all
    pub fn iter(&self) -> Vec<(TransactionInput, TransactionOutput)> {
        let mut out = Vec::with_capacity(self.len());
        self.scan_all(|input, output| out.push((input.clone(), output.clone())));
        out
    }

    /// The set as it is now, to read while blocks are applied: `None` for the in-memory
    /// backend, which has nothing to share. See [`UtxoStore::read_view`].
    pub fn read_view(&self) -> Option<crate::utxo_store::UtxoReadView> {
        self.assert_present();
        self.store.as_ref().map(UtxoStore::read_view)
    }

    /// Stream every live UTxO entry into a callback without materialising
    /// the full set in memory.
    ///
    /// For the in-memory backend this is a direct `HashMap` walk; for the
    /// LSM-backed store it delegates to
    /// [`UtxoStore::scan_all`](crate::utxo_store::UtxoStore::scan_all),
    /// which splits the key space into 256 chunks so peak memory stays
    /// bounded regardless of UTxO set size (#403).
    ///
    /// A store entry that cannot be read or decoded is a panic, never a scan
    /// that lacks it: stake, reserves and answers are derived from this.
    pub fn scan_all<F>(&self, mut f: F)
    where
        F: FnMut(&TransactionInput, &TransactionOutput),
    {
        self.assert_present();
        if let Some(ref store) = self.store {
            store.scan_all(|input, output| f(&input, &output));
            return;
        }
        for (k, v) in self.utxos.iter() {
            f(k, v);
        }
    }
}

/// Predicate: does the output's value contain at least one asset
/// matching `(policy, asset_name?)`?
pub(crate) fn output_matches_asset(
    output: &TransactionOutput,
    policy: &dugite_primitives::hash::PolicyId,
    asset_name: Option<&[u8]>,
) -> bool {
    let Some(by_name) = output.value.multi_asset.get(policy) else {
        return false;
    };
    match asset_name {
        None => !by_name.is_empty(),
        Some(name) => by_name.keys().any(|k| k.0.as_slice() == name),
    }
}

impl Clone for UtxoSet {
    fn clone(&self) -> Self {
        UtxoSet {
            utxos: self.utxos.clone(),
            address_index: self.address_index.clone(),
            indexing_enabled: self.indexing_enabled,
            // UtxoStore is not cloneable — clone gets in-memory mode.
            // This is fine: LedgerState clones are only used in tests,
            // and production code shares via Arc<RwLock<LedgerState>>.
            store: None,
            journal: None,
            store_paired: false,
            drained_at_attach: false,
            absent: self.absent,
            view: self.view.clone(),
        }
    }
}

impl Default for UtxoSet {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UtxoError {
    #[error("Input not found in UTxO set: {0}")]
    InputNotFound(TransactionInput),
    #[error("Duplicate output: {0}")]
    DuplicateOutput(TransactionInput),
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::address::Address;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::transaction::OutputDatum;
    use dugite_primitives::value::Value;

    fn make_output(lovelace: u64) -> TransactionOutput {
        TransactionOutput {
            address: Address::Byron(dugite_primitives::address::ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value::lovelace(lovelace),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }
    }

    #[test]
    fn test_utxo_insert_lookup() {
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::ZERO,
            index: 0,
        };
        let output = make_output(5_000_000);
        utxo_set.insert(input.clone(), output.clone());

        assert_eq!(utxo_set.len(), 1);
        assert!(utxo_set.contains(&input));
        assert_eq!(utxo_set.lookup(&input).unwrap().value.coin.0, 5_000_000);
    }

    /// The set of a state that has none refuses every question about outputs and every change,
    /// and so does its clone. Attaching a store gives the state a set.
    #[test]
    fn a_state_without_a_utxo_set_does_not_answer_as_an_empty_one() {
        use std::panic::{catch_unwind, AssertUnwindSafe};
        let input = TransactionInput {
            transaction_id: Hash32::ZERO,
            index: 0,
        };
        let output = make_output(1);
        type Use<'a> = Box<dyn Fn(&mut UtxoSet) + 'a>;
        let uses: Vec<(&str, Use)> = vec![
            ("lookup", Box::new(|s| drop(s.lookup(&input)))),
            (
                "contains",
                Box::new(|s| {
                    let _ = s.contains(&input);
                }),
            ),
            ("scan_all", Box::new(|s| s.scan_all(|_, _| ()))),
            (
                "total_lovelace",
                Box::new(|s| {
                    let _ = s.total_lovelace();
                }),
            ),
            (
                "outputs_for_address",
                Box::new(|s| drop(s.outputs_for_address(&output.address))),
            ),
            (
                "utxos_at_address",
                Box::new(|s| drop(s.utxos_at_address(&output.address))),
            ),
            (
                "outputs_for_payment_credential",
                Box::new(|s| {
                    let key = dugite_primitives::credentials::Credential::VerificationKey(
                        dugite_primitives::hash::Hash28::ZERO,
                    );
                    drop(s.outputs_for_payment_credential(&key, 1))
                }),
            ),
            (
                "outputs_for_asset",
                Box::new(|s| {
                    let policy = dugite_primitives::hash::Hash28::ZERO;
                    drop(s.outputs_for_asset(&policy, None, 1))
                }),
            ),
            (
                "insert",
                Box::new(|s| s.insert(input.clone(), output.clone())),
            ),
            ("remove", Box::new(|s| drop(s.remove(&input)))),
            (
                "apply_transaction",
                Box::new(|s| drop(s.apply_transaction(&Hash32::ZERO, &[], &[]))),
            ),
        ];
        for (name, used) in &uses {
            for mut set in [UtxoSet::absent(), UtxoSet::absent().clone()] {
                let answered = catch_unwind(AssertUnwindSafe(|| used(&mut set))).is_ok();
                assert!(!answered, "{name} of an absent set");
            }
            used(&mut UtxoSet::new());
        }

        let mut set = UtxoSet::absent();
        set.attach_store(UtxoStore::new_temp().unwrap());
        assert!(!set.is_absent());
        assert!(set.lookup(&input).is_none());
    }

    #[test]
    fn test_utxo_remove() {
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::ZERO,
            index: 0,
        };
        utxo_set.insert(input.clone(), make_output(1_000_000));
        assert_eq!(utxo_set.len(), 1);

        let removed = utxo_set.remove(&input);
        assert!(removed.is_some());
        assert_eq!(utxo_set.len(), 0);
    }

    #[test]
    fn test_apply_transaction() {
        let mut utxo_set = UtxoSet::new();

        // Create initial UTxO
        let genesis_input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(genesis_input.clone(), make_output(10_000_000));

        // Apply a transaction spending the genesis UTxO
        let tx_hash = Hash32::from_bytes([2u8; 32]);
        let inputs = vec![genesis_input.clone()];
        let outputs = vec![make_output(7_000_000), make_output(3_000_000)];

        utxo_set
            .apply_transaction(&tx_hash, &inputs, &outputs)
            .unwrap();

        // Genesis UTxO should be spent
        assert!(!utxo_set.contains(&genesis_input));
        // New UTxOs should exist
        assert_eq!(utxo_set.len(), 2);

        let new_input_0 = TransactionInput {
            transaction_id: tx_hash,
            index: 0,
        };
        let new_input_1 = TransactionInput {
            transaction_id: tx_hash,
            index: 1,
        };
        assert_eq!(
            utxo_set.lookup(&new_input_0).unwrap().value.coin.0,
            7_000_000
        );
        assert_eq!(
            utxo_set.lookup(&new_input_1).unwrap().value.coin.0,
            3_000_000
        );
    }

    #[test]
    fn test_apply_transaction_missing_input() {
        let mut utxo_set = UtxoSet::new();
        let tx_hash = Hash32::from_bytes([2u8; 32]);
        let missing_input = TransactionInput {
            transaction_id: Hash32::from_bytes([99u8; 32]),
            index: 0,
        };

        let result = utxo_set.apply_transaction(&tx_hash, &[missing_input], &[]);
        assert!(result.is_err());
    }

    #[test]
    fn test_total_lovelace() {
        let mut utxo_set = UtxoSet::new();
        utxo_set.insert(
            TransactionInput {
                transaction_id: Hash32::from_bytes([1u8; 32]),
                index: 0,
            },
            make_output(5_000_000),
        );
        utxo_set.insert(
            TransactionInput {
                transaction_id: Hash32::from_bytes([2u8; 32]),
                index: 0,
            },
            make_output(3_000_000),
        );

        assert_eq!(utxo_set.total_lovelace(), Lovelace(8_000_000));
    }

    #[test]
    fn test_rollback_transaction() {
        let mut utxo_set = UtxoSet::new();

        let genesis_input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        let genesis_output = make_output(10_000_000);
        utxo_set.insert(genesis_input.clone(), genesis_output.clone());

        // Apply
        let tx_hash = Hash32::from_bytes([2u8; 32]);
        let outputs = vec![make_output(7_000_000), make_output(3_000_000)];
        utxo_set
            .apply_transaction(&tx_hash, std::slice::from_ref(&genesis_input), &outputs)
            .unwrap();

        // Rollback
        utxo_set.rollback_transaction(
            &tx_hash,
            &[(genesis_input.clone(), genesis_output.clone())],
            2,
        );

        // Original UTxO should be restored
        assert!(utxo_set.contains(&genesis_input));
        assert_eq!(utxo_set.len(), 1);
        assert_eq!(
            utxo_set.lookup(&genesis_input).unwrap().value.coin.0,
            10_000_000
        );
    }

    #[test]
    fn test_address_index() {
        let mut utxo_set = UtxoSet::new();

        let addr_a = Address::Byron(dugite_primitives::address::ByronAddress {
            payload: vec![1u8; 32],
        });
        let addr_b = Address::Byron(dugite_primitives::address::ByronAddress {
            payload: vec![2u8; 32],
        });

        let make_output_with_addr = |lovelace: u64, addr: &Address| TransactionOutput {
            address: addr.clone(),
            value: Value::lovelace(lovelace),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };

        // Insert UTxOs at different addresses
        let input_a1 = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        let input_a2 = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 1,
        };
        let input_b1 = TransactionInput {
            transaction_id: Hash32::from_bytes([2u8; 32]),
            index: 0,
        };

        utxo_set.insert(input_a1.clone(), make_output_with_addr(1_000_000, &addr_a));
        utxo_set.insert(input_a2.clone(), make_output_with_addr(2_000_000, &addr_a));
        utxo_set.insert(input_b1.clone(), make_output_with_addr(3_000_000, &addr_b));

        // Query by address
        let a_utxos = utxo_set.utxos_at_address(&addr_a);
        assert_eq!(a_utxos.len(), 2);
        let b_utxos = utxo_set.utxos_at_address(&addr_b);
        assert_eq!(b_utxos.len(), 1);

        // Remove one UTxO from addr_a
        utxo_set.remove(&input_a1);
        let a_utxos = utxo_set.utxos_at_address(&addr_a);
        assert_eq!(a_utxos.len(), 1);

        // Remove the last UTxO at addr_b — address entry should be cleaned up
        utxo_set.remove(&input_b1);
        let b_utxos = utxo_set.utxos_at_address(&addr_b);
        assert_eq!(b_utxos.len(), 0);
    }

    #[test]
    fn test_rebuild_address_index() {
        let mut utxo_set = UtxoSet::new();
        let addr = Address::Byron(dugite_primitives::address::ByronAddress {
            payload: vec![1u8; 32],
        });

        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input,
            TransactionOutput {
                address: addr.clone(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Clear the index to simulate deserialization
        utxo_set.address_index.clear();
        assert_eq!(utxo_set.utxos_at_address(&addr).len(), 0);

        // Rebuild
        utxo_set.rebuild_address_index();
        assert_eq!(utxo_set.utxos_at_address(&addr).len(), 1);
    }

    #[test]
    fn test_with_store_backend() {
        let store = UtxoStore::new_temp().unwrap();
        let mut utxo_set = UtxoSet::new();
        utxo_set.attach_store(store);

        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        let output = make_output(5_000_000);
        utxo_set.insert(input.clone(), output);

        assert_eq!(utxo_set.len(), 1);
        assert!(utxo_set.contains(&input));
        assert_eq!(utxo_set.lookup(&input).unwrap().value.coin.0, 5_000_000);
        assert!(utxo_set.has_store());

        utxo_set.remove(&input);
        assert_eq!(utxo_set.len(), 0);
    }

    fn input(byte: u8) -> TransactionInput {
        TransactionInput {
            transaction_id: Hash32::from_bytes([byte; 32]),
            index: 0,
        }
    }

    /// Spend, create, create-then-spend, and a no-op remove inside one
    /// journal; `rollback_journal` must restore exactly the prior set, and
    /// `commit_journal` must keep every change. Run on both backends: the LSM
    /// store is what a node runs with.
    fn journal_round_trip(mut set: UtxoSet) {
        set.insert(input(1), make_output(1));
        set.insert(input(2), make_output(2));
        let mut before = set.iter();
        before.sort_by(|a, b| a.0.cmp(&b.0));

        set.begin_journal();
        set.remove(&input(1));
        set.insert(input(3), make_output(3));
        set.insert(input(4), make_output(4));
        set.remove(&input(4));
        set.remove(&input(9));
        set.rollback_journal();
        assert!(!set.journal_is_open());
        let mut after = set.iter();
        after.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(after, before, "rollback must restore the exact prior set");
        assert_eq!(set.len(), 2);

        set.begin_journal();
        set.remove(&input(1));
        set.insert(input(3), make_output(3));
        set.commit_journal();
        assert!(!set.contains(&input(1)));
        assert_eq!(set.lookup(&input(3)).unwrap().value.coin.0, 3);
        // A rollback with no open journal is a no-op.
        set.rollback_journal();
        assert!(set.contains(&input(3)));
    }

    /// A copy to look outputs up in stays as it was, with a set in memory, shared or not, and with
    /// a store. The saved form of a shared set is that of any other.
    #[test]
    fn a_copy_of_the_set_stays_as_it_was() {
        let made = |i: u32| {
            let input = TransactionInput {
                transaction_id: Hash32::from_bytes([7; 32]),
                index: i,
            };
            (input, make_output(1_000_000 + u64::from(i)))
        };
        let outputs: Vec<_> = (0..100).map(made).collect();
        let dir = tempfile::tempdir().unwrap();
        for (share, store) in [(false, false), (true, false), (true, true)] {
            let mut set = UtxoSet::new();
            if store {
                set.attach_store(UtxoStore::open(dir.path().join("utxo")).unwrap());
            }
            for (input, output) in &outputs[1..] {
                set.insert(input.clone(), output.clone());
            }
            if share {
                set.share();
            }
            let copy = set.as_it_is();
            let again = copy.as_it_is();
            let (new, output) = outputs[0].clone();
            set.insert(new.clone(), output);
            for (input, _) in &outputs[1..50] {
                assert!(set.remove(input).is_some());
            }
            assert_eq!(set.len(), 51);
            for copy in [copy, again] {
                assert!(!copy.contains(&new));
                for (input, output) in &outputs[1..] {
                    assert_eq!(copy.lookup(input).as_ref(), Some(output));
                }
            }
            if !store {
                let saved = bincode::serialize(&set).unwrap();
                let read: UtxoSet = bincode::deserialize(&saved).unwrap();
                let sorted = |set: &UtxoSet| {
                    let mut all = set.iter();
                    all.sort_by(|a, b| a.0.cmp(&b.0));
                    all
                };
                assert_eq!(sorted(&read), sorted(&set));
            }
        }
    }

    #[test]
    fn test_journal_round_trip_in_memory() {
        journal_round_trip(UtxoSet::new());
    }

    /// An insert over a live entry journals the entry's old value, so the
    /// rollback puts it back. (No block apply overwrites a live entry; this
    /// pins the journal's semantics, in memory only because `UtxoStore`
    /// counts an overwriting insert as a new entry.)
    #[test]
    fn test_journal_rolls_back_an_overwrite() {
        let mut set = UtxoSet::new();
        set.insert(input(2), make_output(2));
        set.begin_journal();
        set.insert(input(2), make_output(20));
        set.rollback_journal();
        assert_eq!(set.lookup(&input(2)).unwrap().value.coin.0, 2);
        assert_eq!(set.len(), 1);
    }

    #[test]
    fn test_journal_round_trip_lsm_store() {
        let mut set = UtxoSet::new();
        set.attach_store(crate::utxo_store::UtxoStore::new_temp().unwrap());
        journal_round_trip(set);
    }
}
