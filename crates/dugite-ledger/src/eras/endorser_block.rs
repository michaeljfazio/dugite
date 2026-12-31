//! The transactions of an endorser block: rules EB and EBLEDGERS (cardano-ledger 12.0.1,
//! `Dijkstra/Rules/Eb.hs` and `Dijkstra/Rules/EbLedgers.hs`).
//!
//! An endorser block is applied to the ledger state after the block that announces it, before the
//! slot of the next block does anything to it. The state's slot, epoch and parameters are those of
//! the announcing block. Two callers do that:
//!
//! - Before a block that certifies it, `applyEndorserBlockNoValidation` (`Dijkstra/Block.hs`
//!   L149-170). A quorum has judged the transactions, so they are applied as the endorser block
//!   has them. Only the endorser block itself has to be the announced one.
//! - Before a vote, with every check.

use std::sync::Arc;

use dugite_primitives::block::{Block, BlockHeader, HeaderProtocol, OperationalCert, VrfOutput};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::leios::{EndorserBlock, LeiosPoint};
use dugite_primitives::protocol_params::ProtocolParameters;

use super::conway::ConwayRules;
use crate::state::{BlockValidationMode, EbAnnouncement, LedgerState};
use crate::utxo_diff::UtxoDiff;

/// Where a ledger finds the endorser blocks that blocks certify.
pub trait EndorserBlockSource: Send + Sync + std::fmt::Debug {
    /// `None`: the node does not have all of it. An error: it has it and cannot read it, as
    /// `UndecodableEndorserBlock` in cardano-node.
    fn endorser_block(&self, point: LeiosPoint) -> Result<Option<EndorserBlock>, String>;

    /// The ledger has verified a certificate of this one. It is needed from now on.
    fn is_certified(&self, _point: LeiosPoint) {}
}

impl LedgerState {
    /// Give the ledger its source of endorser blocks. Without one it refuses to go past a block
    /// that certifies one. It is not in a snapshot, and every state that this one adopts gets it.
    pub fn set_endorser_blocks(&mut self, source: Arc<dyn EndorserBlockSource>) {
        self.endorser_blocks = Some(source);
    }

    /// Apply an endorser block that the last block announces. What it changes in the UTxO set is
    /// returned.
    ///
    /// After an error the state is changed in part, and is not to be used.
    pub fn apply_endorser_block(
        &mut self,
        endorser_block: &EndorserBlock,
        mode: BlockValidationMode,
    ) -> Result<UtxoDiff, String> {
        let Some(announced) = self.last_eb_announcement else {
            return Err("EbWasNotAnnounced".into());
        };
        let params = &self.epochs.protocol_params;
        check_references(params, &announced, endorser_block)?;
        let block = as_block(&announced, endorser_block);
        if mode == BlockValidationMode::ValidateAll {
            if self.tip.point.slot() != Some(announced.slot) {
                return Err("EbAnnouncementSlotMismatch".into());
            }
            self.check_limits(&block, endorser_block.transactions_size)?;
        }
        let mut diff = UtxoDiff::new();
        let horizon = self.phase2_apply_horizon.take();
        let mut slot_config = self.slot_config;
        slot_config.safe_zone_horizon_slot = horizon;
        self.apply_transactions(&block, mode, false, slot_config, &mut diff)
            .map_err(|e| e.to_string())?;
        if let Some(announced) = &mut self.last_eb_announcement {
            announced.is_applied = true;
        }
        Ok(diff)
    }

    /// The limits of EBLEDGERS on all transactions together. It checks them after each
    /// transaction. No transaction has a negative share, so the last check decides.
    fn check_limits(&self, block: &Block, txs_size: u64) -> Result<(), String> {
        // The limits on the ExUnits and the reference scripts are those of a block with other
        // numbers.
        let mut params = self.epochs.protocol_params.clone();
        let Some(own) = &mut params.dijkstra else {
            return Err("the Dijkstra parameters are not known".into());
        };
        own.max_ref_script_size_per_block = own.max_ref_script_size_per_endorser_block;
        let max_txs_size = u64::from(own.max_endorser_block_txs_size);
        params.max_block_ex_units = own.max_endorser_block_ex_units;
        if txs_size > max_txs_size {
            return Err(format!("EbTxsSizeTooBig: {txs_size} > {max_txs_size}"));
        }
        let ctx = self.context_with(&params, block);
        ConwayRules
            .validate_body_limits(block, &ctx, &self.utxo)
            .map_err(|e| e.to_string())
    }
}

/// `validateEbReferences`. The failures have the names that they have there.
fn check_references(
    params: &ProtocolParameters,
    announced: &EbAnnouncement,
    endorser_block: &EndorserBlock,
) -> Result<(), String> {
    let max_size = params.dijkstra.as_ref();
    let max_size = max_size.map_or(0, |own| own.max_endorser_block_references_size);
    let (size, hash) = (endorser_block.size, endorser_block.hash);
    let announcement = announced.announcement;
    if size > max_size {
        return Err(format!("EbReferencesSizeTooBig: {size} > {max_size}"));
    }
    if hash != announcement.hash {
        let announced = announcement.hash;
        return Err(format!(
            "EbAnnouncementHashMismatch: {hash}, not {announced}"
        ));
    }
    if size != announcement.size {
        let announced = announcement.size;
        return Err(format!(
            "EbAnnouncementSizeMismatch: {size}, not {announced}"
        ));
    }
    if announced.is_applied {
        return Err("EbAlreadyApplied".into());
    }
    Ok(())
}

/// A block with these transactions in the slot of the announcement, for what applies the
/// transactions of a block and asks for nothing else of it.
fn as_block(announced: &EbAnnouncement, endorser_block: &EndorserBlock) -> Block {
    Block {
        header: BlockHeader {
            header_hash: endorser_block.hash,
            prev_hash: announced.header_hash,
            issuer_vkey: Vec::new(),
            vrf_vkey: Vec::new(),
            vrf_result: VrfOutput {
                output: Vec::new(),
                proof: Vec::new(),
            },
            block_number: dugite_primitives::time::BlockNo(0),
            slot: announced.slot,
            epoch_nonce: Hash32::ZERO,
            body_size: endorser_block.size.into(),
            body_hash: endorser_block.hash,
            operational_cert: OperationalCert {
                hot_vkey: Vec::new(),
                sequence_number: 0,
                kes_period: 0,
                sigma: Vec::new(),
            },
            protocol_version: dugite_primitives::block::ProtocolVersion {
                major: 12,
                minor: 0,
            },
            kes_signature: Vec::new(),
            nonce_vrf_output: Vec::new(),
            nonce_vrf_proof: Vec::new(),
            leios: None,
            header_protocol: HeaderProtocol::Praos,
        },
        transactions: endorser_block.transactions.clone(),
        era: Era::Dijkstra,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}
