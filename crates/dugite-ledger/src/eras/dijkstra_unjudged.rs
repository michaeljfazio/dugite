//! The forms of a Dijkstra transaction that dugite decodes and has no rule for yet.
//!
//! cardano-node judges each of them. dugite refuses them, in a block and in the mempool, until
//! the rule of cardano-ledger 12.0.1 is here: applying a transaction without it would leave a
//! ledger state that no other node has.
//!
//! Take a form off the list in the change that adds its rule.

use dugite_primitives::era::Era;
use dugite_primitives::transaction::{
    AuxiliaryData, ScriptRef, Transaction, TransactionOutput,
};

use crate::utxo::UtxoLookup;

/// The first form in `tx`, at any of its levels, that has no rule, in words for the refusal.
/// `None` for every transaction of an earlier era.
pub fn unjudged_form(tx: &Transaction) -> Option<&'static str> {
    if tx.era != Era::Dijkstra {
        return None;
    }
    let is_v4 =
        |output: &TransactionOutput| matches!(output.script_ref, Some(ScriptRef::PlutusV4(_)));
    let has_v4 = |aux: &AuxiliaryData| !aux.plutus_v4_scripts.is_empty();

    let subs = &tx.body.sub_transactions;
    let mut data = subs
        .iter()
        .filter_map(|sub| sub.auxiliary_data.as_ref())
        .chain(&tx.auxiliary_data);
    let mut outputs = tx
        .levels()
        .flat_map(|level| level.outputs)
        .chain(&tx.body.collateral_return);
    [
        (
            tx.levels()
                .any(|level| !level.witness_set.plutus_v4_scripts.is_empty())
                || data.any(has_v4)
                || outputs.any(is_v4),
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
    crate::validation::dijkstra::runs_a_v4_script(tx, utxo).then_some("a PlutusV4 script")
}
