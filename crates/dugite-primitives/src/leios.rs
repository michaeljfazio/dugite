//! What a header check needs to know of Leios: the limits of the parameters, and the endorser
//! block that the predecessor announces. And the vote of a pool on an endorser block.

use serde::{Deserialize, Serialize};

use crate::dijkstra_params::DijkstraPParams;
use crate::hash::Hash32;
use crate::time::SlotNo;

/// The parameters that the Leios checks of a header read (`LeiosLedgerView`,
/// ouroboros-consensus 12.0.1), as they are at the header's slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeiosHeaderLimits {
    /// `llvMaxEbBodySize`, the parameter `maxEndorserBlockReferencesSize`: bytes.
    pub max_eb_references_size: u32,
    /// The slots from an announcement to the first block that may certify it.
    pub certification_gap: u64,
}

impl LeiosHeaderLimits {
    /// The gap is that of `minCertificationSlot` (`Ouroboros/Consensus/Leios/Types.hs:598-618`):
    /// three announcement periods, the vote period and the diffusion period, rounded up to whole
    /// slots.
    pub fn new(params: &DijkstraPParams, slot_length_ms: u32) -> Self {
        let total_ms = 3 * u64::from(params.leios_announcement_period_length)
            + u64::from(params.leios_vote_period_length)
            + u64::from(params.leios_diffusion_period_length);
        Self {
            max_eb_references_size: params.max_endorser_block_references_size,
            // A slot length of 0 is an error in Haskell. No genesis has one.
            certification_gap: total_ms.div_ceil(u64::from(slot_length_ms.max(1))),
        }
    }

    /// `minCertificationSlot`.
    pub fn earliest_certification(&self, announced: SlotNo) -> SlotNo {
        SlotNo(announced.0.saturating_add(self.certification_gap))
    }
}

/// The parameters that the exchange of endorser blocks reads (`LeiosLedgerView`,
/// ouroboros-consensus 12.0.1), as they are at the slot of the announcement. Sizes in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndorserBlockLimits {
    pub max_references_size: u64,
    /// Of all transactions together, `maxEndorserBlockTxsSize`.
    pub max_transactions_size: u64,
    /// Of one transaction: `maxTxSize` and one percent, for the bytes that it has in a block and
    /// not by itself (`leiosEbByteSizeBounds`).
    pub max_transaction_size: u64,
    pub announcement_period_ms: u64,
    pub vote_period_ms: u64,
    pub diffusion_period_ms: u64,
}

impl EndorserBlockLimits {
    pub fn new(params: &DijkstraPParams, max_tx_size: u64) -> Self {
        Self {
            max_references_size: params.max_endorser_block_references_size.into(),
            max_transactions_size: params.max_endorser_block_txs_size.into(),
            max_transaction_size: max_tx_size.saturating_mul(101) / 100,
            announcement_period_ms: params.leios_announcement_period_length.into(),
            vote_period_ms: params.leios_vote_period_length.into(),
            diffusion_period_ms: params.leios_diffusion_period_length.into(),
        }
    }

    /// Whether `body`, which names these transactions, is one that a pool may announce in this
    /// slot, or why not. Nothing of another one is stored, and none of its transactions fetched:
    /// a pool could fill the store with them.
    pub fn check(&self, body: usize, references: &[EbReference]) -> Result<(), String> {
        if body as u64 > self.max_references_size {
            return Err(format!(
                "{body} bytes, at most {} are allowed",
                self.max_references_size
            ));
        }
        let together: u64 = references.iter().map(|r| u64::from(r.size)).sum();
        if together > self.max_transactions_size {
            return Err(format!(
                "transactions of {together} bytes, at most {} are allowed",
                self.max_transactions_size
            ));
        }
        let longest = references.iter().map(|r| u64::from(r.size)).max();
        if longest.is_some_and(|longest| longest > self.max_transaction_size) {
            return Err(format!(
                "a transaction of {} bytes, at most {} are allowed",
                longest.unwrap_or_default(),
                self.max_transaction_size
            ));
        }
        Ok(())
    }
}

/// Why the next header may certify no announcement (`WhyNotCertifiable`,
/// `Ouroboros/Consensus/Leios/Protocol.hs`). Its third reason, an announcement of the previous
/// era, needs an era after Dijkstra.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhyNotCertifiable {
    /// The predecessor announces nothing. So does every block of an earlier era.
    NothingAnnounced,
    /// The predecessor is in an earlier epoch: an endorser block is not certified across an
    /// epoch boundary.
    AnnouncedInPreviousEpoch,
}

impl std::fmt::Display for WhyNotCertifiable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NothingAnnounced => "its predecessor announces none",
            Self::AnnouncedInPreviousEpoch => "its predecessor announced one in an earlier epoch",
        })
    }
}

/// What a header may certify, by its predecessor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Certifiable {
    /// The endorser block that the predecessor, at this slot, announces.
    AnnouncedAt(SlotNo),
    Nothing {
        why: WhyNotCertifiable,
        /// `None` at genesis.
        predecessor: Option<SlotNo>,
    },
}

/// `LeiosVote` (ouroboros-consensus 12.0.1 `Leios/Types.hs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeiosVote {
    /// The hash of the header that announces the endorser block, which is what is signed.
    pub announcing_block: Hash32,
    /// The voter's place in the committee, from 0.
    pub seat: u16,
    /// A compressed point of G1.
    pub signature: [u8; 48],
}

/// `LeiosPoint`: the name of an endorser block. The same one can be announced in two slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LeiosPoint {
    /// The slot of the block that announces it.
    pub slot: SlotNo,
    /// The hash of its body.
    pub hash: Hash32,
}

impl std::fmt::Display for LeiosPoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.hash, self.slot.0)
    }
}

/// A transaction as an endorser block names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EbReference {
    /// The hash of the bytes of the whole transaction, witnesses included. This is not its id.
    pub tx_hash: Hash32,
    /// The length of these bytes.
    pub size: u32,
}

/// An endorser block with its transactions, decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndorserBlock {
    /// The hash of its body.
    pub hash: Hash32,
    /// The length of its body.
    pub size: u32,
    /// The length of all transactions together, as they are in it.
    pub transactions_size: u64,
    pub transactions: Vec<crate::transaction::Transaction>,
}

/// `maxEndorserBlockBytesSize`: a node refuses a longer body, whatever the parameters say.
pub const MAX_ENDORSER_BLOCK_BYTES: usize = 600_000;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::genesis::DijkstraGenesis;

    /// Each limit takes what is just as long, and nothing longer.
    #[test]
    fn an_endorser_block_is_held_to_each_limit() {
        let limits = EndorserBlockLimits {
            max_references_size: 100,
            max_transactions_size: 1_000,
            max_transaction_size: 600,
            announcement_period_ms: 0,
            vote_period_ms: 0,
            diffusion_period_ms: 0,
        };
        let check = |body, sizes: &[u32]| {
            let reference = |&size| EbReference {
                tx_hash: Hash32::ZERO,
                size,
            };
            limits.check(body, &sizes.iter().map(reference).collect::<Vec<_>>())
        };
        assert_eq!(check(100, &[600, 400]), Ok(()));
        assert!(check(101, &[1]).unwrap_err().contains("101 bytes"));
        assert!(check(1, &[600, 401]).unwrap_err().contains("of 1001"));
        assert!(check(1, &[601]).unwrap_err().contains("of 601"));
        // The sum of what 32 bits hold does not wrap.
        assert!(check(1, &[u32::MAX, u32::MAX, 2]).is_err());
        let params = DijkstraGenesis::shipped_for_tests().pparams;
        let shipped = EndorserBlockLimits::new(&params, 16_384);
        assert_eq!(shipped.max_transaction_size, 16_547);
    }

    /// 3 * 1000 + 4000 + 7000 ms with the shipped parameters.
    #[test]
    fn the_gap_is_rounded_up_to_whole_slots() {
        let params = DijkstraGenesis::shipped_for_tests().pparams;
        let gap = |slot_ms| LeiosHeaderLimits::new(&params, slot_ms).certification_gap;
        assert_eq!(gap(1000), 14);
        assert_eq!(gap(14_000), 1);
        assert_eq!(gap(13_999), 2);
        assert_eq!(gap(3_000), 5);
        let mut each = params.clone();
        each.leios_announcement_period_length = 1;
        each.leios_vote_period_length = 10;
        each.leios_diffusion_period_length = 100;
        assert_eq!(LeiosHeaderLimits::new(&each, 1).certification_gap, 113);
        let limits = LeiosHeaderLimits::new(&params, 1000);
        assert_eq!(limits.max_eb_references_size, 40_000);
        assert_eq!(limits.earliest_certification(SlotNo(100)), SlotNo(114));
    }
}
