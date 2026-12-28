//! The forms of a Dijkstra transaction that dugite decodes and has no rule for yet.
//!
//! cardano-node judges each of them. dugite refuses them, in a block and in the mempool, until
//! the rule of cardano-ledger 12.0.1 is here: applying a transaction without it would leave a
//! ledger state that no other node has. (`super::dijkstra` holds rules for some of them that
//! were written from drafts of the era; they stand until they are compared with 12.0.1.)
//!
//! Take a form off the list in the change that adds its rule.

use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::transaction::{ScriptRef, Transaction, TransactionOutput};

use crate::utxo::UtxoLookup;

/// The first form in `tx` that has no rule, in words for the refusal. `None` for every
/// transaction of an earlier era.
pub fn unjudged_form(tx: &Transaction) -> Option<&'static str> {
    if tx.era != Era::Dijkstra {
        return None;
    }
    #[cfg(any(test, feature = "test-fixtures"))]
    if drafts::allowed() {
        return None;
    }
    let body = &tx.body;
    let is_v4 =
        |output: &TransactionOutput| matches!(output.script_ref, Some(ScriptRef::PlutusV4(_)));
    [
        (!body.sub_transactions.is_empty(), "sub-transactions"),
        (
            !body.required_top_level_guards.is_empty(),
            "required top-level guards",
        ),
        (!body.direct_deposits.is_empty(), "direct deposits"),
        (
            !body.account_balance_intervals.is_empty()
                || !body.starting_account_balance_intervals.is_empty(),
            "account balance intervals",
        ),
        (
            body.guards
                .iter()
                .any(|guard| matches!(guard, Credential::Script(_))),
            "a script as a guard",
        ),
        (
            !tx.witness_set.plutus_v4_scripts.is_empty()
                || tx
                    .auxiliary_data
                    .as_ref()
                    .is_some_and(|aux| !aux.plutus_v4_scripts.is_empty())
                || body
                    .outputs
                    .iter()
                    .chain(&body.collateral_return)
                    .any(is_v4),
            "a PlutusV4 script",
        ),
    ]
    .into_iter()
    .find_map(|(present, form)| present.then_some(form))
}

/// Whether `tx` runs a PlutusV4 script it finds on an output of the UTxO. [`unjudged_form`] lets
/// dugite create none, but a ledger state it was started from can hold one.
///
/// Asked where scripts are judged. A block that is applied without that (one that cardano-node
/// accepted) needs no answer: what a script returns does not change the ledger state. For the
/// same reason it does no harm that such a block is decoded without its witnesses, among which
/// [`unjudged_form`] then finds no script.
pub fn runs_unjudged_script(tx: &Transaction, utxo: &dyn UtxoLookup) -> Option<&'static str> {
    if tx.era != Era::Dijkstra {
        return None;
    }
    #[cfg(any(test, feature = "test-fixtures"))]
    if drafts::allowed() {
        return None;
    }
    crate::validation::dijkstra::runs_a_v4_script(tx, utxo).then_some("a PlutusV4 script")
}

/// For the tests of the rules written from drafts, which production code does not reach.
#[cfg(any(test, feature = "test-fixtures"))]
pub mod drafts {
    use std::cell::Cell;

    thread_local!(static ALLOWED: Cell<bool> = const { Cell::new(false) });

    pub(super) fn allowed() -> bool {
        ALLOWED.with(Cell::get)
    }

    /// While this lives, the thread that made it judges every form with the rules there are.
    #[must_use]
    pub struct JudgeWithDrafts {
        before: bool,
    }

    impl JudgeWithDrafts {
        #[allow(clippy::new_without_default)]
        pub fn new() -> Self {
            Self {
                before: ALLOWED.with(|a| a.replace(true)),
            }
        }
    }

    impl Drop for JudgeWithDrafts {
        fn drop(&mut self) {
            ALLOWED.with(|a| a.set(self.before));
        }
    }
}
