//! Which peer is disconnected over a block that the ledger refuses.
//!
//! With diffusion pipelining an honest relay passes a block on before it has checked
//! the body. So ouroboros-consensus 5.5.0.0 forgives a peer the invalid block itself, if
//! it is better than the last one that this peer delivered, and never an invalid block
//! before the one it delivered (`BlockFetch/ClientInterface.hs` L196-230,
//! `InvalidBlockPunishment.hs`, `ChainSel.hs` L1324-1350).
//!
//! A header is checked before it is passed on. In Haskell the ChainSync client ends the
//! session of a peer that offers a bad one, so none of them is forgiven here.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use dugite_ledger::state::LedgerError;
use dugite_primitives::block::Block;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, Hash28, Hash32};
use dugite_primitives::time::BlockNo;
use tracing::info;

use super::{refused, BlockSource, Node};

/// The block whose arrival started a chain selection.
#[derive(Clone, Copy)]
pub(super) struct AddedBlock {
    pub(super) hash: Hash32,
    /// `None` for our own block: it is added with `noPunishment`.
    pub(super) sender: Option<BlockSource>,
}

/// Haskell's `Invalidity`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Invalidity {
    BlockItself,
    BlockPrefix,
}

/// What `invalid` is to the block that was added, on a candidate given oldest first.
/// `None` if it comes after that block: its sender has nothing to do with it.
fn invalidity(added: &Hash32, candidate: &[Hash32], invalid: &Hash32) -> Option<Invalidity> {
    let place = |hash| candidate.iter().position(|h| h == hash);
    match place(invalid)?.cmp(&place(added)?) {
        Ordering::Less => Some(Invalidity::BlockPrefix),
        Ordering::Equal => Some(Invalidity::BlockItself),
        Ordering::Greater => None,
    }
}

/// `HotIdentity`: the cold key hash and the number of the operational certificate.
type HotIdentity = (Hash28, u64);

/// The last block with an invalid body that a connection was forgiven
/// (`TentativeHeaderState`).
struct Trap {
    /// Compared in this order: a later era starts afresh, an earlier one is not forgiven
    /// (`HardFork/Combinator/Node/DiffusionPipelining.hs`). The last part is whether it
    /// is a Byron boundary block, which has the number of the block before it and is
    /// better (`PBftTiebreakerView`).
    place: (Era, BlockNo, bool),
    /// Who issued the invalid blocks of this number. Not used in Byron, where a header
    /// must be better (`SelectViewDiffusionPipelining`).
    issuers: HashSet<HotIdentity>,
}

/// The invalid blocks that were forgiven, per connection.
#[derive(Default)]
pub(super) struct TrapHeaders(HashMap<BlockSource, Trap>);

impl TrapHeaders {
    /// Whether `source` is forgiven that it delivered `block`, whose body is invalid
    /// (`applyTentativeHeaderView`, `Shelley/Node/DiffusionPipelining.hs`). If so, it is
    /// remembered.
    ///
    /// `immutable` is the number of the immutable tip. No block below it is judged any
    /// more, so what was remembered below it is dropped, which bounds the memory.
    fn forgives(&mut self, source: BlockSource, block: &Block, immutable: BlockNo) -> bool {
        self.0.retain(|_, trap| trap.place.1 >= immutable);
        let is_ebb = block.era == Era::Byron && block.byron.is_none();
        let place = (block.era, block.block_number(), is_ebb);
        let issuer = (
            blake2b_224(&block.header.issuer_vkey),
            block.header.operational_cert.sequence_number,
        );
        if let Some(last) = self.0.get_mut(&source) {
            match place.cmp(&last.place) {
                Ordering::Less => return false,
                Ordering::Equal => return block.era != Era::Byron && last.issuers.insert(issuer),
                Ordering::Greater => {}
            }
        }
        let issuers = HashSet::from([issuer]);
        self.0.insert(source, Trap { place, issuers });
        true
    }
}

impl Node {
    /// `source` delivered `block`, whose body belongs to its header and which the ledger
    /// refused with `error`.
    ///
    /// A failure that says nothing about the block, such as an unreadable UTxO store, is
    /// held against nobody. `Phase2CollectErrors` is held against the sender as any other
    /// refusal: in Haskell `CollectErrors` is a predicate failure of the UTXOS rule. Some
    /// of them can be a transaction that only dugite fails to decode. The error does not
    /// tell, and were they all excused, a pool could have us apply and undo one bad block
    /// after another over the same connection.
    pub(super) async fn punish_for_the_block(
        &self,
        source: BlockSource,
        block: &Block,
        error: &LedgerError,
    ) {
        if !refused::by_the_ledger(error) {
            return;
        }
        let about_the_header = matches!(error, LedgerError::UnexpectedBlockNo { .. });
        if !about_the_header {
            let immutable = self.chain_db.read().await.get_immutable_tip().block_number;
            let forgiven = self.trap_headers.lock().forgives(source, block, immutable);
            if forgiven {
                info!(
                    peer = %source.peer,
                    slot = block.slot().0,
                    block = block.block_number().0,
                    hash = %block.hash().to_hex(),
                    "The peer passed on a block with an invalid body, and stays connected: a \
                     relay may do so before it has checked the body"
                );
                return;
            }
        }
        self.report_peer_fault(source);
    }

    /// The ledger refused `block`, one of `candidate`, with `error`: the sender of the
    /// block that started the chain selection is held to it. The body of `block`
    /// belongs to its header.
    pub(super) async fn punish_for_the_candidate(
        &self,
        added: Option<AddedBlock>,
        candidate: &[Hash32],
        block: &Block,
        error: &LedgerError,
    ) {
        let Some((sender, invalidity)) = held_to(added, candidate, block.hash()) else {
            return;
        };
        match invalidity {
            Invalidity::BlockItself => self.punish_for_the_block(sender, block, error).await,
            Invalidity::BlockPrefix => {
                if refused::by_the_ledger(error) {
                    self.report_peer_fault(sender);
                }
            }
        }
    }
}

fn held_to(
    added: Option<AddedBlock>,
    candidate: &[Hash32],
    invalid: &Hash32,
) -> Option<(BlockSource, Invalidity)> {
    let AddedBlock { hash, sender } = added?;
    Some((sender?, invalidity(&hash, candidate, invalid)?))
}

/// The sender of the added block, if `invalid` comes before that block.
pub(super) fn sender_after(
    added: Option<AddedBlock>,
    candidate: &[Hash32],
    invalid: &Hash32,
) -> Option<BlockSource> {
    held_to(added, candidate, invalid)
        .filter(|(_, invalidity)| *invalidity == Invalidity::BlockPrefix)
        .map(|(sender, _)| sender)
}

#[cfg(test)]
#[path = "invalid_block_punishment_tests.rs"]
mod tests;
