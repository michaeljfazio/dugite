//! What a block with a Leios certificate has to fulfil: the certificate part of the rule BBODY and
//! the rule LEIOSCERT (cardano-ledger 12.0.1, `Dijkstra/Rules/Bbody.hs` L443-479 and
//! `Dijkstra/Rules/LeiosCert.hs` L121-162).
//!
//! The certificate stands for the endorser block that the predecessor's header announces. What
//! its voters sign is the hash of that header, so the certificate says itself neither the endorser
//! block nor the epoch, and it is good for one successor of one block.
//!
//! An endorser block is not certified in a later epoch than it is announced in. So the parameters,
//! and the committee of the `set` snapshot, are those of the ledger state before the block: there
//! is no epoch boundary between the two.

use dugite_crypto::leios::{verify_certificate, Seat};
use dugite_primitives::block::{Block, LeiosCert};
use dugite_primitives::leios::{LeiosHeaderLimits, LeiosPoint};

use crate::state::{BlockValidationMode, LedgerError, LedgerState};

/// Judge `cert`, which is in the body of `block`, by the ledger state after the predecessor. The
/// block's transactions and what its header says of the certificate are checked already.
///
/// The endorser block's transactions change the ledger state before the certifying block does.
/// Without them there is no state to go on from. BBODY refuses a certificate whose endorser block
/// is not applied (`LeiosCertEbNotApplied`), but cardano-node does not let it come to that: it
/// verifies the certificate when the block arrives and leaves the block out of chain selection
/// until it has the endorser block (ouroboros-consensus 12.0.1 `ChainDB/Impl/ChainSel.hs`,
/// `checkLeiosCert` and `ignoreParkedCertRBSuc`). So that is no verdict, and the caller asks for
/// it after this.
///
/// The source of the endorser blocks is told of every certificate that is verified here.
///
/// When a block of this node's own chain is applied again, the certificate is not verified again,
/// as no signature is (`reapplySTS`).
pub(crate) fn check(
    ledger: &LedgerState,
    block: &Block,
    cert: &LeiosCert,
    mode: BlockValidationMode,
) -> Result<(), LedgerError> {
    let slot = block.slot();
    let invalid = |errors: String| LedgerError::BlockTxValidationFailed {
        slot: slot.0,
        tx_hash: String::from("(block-level check)"),
        errors,
    };
    let Some(announced) = ledger.last_eb_announcement else {
        return Err(invalid("LeiosCertWithoutEbAnnouncement".into()));
    };
    let epoch = ledger.epoch_of_slot(slot.0);
    let announced_in = ledger.epoch_of_slot(announced.slot.0);
    let (gap, quorum) = ledger
        .with_dijkstra_params_at(slot.0, |params| {
            let limits = LeiosHeaderLimits::new(params, ledger.slot_config.slot_length);
            (
                limits.earliest_certification(announced.slot),
                params.leios_quorum_stake_threshold.clone(),
            )
        })
        .ok_or_else(|| {
            LedgerError::InvalidProtocolParam(
                "the Dijkstra parameters, needed for a Leios certificate, are not known".into(),
            )
        })?;
    if slot < gap {
        return Err(invalid(format!(
            "LeiosCertTooEarly: at slot {}, the first allowed is {}",
            slot.0, gap.0
        )));
    }
    if epoch != announced_in {
        return Err(invalid(format!(
            "LeiosCertAnnouncedInPreviousEpoch: in epoch {epoch}, announced in {announced_in}"
        )));
    }
    if mode == BlockValidationMode::ValidateAll {
        let set = ledger.epochs.snapshots.set.as_ref();
        let committee = set.map(|set| set.leios_committee()).unwrap_or_default();
        let total = committee
            .first()
            .map_or(0, |seat| seat.total_active_stake.0);
        let seats: Vec<_> = committee
            .iter()
            .map(|seat| Seat {
                stake: seat.stake.0,
                public_key: seat.public_key.as_deref(),
            })
            .collect();
        verify_certificate(&seats, total, &quorum, announced.header_hash.as_ref(), cert)
            .map_err(|e| invalid(format!("LeiosCert{e}")))?;
        if let Some(source) = &ledger.endorser_blocks {
            source.is_certified(LeiosPoint {
                slot: announced.slot,
                hash: announced.announcement.hash,
            });
        }
    }
    Ok(())
}
