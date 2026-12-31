//! A range of the visible chain, read block by block (Haskell's iterator, ouroboros-consensus
//! 12.0.1 `ChainDB/Impl/Iterator.hs`).
//!
//! Which blocks belong to it is settled when it is opened. The blocks of the ImmutableDB do not
//! change; those that were volatile then are kept by hash. A switch meanwhile changes nothing: the
//! blocks of the chain that was left stay stored, and are read, until the ImmutableDB passes
//! them. A block that was copied since is read there.
//!
//! One difference to cardano-node: it opens a range on a recent fork as well.

use super::{ChainDB, ChainDBError, StoredBlock};
use dugite_primitives::block::Point;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use std::collections::VecDeque;

/// Where the next block of the ImmutableDB is.
#[derive(Debug)]
enum Next {
    First,
    At(SlotNo, Hash32),
    After(SlotNo, Hash32),
}

/// What is left of a range. It holds 40 bytes for each block that was volatile when it was opened,
/// so not much more than 40 k bytes, however long the range is.
#[derive(Debug)]
pub struct VisibleRange {
    /// The blocks of the ImmutableDB, which come first, and the last of them.
    immutable: Option<(Next, Hash32)>,
    path: VecDeque<(SlotNo, Hash32)>,
}

impl ChainDB {
    /// The blocks from `from` to `to`, both included. `None` if either is not on the visible
    /// chain, or `to` comes first. The origin stands for the start of the chain.
    pub fn visible_range(
        &self,
        from: &Point,
        to: &Point,
    ) -> Result<Option<VisibleRange>, ChainDBError> {
        let on_chain = |point: &Point| match point {
            Point::Specific(slot, hash) if !point.denotes_origin() => {
                let at = self.visible_slot_of(hash)?;
                Ok::<_, ChainDBError>((at == Some(*slot)).then_some((*slot, *hash)))
            }
            _ => Ok(None),
        };
        let Some((to_slot, to)) = on_chain(to)? else {
            return Ok(None);
        };
        let from = match on_chain(from)? {
            None if !from.denotes_origin() => return Ok(None),
            from => from,
        };
        let first = match from {
            None => Next::First,
            Some((slot, hash)) => Next::At(slot, hash),
        };
        if !self.volatile.is_visible(&to) {
            // In the ImmutableDB. Of two blocks in one slot the first has the other after it.
            let in_order = match from {
                None => true,
                Some((slot, hash)) if slot == to_slot && hash != to => {
                    let next = self.immutable.get_next_block_after_point(slot.0, &hash)?;
                    next.is_some_and(|(_, next, _)| next == to)
                }
                Some((slot, hash)) => slot <= to_slot && !self.volatile.is_visible(&hash),
            };
            return Ok(in_order.then(|| VisibleRange {
                immutable: Some((first, to)),
                path: VecDeque::new(),
            }));
        }
        let mut path = VecDeque::new();
        for hash in self.volatile.visible_blocks() {
            if from.is_some_and(|(_, from)| from == *hash) {
                path.clear();
            }
            let Some(block) = self.volatile.get_block(hash) else {
                return Err(ChainDBError::BlockNotFound(hash.to_hex()));
            };
            path.push_back((SlotNo(block.slot), *hash));
            if *hash == to {
                break;
            }
        }
        let immutable = match (from, self.immutable_tip) {
            // Its blocks are all volatile, or it ends before it begins.
            (Some((_, from)), _) if self.volatile.is_visible(&from) => {
                if path.front().is_none_or(|(_, first)| *first != from) {
                    return Ok(None);
                }
                None
            }
            (_, None) => None,
            (_, Some((_, tip, _))) => Some((first, tip)),
        };
        Ok(Some(VisibleRange { immutable, path }))
    }

    /// The next block of `range`, `None` after the last. A block that has been collected since
    /// the range was opened is an error (`IteratorBlockGCed`).
    pub fn next_in(&self, range: &mut VisibleRange) -> Result<Option<StoredBlock>, ChainDBError> {
        if let Some((next, last)) = &mut range.immutable {
            let block = match *next {
                Next::First => self.immutable.get_block_at_or_after_slot(0)?,
                Next::At(slot, hash) => {
                    let block = self.get_block(&hash)?;
                    block.map(|cbor| (slot.0, hash, cbor))
                }
                Next::After(slot, hash) => {
                    self.immutable.get_next_block_after_point(slot.0, &hash)?
                }
            };
            let Some((slot, hash, cbor)) = block else {
                return Err(ChainDBError::BlockNotFound(last.to_hex()));
            };
            *next = Next::After(SlotNo(slot), hash);
            if hash == *last {
                range.immutable = None;
            }
            return Ok(Some((SlotNo(slot), hash, cbor)));
        }
        let Some((slot, hash)) = range.path.pop_front() else {
            return Ok(None);
        };
        match self.get_block(&hash)? {
            Some(cbor) => Ok(Some((slot, hash, cbor))),
            None => Err(ChainDBError::BlockNotFound(hash.to_hex())),
        }
    }
}
