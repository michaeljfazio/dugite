//! What the ledger and chain selection need from the store of endorser blocks.

use std::sync::Arc;

use dugite_consensus::ConsensusError;
use dugite_ledger::eras::endorser_block::EndorserBlockSource;
use dugite_ledger::ledger_seq::LedgerDelta;
use dugite_primitives::block::Block;
use dugite_primitives::hash::TransactionHash;
use dugite_primitives::leios::{EndorserBlock, LeiosPoint};
use dugite_storage::{EndorserBlocks, LeiosDb};
use tracing::{error, info, warn};

use super::invalid_blocks::{cause_of_header, cause_of_ledger};
use super::{BlockSource, Node};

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

    fn is_certified(&self, point: LeiosPoint) {
        self.0.certify(point);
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
    /// Ask chain selection to look at the stored blocks again if the endorser block of one that is
    /// not selected is complete (Haskell `ChainSelReprocessLeiosEb`, ouroboros-consensus 12.0.1
    /// `ChainDB/Impl/ChainSel.hs`). The run loop calls this after every completion.
    pub(super) async fn release_waiting_blocks(&self) {
        let chain_db = self.chain_db.read().await;
        if chain_db.has_unselected_certifying_block() {
            info!(
                "The endorser block that a stored block certifies is complete: chain selection looks \
                 at the stored blocks again"
            );
            self.reselect.request();
        }
    }

    /// Judge `block`, which `source` sent and which waits for its endorser block, by what can be
    /// judged without it. If it is invalid, returns why.
    ///
    /// cardano-node verifies the certificate of a block when it arrives (`checkLeiosCert`,
    /// ouroboros-consensus 12.0.1 `ChainDB/Impl/ChainSel.hs`). Here that takes the ledger state at
    /// the predecessor. A block after another one is judged when it is applied.
    pub(super) async fn refuse_a_waiting_block(
        &mut self,
        block: &Block,
        source: BlockSource,
    ) -> Option<String> {
        if !self.chain_db.read().await.parked().contains(block.hash()) {
            return None;
        }
        let ledger = self.ledger_state.read().await;
        if ledger.tip.point.hash() != Some(block.prev_hash()) {
            return None;
        }
        let certificate = ledger.check_leios_certificate(block);
        drop(ledger);
        let (why, cause) = match self.validate_peer_header_full(block).await {
            // Not of the block itself: its slot has not come, or the envelope is wrong.
            Err(ConsensusError::FutureBlock { .. } | ConsensusError::WrongEra(_)) => return None,
            Err(e) => {
                self.report_peer_fault(source);
                (e.to_string(), cause_of_header(&e))
            }
            Ok(()) => {
                let Err(e) = certificate else {
                    warn!(
                        slot = block.slot().0,
                        hash = %block.hash().to_hex(),
                        "A valid block waits for the endorser block that it certifies"
                    );
                    return None;
                };
                self.punish_for_the_block(source, block, &e).await;
                (e.to_string(), cause_of_ledger(&e))
            }
        };
        error!(
            peer = %source.peer,
            slot = block.slot().0,
            hash = %block.hash().to_hex(),
            "A block that waits for its endorser block is invalid: {why}"
        );
        let at = (block.slot(), *block.hash());
        self.mark_block_invalid(at, &why, cause).await;
        Some(why)
    }
}
