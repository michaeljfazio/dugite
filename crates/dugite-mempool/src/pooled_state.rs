//! What the pooled txs leave of the ledger besides its UTxO: accounts, deposits, pools, DReps, the
//! committee and the proposals.
//!
//! cardano-node applies every tx it admits to the state it judges the next one in
//! (`validateNewTransaction`, ouroboros-consensus `Mempool/Impl/Common.hs`: `isLedgerState =
//! prependMempoolDiffs isLedgerState st'`), and a sync applies the whole pool in its order to the
//! new ledger state (`revalidateTxsFor'` there, `reapplyTxs`). So the second of two withdrawals of
//! one account's balance is refused at admission, and a delegation of an account that a pooled tx
//! registers is accepted.
//!
//! The pool keeps that state here. Each tx is applied to it once, by whoever needs the state
//! after it. It is made anew, from the ledger and the whole pool, only if one of these has
//! happened since:
//!
//! * the ledger has another tip: a block was applied or undone. A sync ([`PoolPass`]) leaves the
//!   state it made for the submitters. A submitter that comes between the two makes one, once;
//! * a tx left the pool outside of a sync. Only the node removes one there: those of a block it
//!   forged and refused.
//!
//! A submission changes neither, whatever becomes of it, so no number of submissions causes
//! the pool to be applied again.
//!
//! The state shares its persistent maps with the ledger it was made from. Whoever changes the
//! ledger gives it up first ([`Mempool::forget_pooled_state`]), or every changed map would be
//! copied for its sake.
//!
//! Lock order: the ledger, then this. Everyone who takes this lock has the ledger's guard, so a
//! writer of the ledger never waits for it.

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use dugite_ledger::state::block_sequence::{Base, SequenceState};
use dugite_ledger::state::LedgerError;
use dugite_ledger::utxo::UtxoLookup;
use dugite_ledger::validation::ValidationContext;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::TransactionHash;
use dugite_primitives::time::EpochNo;
use dugite_primitives::transaction::{Transaction, TransactionInput, TransactionOutput};
use tracing::debug;

use crate::{spent_inputs, Mempool};

pub(crate) struct PooledState {
    made_from: MadeFrom,
    /// The ticket of the last tx that is in it.
    through: u64,
    state: SequenceState,
    /// Pooled txs up to there that are not in it: they no longer apply.
    left_out: HashSet<TransactionHash>,
}

#[derive(PartialEq, Eq)]
struct MadeFrom {
    tip: Point,
    epoch: EpochNo,
    era: Era,
    /// How many txs had left the pool.
    removals: u64,
}

impl MadeFrom {
    fn now(pool: &Mempool, base: Base<'_>) -> Self {
        MadeFrom {
            tip: base.ledger.tip.point.clone(),
            epoch: base.ledger.epoch,
            era: base.era,
            removals: pool.removals.load(Ordering::SeqCst),
        }
    }
}

/// The outputs on chain and those of the pooled txs, spent or not: a pooled tx finds its own
/// inputs here.
struct AnyOutput<'a, V: ?Sized> {
    on_chain: &'a V,
    pool: &'a Mempool,
}

impl<V: UtxoLookup + ?Sized> UtxoLookup for AnyOutput<'_, V> {
    fn lookup(&self, input: &TransactionInput) -> Option<TransactionOutput> {
        let on_chain = self.on_chain.lookup(input);
        on_chain.or_else(|| self.pool.lookup_virtual_utxo(input))
    }
}

impl Mempool {
    /// The context to judge a submitted tx in: the ledger's of `base` as every pooled tx leaves
    /// it, applied in the pool's order. For `tx` only (see [`SequenceState::context`]).
    ///
    /// A pooled tx that no longer applies, because the ledger has moved and the pool has not been
    /// synced with it yet, changes nothing. The sync removes it.
    pub fn context_after_pool(
        &self,
        base: Base<'_>,
        on_chain: &(impl UtxoLookup + ?Sized),
        tx: &Transaction,
    ) -> ValidationContext {
        let mut kept = self.pooled_state.lock();
        let made_from = MadeFrom::now(self, base);
        let usable = kept.take().filter(|state| state.made_from == made_from);
        let mut state = usable.unwrap_or_else(|| PooledState {
            made_from,
            through: 0,
            state: SequenceState::new(base.ledger),
            left_out: HashSet::new(),
        });
        let utxo = AnyOutput {
            on_chain,
            pool: self,
        };
        for (ticket, pooled) in self.added_since(state.through) {
            #[cfg(any(test, feature = "test-support"))]
            self.applied_to_pooled_state.fetch_add(1, Ordering::Relaxed);
            // A tx of the block just applied, or one that lost its input to it. The pooled child
            // of such a tx finds its input among the pool's outputs.
            let input_gone = spent_inputs(&pooled).iter().any(|input| {
                !on_chain.contains(input)
                    && (state.left_out.contains(&input.transaction_id)
                        || !self.virtual_utxo.contains_key(input))
            });
            let applied = !input_gone
                && match state.state.accept(base, &pooled, &utxo) {
                    Ok(()) => true,
                    Err(error) => {
                        debug!(tx_hash = %pooled.hash, %error, "Mempool: a pooled tx no longer applies");
                        false
                    }
                };
            if !applied {
                state.left_out.insert(pooled.hash);
            }
            state.through = ticket;
        }
        let context = state.state.context(base.ledger, tx);
        *kept = Some(state);
        context
    }

    /// Give up the state that the pooled txs leave. For the holder of the ledger's write guard,
    /// before it changes the ledger.
    pub fn forget_pooled_state(&self) {
        *self.pooled_state.lock() = None;
    }

    /// The pooled txs with a later ticket than `through`, in the pool's order. It reads those and
    /// the one before them, not the pool.
    fn added_since(&self, through: u64) -> Vec<(u64, Arc<Transaction>)> {
        if self.last_ticket.load(Ordering::SeqCst) == through {
            return Vec::new();
        }
        let order = self.order.read();
        let mut added = Vec::new();
        // An entry whose tx has left is not in `txs`.
        for hash in order.iter().rev() {
            let Some(entry) = self.txs.get(hash) else {
                continue;
            };
            if entry.ticket <= through {
                break;
            }
            added.push((entry.ticket, entry.tx.clone()));
        }
        added.reverse();
        added
    }

    /// How often a pooled tx has been applied for [`Self::context_after_pool`].
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn applied_to_pooled_state(&self) -> u64 {
        self.applied_to_pooled_state.load(Ordering::Relaxed)
    }
}

/// A pass over the whole pool, in its order, against a new ledger state: each tx is judged in what
/// the txs kept before it leave. Take it inside a [`crate::SyncWindow`].
pub struct PoolPass<'a> {
    pool: &'a Mempool,
    base: Base<'a>,
    /// The pool's counters when the pass began.
    removals: u64,
    last_ticket: u64,
    state: SequenceState,
}

impl<'a> PoolPass<'a> {
    pub fn new(pool: &'a Mempool, base: Base<'a>) -> Self {
        // What the pool has kept shares its maps with the state this pass changes.
        pool.forget_pooled_state();
        PoolPass {
            pool,
            base,
            removals: pool.removals.load(Ordering::SeqCst),
            last_ticket: pool.last_ticket.load(Ordering::SeqCst),
            state: SequenceState::new(base.ledger),
        }
    }

    /// The context to judge `tx` in, the next of the pool. Drop it before [`Self::keep`].
    pub fn context(&mut self, tx: &Transaction) -> ValidationContext {
        self.state.context(self.base.ledger, tx)
    }

    /// `tx` was judged and stays. On an error the era rules do not apply it: then it goes.
    pub fn keep(&mut self, tx: &Transaction, utxo: &impl UtxoLookup) -> Result<(), LedgerError> {
        self.state.accept(self.base, tx, utxo)
    }

    /// The pass is over and removed `removed` txs: submitters are judged in the state it leaves.
    pub fn finish(self, removed: usize) {
        let made_from = MadeFrom::now(self.pool, self.base);
        let last_ticket = self.pool.last_ticket.load(Ordering::SeqCst);
        // Nobody else changes the pool in a sync window. Without one, this state may hold a tx
        // that has left, or lack one that was added.
        if made_from.removals != self.removals + removed as u64 || last_ticket != self.last_ticket {
            return;
        }
        *self.pool.pooled_state.lock() = Some(PooledState {
            made_from,
            through: last_ticket,
            state: self.state,
            left_out: HashSet::new(),
        });
    }
}
