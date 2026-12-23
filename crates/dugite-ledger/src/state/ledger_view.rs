//! A ledger state and the UTxO that belongs to it, as one value.
//!
//! The forger judges transactions against the ledger state of the block it builds on: Haskell
//! takes a forker at `bcPrevPoint` and reads both the state and the tables from it
//! (ouroboros-consensus 5.5.0.0 `NodeKernel/Forge.hs` L81-115, L462-476). Usually that is the live
//! ledger. In a slot battle it is the state BEFORE the newest block, and the live UTxO is the one
//! AFTER it. [`LedgerView`] is the only thing the forger's selection takes, and it cannot be built
//! from a state and a UTxO that do not belong together.

use super::LedgerState;
use crate::ledger_seq::LedgerSeq;
use crate::utxo::{UtxoLookup, UtxoSet};
use dugite_primitives::block::Point;
use dugite_primitives::transaction::{TransactionInput, TransactionOutput};
use std::collections::HashMap;

/// The ledger state before the newest block, and what undoing that block does to the UTxO.
pub struct ParentState {
    /// It has no UTxO set of its own ([`UtxoSet::absent`]): reading one through it panics.
    state: LedgerState,
    /// `Some`: the block spent this output. `None`: the block created it.
    undone: HashMap<TransactionInput, Option<TransactionOutput>>,
    /// The newest block, the one undone.
    newest: Point,
}

impl ParentState {
    /// `None` when `seq` cannot say: it holds no block to undo (right after it was anchored
    /// anew), or its blocks do not chain. Haskell's forger then traces `TraceNoLedgerState`.
    pub fn rebuild(seq: &LedgerSeq) -> Option<Self> {
        let state = seq.state_before_newest()?;
        let newest = seq.deltas().back()?;
        // The inverse of the block's own order (inserts, then deletes): an output created AND
        // spent inside the block is in both lists and was not there before it.
        let diff = &newest.utxo_diff;
        let mut undone: HashMap<_, _> = diff
            .deletes
            .iter()
            .map(|(input, output)| (input.clone(), Some(output.clone())))
            .collect();
        undone.extend(diff.inserts.iter().map(|(input, _)| (input.clone(), None)));
        Some(ParentState {
            state,
            undone,
            newest: Point::Specific(newest.slot, newest.hash),
        })
    }

    /// Everything but the UTxO, for the leader check. For the UTxO see [`LedgerView::parent`].
    pub fn state(&self) -> &LedgerState {
        &self.state
    }
}

/// A ledger state with its own UTxO, read through [`UtxoLookup`].
pub struct LedgerView<'a> {
    state: &'a LedgerState,
    live: &'a UtxoSet,
    undone: Option<&'a HashMap<TransactionInput, Option<TransactionOutput>>>,
}

impl<'a> LedgerView<'a> {
    /// `ledger` as it is.
    pub fn tip(ledger: &'a LedgerState) -> Self {
        LedgerView {
            state: ledger,
            live: &ledger.utxo.utxo_set,
            undone: None,
        }
    }

    /// `ledger` before its newest block. `None` unless `parent` undoes exactly that block.
    pub fn parent(ledger: &'a LedgerState, parent: &'a ParentState) -> Option<Self> {
        (ledger.tip.point == parent.newest).then_some(LedgerView {
            state: &parent.state,
            live: &ledger.utxo.utxo_set,
            undone: Some(&parent.undone),
        })
    }

    /// Everything but the UTxO, which is this view's own [`UtxoLookup`].
    pub fn state(&self) -> &'a LedgerState {
        self.state
    }

    /// Whether this is the state before the newest block and not the live ledger.
    pub fn is_parent(&self) -> bool {
        self.undone.is_some()
    }
}

impl UtxoLookup for LedgerView<'_> {
    fn lookup(&self, input: &TransactionInput) -> Option<TransactionOutput> {
        match self.undone.and_then(|undone| undone.get(input)) {
            Some(before) => before.clone(),
            None => UtxoSet::lookup(self.live, input),
        }
    }

    fn contains(&self, input: &TransactionInput) -> bool {
        match self.undone.and_then(|undone| undone.get(input)) {
            Some(before) => before.is_some(),
            None => UtxoSet::contains(self.live, input),
        }
    }
}
