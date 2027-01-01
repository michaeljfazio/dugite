//! A ledger state and the UTxO that belongs to it, as one value.
//!
//! The forger judges transactions against the ledger state of the block it builds on: Haskell
//! takes a forker at `bcPrevPoint` and reads both the state and the tables from it
//! (ouroboros-consensus 5.5.0.0 `NodeKernel/Forge.hs` L81-115, L462-476). Usually that is the live
//! ledger. In a slot battle it is the state BEFORE the newest block, and the live UTxO is the one
//! AFTER it. Before a block that certifies an endorser block it is the live ledger with the
//! transactions of that one applied. [`LedgerView`] is the only thing the forger's selection takes,
//! and it cannot be built from a state and a UTxO that do not belong together.

use super::LedgerState;
use crate::ledger_seq::LedgerSeq;
use crate::state::BlockValidationMode;
use crate::utxo::{UtxoLookup, UtxoSet};
use dugite_primitives::block::Point;
use dugite_primitives::leios::EndorserBlock;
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

/// The ledger state after the endorser block that the last block announces, which the next block
/// certifies, and what that changes in the UTxO.
pub struct EndorsedState {
    /// It has no UTxO set of its own, as that of [`ParentState`].
    state: LedgerState,
    /// `Some`: a transaction made this output. `None`: one spent it.
    changed: HashMap<TransactionInput, Option<TransactionOutput>>,
}

impl EndorsedState {
    /// `applyEndorserBlock` on the state that `ledger` is a copy of
    /// ([`LedgerState::clone_for_mempool`]), and nothing is validated. `ledger` does not change.
    pub fn of(ledger: &LedgerState, endorser_block: &EndorserBlock) -> Result<Self, String> {
        let mut state = ledger.clone_for_mempool();
        state.keep_outputs_named_by(endorser_block);
        let diff = state.apply_endorser_block(endorser_block, BlockValidationMode::ApplyOnly)?;
        state.utxo.utxo_set = UtxoSet::absent();
        // What one transaction made and another one spent is in both lists.
        let made = diff
            .inserts
            .into_iter()
            .map(|(i, output)| (i, Some(output)));
        let mut changed: HashMap<_, _> = made.collect();
        changed.extend(diff.deletes.into_iter().map(|(input, _)| (input, None)));
        Ok(EndorsedState { state, changed })
    }
}

/// A ledger state with its own UTxO, read through [`UtxoLookup`].
pub struct LedgerView<'a> {
    state: &'a LedgerState,
    live: &'a UtxoSet,
    /// What is different from `live`.
    changed: Option<&'a HashMap<TransactionInput, Option<TransactionOutput>>>,
    is_parent: bool,
}

impl<'a> LedgerView<'a> {
    /// `ledger` as it is.
    pub fn tip(ledger: &'a LedgerState) -> Self {
        LedgerView {
            state: ledger,
            live: &ledger.utxo.utxo_set,
            changed: None,
            is_parent: false,
        }
    }

    /// `ledger` after the endorser block of `endorsed`. `None` unless that was made from it.
    pub fn endorsed(ledger: &'a LedgerState, endorsed: &'a EndorsedState) -> Option<Self> {
        (ledger.tip.point == endorsed.state.tip.point).then_some(LedgerView {
            state: &endorsed.state,
            live: &ledger.utxo.utxo_set,
            changed: Some(&endorsed.changed),
            is_parent: false,
        })
    }

    /// `ledger` before its newest block. `None` unless `parent` undoes exactly that block.
    pub fn parent(ledger: &'a LedgerState, parent: &'a ParentState) -> Option<Self> {
        (ledger.tip.point == parent.newest).then_some(LedgerView {
            state: &parent.state,
            live: &ledger.utxo.utxo_set,
            changed: Some(&parent.undone),
            is_parent: true,
        })
    }

    /// Everything but the UTxO, which is this view's own [`UtxoLookup`].
    pub fn state(&self) -> &'a LedgerState {
        self.state
    }

    /// Whether this is the state before the newest block and not the live ledger.
    pub fn is_parent(&self) -> bool {
        self.is_parent
    }
}

impl UtxoLookup for LedgerView<'_> {
    fn lookup(&self, input: &TransactionInput) -> Option<TransactionOutput> {
        match self.changed.and_then(|changed| changed.get(input)) {
            Some(output) => output.clone(),
            None => UtxoSet::lookup(self.live, input),
        }
    }

    fn contains(&self, input: &TransactionInput) -> bool {
        match self.changed.and_then(|changed| changed.get(input)) {
            Some(output) => output.is_some(),
            None => UtxoSet::contains(self.live, input),
        }
    }
}
