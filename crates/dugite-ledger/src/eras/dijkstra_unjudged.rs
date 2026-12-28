//! What a Dijkstra transaction can do that dugite has no rule for yet.
//!
//! cardano-node judges it. dugite refuses it, in a block and in the mempool, until the rule of
//! cardano-ledger 12.0.1 is here.

use dugite_primitives::era::Era;
use dugite_primitives::transaction::Transaction;

use crate::utxo::UtxoLookup;

/// Whether `tx` runs a PlutusV4 script, one of its witnesses or one on an output it can use. Such
/// a script has its place in every rule of phase 1, but dugite does not evaluate one.
///
/// Asked where scripts are judged. A block that is applied without that (one that cardano-node
/// accepted) needs no answer: what a script returns does not change the ledger state.
pub fn runs_unjudged_script(tx: &Transaction, utxo: &dyn UtxoLookup) -> Option<&'static str> {
    if tx.era != Era::Dijkstra {
        return None;
    }
    crate::validation::dijkstra::runs_a_v4_script(tx, utxo).then_some("a PlutusV4 script")
}
