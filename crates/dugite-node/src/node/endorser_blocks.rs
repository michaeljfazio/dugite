//! What the ledger and chain selection need from the store of endorser blocks.

use std::sync::Arc;

use dugite_ledger::eras::endorser_block::EndorserBlockSource;
use dugite_ledger::ledger_seq::LedgerDelta;
use dugite_primitives::block::Block;
use dugite_primitives::hash::TransactionHash;
use dugite_primitives::leios::{EndorserBlock, LeiosPoint};
use dugite_storage::{EndorserBlocks, LeiosDb};
use tracing::info;

use super::Node;

/// The store, as the ledger reads it.
#[derive(Debug)]
pub(crate) struct Stored(pub(crate) Arc<LeiosDb>);

impl EndorserBlockSource for Stored {
    fn endorser_block(&self, point: LeiosPoint) -> Result<Option<EndorserBlock>, String> {
        let closure = self.0.closure(point).map_err(|e| e.to_string())?;
        let decoded = closure.map(|closure| {
            dugite_serialization::leios::decode_endorsed(&closure.body, closure.transactions())
        });
        decoded.transpose().map_err(|e| e.to_string())
    }
}

/// The transactions that `block` puts on the chain: its own and, if it certifies an endorser
/// block, those of that one. `delta` is what the ledger made of the block.
///
/// One of an endorser block without outputs in the UTxO set is left out. No pooled transaction can
/// depend on it.
pub(super) fn confirmed_by(block: &Block, delta: &LedgerDelta) -> Vec<TransactionHash> {
    let mut confirmed = Vec::from_iter(block.transactions.iter().map(|tx| tx.hash));
    let certs = block.dijkstra.as_ref();
    if certs.is_some_and(|certs| certs.leios.is_some()) {
        let outputs = delta.utxo_diff.inserts.iter();
        confirmed.extend(outputs.map(|(output, _)| output.transaction_id));
        confirmed.sort_unstable();
        confirmed.dedup();
    }
    confirmed
}

impl Node {
    /// Give chain selection the blocks whose endorser block is complete now, and ask it to look
    /// at the stored blocks again (Haskell `ChainSelReprocessLeiosEb`, ouroboros-consensus 12.0.1
    /// `ChainDB/Impl/ChainSel.hs`).
    ///
    /// Blocks are applied and held in the run loop only, which calls this after every completion.
    /// So one that comes while its block is applied is not missed.
    pub(super) async fn release_waiting_blocks(&self) {
        let (Some(chain_sel), Some(store)) = (&self.chain_sel_handle, &self.endorser_blocks) else {
            return;
        };
        let mut cache = chain_sel.invalid_cache.write().await;
        if cache.release_waiting(|point| store.is_complete(point)) {
            info!("An endorser block has arrived that stored blocks wait for");
            self.reselect.request();
        }
    }
}
