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
//! The pool keeps that state here. Each tx is applied to it once, by whoever needs the state after
//! it. It is judged first, unless it was just admitted: its admission judged it in this very
//! state. One that is refused is left out, as it leaves the pool in the next sync. The state is
//! made anew, from the ledger and the whole pool, only if one of these has happened since:
//!
//! * a sync ([`PoolPass`]) has moved the pool to another ledger. It leaves the state it made;
//! * a tx left the pool outside of a sync. (The node has no such removal: those of a block it
//!   forged and refused leave in a sync of their own.)
//!
//! A submission changes neither, whatever becomes of it, so no number of submissions causes
//! the pool to be applied again.
//!
//! The pool also keeps the ledger that its last sync judged it on ([`Mempool::ledger`]), a copy.
//! A submitter is judged on that one, not on the node's, as in cardano-node (`isLedgerState`):
//! blocks are applied meanwhile and it neither waits for them nor holds them up. A sync that
//! finds the pool empty leaves none, so that a node that only follows the chain does not copy its
//! ledger for every block; the first submitter then brings one ([`Mempool::begins_on`]).
//!
//! Lock order: the ledger, then this. Nobody waits for anything else while he has it: the
//! caller's judgement of a pooled tx may not decode a script, which can wait for the permit of a
//! large decode (`dugite_uplc::big_decode`), whose holder may want this lock.

use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use dugite_ledger::state::block_sequence::{Base, SequenceState};
use dugite_ledger::state::{LedgerError, LedgerState};
use dugite_ledger::utxo::{UtxoLookup, UtxoSet};
use dugite_ledger::validation::ValidationContext;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::TransactionHash;
use dugite_primitives::time::EpochNo;
use dugite_primitives::transaction::{Transaction, TransactionInput, TransactionOutput};
use tracing::debug;

use crate::Mempool;

/// What the pool keeps for its submitters.
#[derive(Default)]
pub(crate) struct Kept {
    ledger: Option<Arc<LedgerState>>,
    /// There is no ledger because the last sync found the pool empty.
    was_empty: bool,
    state: Option<PooledState>,
}

pub(crate) struct PooledState {
    made_from: MadeFrom,
    /// The ticket of the last tx that was judged for it.
    through: u64,
    after: AfterTxs,
    /// A pooled tx was refused, so this is less than what the pool's own UTxO shows.
    lacks_one: bool,
    /// The tx that the last admission judged in this state. If it is the next one in the pool,
    /// its admission accepted it.
    admitting: Option<TransactionHash>,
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

/// What a sequence of txs leaves of the ledger.
struct AfterTxs {
    utxo: UtxoDelta,
    rest: SequenceState,
}

impl AfterTxs {
    fn none(base: Base<'_>) -> Self {
        AfterTxs {
            utxo: UtxoDelta::default(),
            rest: SequenceState::new(base.ledger),
        }
    }

    /// `reapplyTxs` for one tx of the pool: `judge` it in this state and add it, or leave the
    /// state as it is.
    fn reapply<E: From<LedgerError>>(
        &mut self,
        base: Base<'_>,
        tx: &Arc<Transaction>,
        judge: impl FnOnce(&KeptSoFarView<'_>, &ValidationContext) -> Result<(), E>,
    ) -> Result<(), E> {
        self.judge(base, tx, judge)?;
        self.apply(base, tx)?;
        Ok(())
    }

    /// `judge` a tx in this state.
    fn judge<E>(
        &mut self,
        base: Base<'_>,
        tx: &Transaction,
        judge: impl FnOnce(&KeptSoFarView<'_>, &ValidationContext) -> Result<(), E>,
    ) -> Result<(), E> {
        let view = self.utxo.view(&base.ledger.utxo.utxo_set);
        // The context goes before the state changes: they share what is copied otherwise.
        judge(&view, &self.rest.context(base.ledger, tx))
    }

    /// Add a tx that was judged in this state.
    fn apply(&mut self, base: Base<'_>, tx: &Arc<Transaction>) -> Result<(), LedgerError> {
        let view = self.utxo.view(&base.ledger.utxo.utxo_set);
        self.rest.accept(base, tx, &view)?;
        self.utxo.record(tx);
        Ok(())
    }
}

/// The UTxO that a sequence of txs has produced and consumed, on top of the ledger's.
#[derive(Default)]
pub struct UtxoDelta {
    /// Each output, by the tx that made it.
    produced: HashMap<TransactionInput, Arc<Transaction>>,
    consumed: HashSet<TransactionInput>,
}

impl UtxoDelta {
    /// Record the UTxO effect of `tx`, the next one.
    pub fn record(&mut self, tx: &Arc<Transaction>) {
        self.consumed.extend(tx.spent_inputs().cloned());
        self.produced
            .extend(tx.created_outputs().map(|(input, _)| (input, tx.clone())));
    }

    /// The ledger's UTxO with this on top.
    pub fn view<'a, U>(&'a self, on_chain: &'a U) -> KeptSoFarView<'a, U> {
        KeptSoFarView {
            on_chain,
            kept: self,
        }
    }
}

/// The UTxO a pooled tx is reapplied to in a sync of the whole pool: the ledger's, plus what
/// the txs judged and KEPT before it made, minus what they spent.
///
/// `reapplyTxs` threads the ledger state through the pool in its order (`revalidateTxsFor'`,
/// ouroboros-consensus 5.5.0.0 `Mempool/Impl/Common.hs` L485-496: every tx is reapplied to the
/// state the kept ones before it left). So a pooled tx does not see
///
/// * the output of a tx that comes AFTER it in the pool. A tx can stand before the tx it
///   depends on: its parent was in a block that a fork switch undid, and the parent was
///   submitted again before the sync at the end of the switch, so it is appended behind its
///   child. Haskell's sync drops the child (its input is not there yet) and keeps the parent;
/// * an output that a kept tx before it SPENT, which a later tx can no longer read as a
///   reference input or post as collateral. Admission refuses such a tx (the node's `AfterPoolView`),
///   so no submission puts one behind the spender; the state threading covers it all the same.
///
/// The node's `LivePoolView` shows both: it reads the pool's whole virtual UTxO, later txs included,
/// and nothing a pooled tx spent is taken out of it. It is right for the judgement of ONE tx
/// against the pool as it stands; a pass over the pool uses this.
///
/// What a kept tx makes and spends is what the pool records for it ([`UtxoDelta::record`]:
/// a phase-2-invalid tx spends its collateral and makes only its collateral return). The
/// pool itself is not read: it may change meanwhile.
pub struct KeptSoFarView<'a, U = UtxoSet> {
    on_chain: &'a U,
    kept: &'a UtxoDelta,
}

impl<U: UtxoLookup> UtxoLookup for KeptSoFarView<'_, U> {
    fn lookup(&self, input: &TransactionInput) -> Option<TransactionOutput> {
        // Defence, not a case the pool can be in today: a pooled tx that needs an input which
        // a tx before it spent. The pool has one insert (`Mempool::add_tx_inner`), which
        // refuses such a tx (`InputConflict`) and only appends; nothing puts the txs of
        // undone blocks back, no pool is restored from disk, and the sync after a chain
        // switch only removes. So no test can build that pool through the public insert; the
        // view itself is tested (`the_view_of_a_pass_hides_what_a_kept_tx_spent`). The
        // check stays because it is what `reapplyTxs` does by construction (each tx sees the
        // state the kept ones left), and it is what would keep such a tx out of a forged block
        // if an insert without the check were ever added.
        if self.kept.consumed.contains(input) {
            return None;
        }
        self.on_chain.lookup(input).or_else(|| {
            let mut outputs = self.kept.produced.get(input)?.created_outputs();
            let (_, output) = outputs.find(|(made, _)| made == input)?;
            Some(output.clone())
        })
    }

    /// Asks for the key only, as the node's `LivePoolView` does.
    fn contains(&self, input: &TransactionInput) -> bool {
        !self.kept.consumed.contains(input)
            && (self.on_chain.contains(input) || self.kept.produced.contains_key(input))
    }
}

impl Mempool {
    /// The context to judge a submitted tx in: the ledger's of `base` as the pooled txs leave it,
    /// applied in the pool's order. For `tx` only (see [`SequenceState::context`]).
    ///
    /// `judge` gives the verdict on a pooled tx in the state that the ones before it leave. One
    /// it refuses changes nothing. That happens when the ledger has moved and the pool has not
    /// been synced with it yet, or when a tx was removed. It is called under a lock: it must not
    /// decode a script.
    ///
    /// `admitting`: the caller alone may add to the pool, will judge `tx` in this context and the
    /// pool's UTxO, and adds it only if it is valid. Then `tx` is not judged again.
    ///
    /// `None`: `base` is not of the pool's ledger ([`Self::ledger`]) any more. That happens only
    /// to a caller that does not hold the pool's state. It begins again.
    pub fn context_after_pool<E: From<LedgerError> + Display>(
        &self,
        base: Base<'_>,
        tx: &Transaction,
        admitting: bool,
        judge: impl Fn(&Transaction, &KeptSoFarView<'_>, &ValidationContext) -> Result<(), E>,
    ) -> Option<ValidationContext> {
        let mut kept = self.pooled_state.lock();
        if let Some(ours) = &kept.ledger {
            if !std::ptr::eq(&**ours, base.ledger) {
                return None;
            }
        }
        let made_from = MadeFrom::now(self, base);
        let usable = kept.state.take();
        let usable = usable.filter(|state| state.made_from == made_from);
        let mut state = usable.unwrap_or_else(|| PooledState {
            made_from,
            through: 0,
            after: AfterTxs::none(base),
            lacks_one: false,
            admitting: None,
        });
        for (ticket, pooled) in self.added_since(state.through) {
            #[cfg(any(test, feature = "test-support"))]
            self.applied_to_pooled_state.fetch_add(1, Ordering::Relaxed);
            let admitted = state.admitting.take() == Some(pooled.hash) && !state.lacks_one;
            let applied = if admitted {
                state.after.apply(base, &pooled).map_err(E::from)
            } else {
                #[cfg(any(test, feature = "test-support"))]
                self.judged_for_pooled_state.fetch_add(1, Ordering::Relaxed);
                let judge = |view: &KeptSoFarView<'_>, ctx: &_| judge(&pooled, view, ctx);
                state.after.reapply(base, &pooled, judge)
            };
            if let Err(error) = applied {
                debug!(tx_hash = %pooled.hash, %error, "Mempool: a pooled tx no longer applies");
                state.lacks_one = true;
            }
            state.through = ticket;
        }
        if admitting {
            state.admitting = Some(tx.hash);
        }
        let context = state.after.rest.context(base.ledger, tx);
        kept.state = Some(state);
        Some(context)
    }

    /// The state kept for submitters.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn inspect_pooled_state<T>(&self, f: impl FnOnce(&SequenceState, &UtxoDelta) -> T) -> T {
        let kept = self.pooled_state.lock();
        let after = &kept.state.as_ref().expect("a state is kept").after;
        f(&after.rest, &after.utxo)
    }

    /// Give up the state that the pooled txs leave.
    pub fn forget_pooled_state(&self) {
        self.pooled_state.lock().state = None;
    }

    /// The ledger that the last sync judged the pool on, for the judgement of a submitted tx.
    /// `None` before the first sync, and after one that found the pool empty.
    pub fn ledger(&self) -> Option<Arc<LedgerState>> {
        self.pooled_state.lock().ledger.clone()
    }

    /// Whether [`Self::begins_on`] is to be called before a tx is added.
    pub fn needs_a_ledger(&self) -> bool {
        self.pooled_state.lock().was_empty
    }

    /// The pool was empty at the last sync and has `ledger` from now on. For an admission, which
    /// holds the pool's state, or for the start of a fork switch, under the guard of the ledger that
    /// this is a copy of.
    pub fn begins_on(&self, ledger: Arc<LedgerState>) {
        *self.pooled_state.lock() = Kept {
            ledger: Some(ledger),
            ..Kept::default()
        };
    }

    /// A sync found the pool empty. Inside a [`crate::SyncWindow`].
    pub fn synced_empty(&self) {
        *self.pooled_state.lock() = Kept {
            was_empty: true,
            ..Kept::default()
        };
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

    /// How many of those were judged for it.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn judged_for_pooled_state(&self) -> u64 {
        self.judged_for_pooled_state.load(Ordering::Relaxed)
    }
}

/// A pass over the whole pool, in its order, against a new ledger state: each tx is judged in what
/// the txs kept before it leave. Submitters may add to the pool meanwhile ([`Self::added`]); only
/// [`Self::finish`] is for a [`crate::SyncWindow`].
pub struct PoolPass<'a> {
    pool: &'a Mempool,
    base: Base<'a>,
    /// The pool's counter when the pass began.
    removals: u64,
    /// The ticket of the last tx that [`Self::added`] gave.
    through: u64,
    after: AfterTxs,
}

impl<'a> PoolPass<'a> {
    pub fn new(pool: &'a Mempool, base: Base<'a>) -> Self {
        PoolPass {
            pool,
            base,
            removals: pool.removals.load(Ordering::SeqCst),
            through: 0,
            after: AfterTxs::none(base),
        }
    }

    /// The pooled txs that this has not given yet: at first the whole pool.
    pub fn added(&mut self) -> Vec<Arc<Transaction>> {
        let added = self.pool.added_since(self.through);
        if let Some((ticket, _)) = added.last() {
            self.through = *ticket;
        }
        added.into_iter().map(|(_, tx)| tx).collect()
    }

    /// Whether no tx has left the pool since the pass began. If one has, the pass is of no use.
    pub fn is_of_this_pool(&self) -> bool {
        self.pool.removals.load(Ordering::SeqCst) == self.removals
    }

    /// `judge` `tx`, the next of the pool, and add it to the state if it stays. On an error, which
    /// may be one of the era rules that apply it, it goes.
    pub fn reapply<E: From<LedgerError>>(
        &mut self,
        tx: &Arc<Transaction>,
        judge: impl FnOnce(&KeptSoFarView<'_>, &ValidationContext) -> Result<(), E>,
    ) -> Result<(), E> {
        self.after.reapply(self.base, tx, judge)
    }

    /// The first half of [`Self::reapply`]: `tx` can still change before [`Self::apply`].
    pub fn judge<E>(
        &mut self,
        tx: &Transaction,
        judge: impl FnOnce(&KeptSoFarView<'_>, &ValidationContext) -> Result<(), E>,
    ) -> Result<(), E> {
        self.after.judge(self.base, tx, judge)
    }

    /// The second half of [`Self::reapply`].
    pub fn apply(&mut self, tx: &Arc<Transaction>) -> Result<(), LedgerError> {
        self.after.apply(self.base, tx)
    }

    /// The pass is over and removed `removed` txs: submitters are judged in the state it leaves,
    /// and on `ledger`, a copy that it was made on. `None` in tests that sync with a ledger at
    /// hand.
    pub fn finish(self, removed: usize, ledger: Option<Arc<LedgerState>>) {
        let made_from = MadeFrom::now(self.pool, self.base);
        let whole = made_from.removals == self.removals + removed as u64;
        let state = whole.then_some(PooledState {
            made_from,
            through: self.through,
            after: self.after,
            // Every tx it refused has left the pool.
            lacks_one: false,
            admitting: None,
        });
        *self.pool.pooled_state.lock() = Kept {
            ledger,
            state,
            was_empty: false,
        };
    }
}
