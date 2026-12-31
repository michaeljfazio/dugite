//! Reading the visible chain: all that peers and local clients get to see.
//!
//! It is the ImmutableDB and the visible blocks of the VolatileDB, see
//! `volatile_db/visible.rs`. Nothing here looks at the selected chain, whose last blocks the
//! ledger may still refuse.

use super::{ChainDB, ChainDBError};
use crate::volatile_db::{Follower, Followers, RollState};
use dugite_primitives::block::Point;
use dugite_primitives::hash::{BlockHeaderHash, Hash32};
use dugite_primitives::time::SlotNo;

/// A block as it is stored.
pub type StoredBlock = (SlotNo, BlockHeaderHash, Vec<u8>);

/// What a follower is to do next (Haskell's `ChainUpdate`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChainUpdate {
    RollBack(Point),
    AddBlock(StoredBlock),
}

impl ChainDB {
    /// The followers of the visible chain.
    pub fn followers(&self) -> &Followers {
        self.volatile.followers()
    }

    /// The slot of the block `hash` if it is on the visible chain.
    pub fn visible_slot_of(&self, hash: &Hash32) -> Result<Option<SlotNo>, ChainDBError> {
        if self.volatile.is_visible(hash) {
            return Ok(self.volatile.get_block(hash).map(|b| SlotNo(b.slot)));
        }
        match self.immutable_tip {
            Some((slot, tip, _)) if tip == *hash => Ok(Some(slot)),
            _ => Ok(self.immutable.slot_of(hash)?.map(SlotNo)),
        }
    }

    /// Whether the block `hash` is on the visible chain.
    pub fn is_visible(&self, hash: &Hash32) -> bool {
        self.volatile.is_visible(hash) || self.immutable.has_block(hash)
    }

    /// The visible blocks after the immutable tip, newest first.
    fn visible_newest_first(&self) -> impl Iterator<Item = Point> + '_ {
        let blocks = self.volatile.visible_blocks().rev();
        blocks.map_while(|hash| {
            let block = self.volatile.get_block(hash)?;
            Some(Point::Specific(SlotNo(block.slot), *hash))
        })
    }

    /// The slots and hashes of the visible blocks after the immutable tip, oldest first.
    pub fn visible_volatile_points(&self) -> Vec<(u64, [u8; 32])> {
        let blocks = self.volatile.visible_blocks();
        let points = blocks.filter_map(|hash| {
            let block = self.volatile.get_block(hash)?;
            Some((block.slot, *hash.as_bytes()))
        });
        points.collect()
    }

    /// The points on which a ChainSync intersection may land, newest first: the last `k` visible
    /// blocks and the one before them, or, if fewer are volatile, all of those and the immutable
    /// tip (`Origin` without one).
    ///
    /// This is the list `ps` of Haskell's `selectPointsSpec` (`(blockPoint <$> toNewestFirst c)
    /// <> [anchorPoint c]`) on `getCurrentChain`. [`super::select_intersection_points`] makes
    /// the offer of `MsgFindIntersect` from it.
    pub fn intersection_window(&self, k: u64) -> Vec<Point> {
        let k = usize::try_from(k).unwrap_or(usize::MAX);
        let newest = self.visible_newest_first().take(k.saturating_add(1));
        let mut window: Vec<Point> = newest.collect();
        if window.len() <= k {
            window.push(self.visible_anchor());
        }
        window
    }

    /// The last point of [`Self::intersection_window`], without the others: where Haskell's
    /// current chain is anchored (`getCurrentChain`, `takeVolatileSuffix`).
    pub fn oldest_rollback_point(&self, k: u64) -> Point {
        let k = usize::try_from(k).unwrap_or(usize::MAX);
        let before = self.visible_newest_first().nth(k);
        before.unwrap_or_else(|| self.visible_anchor())
    }

    /// The block before the first visible one that is volatile.
    fn visible_anchor(&self) -> Point {
        self.get_immutable_tip_point().unwrap_or(Point::Origin)
    }

    /// The bytes of the block `hash` if it is on the visible chain.
    pub fn visible_block(&self, hash: &Hash32) -> Result<Option<Vec<u8>>, ChainDBError> {
        match self.visible_slot_of(hash)? {
            Some(_) => self.get_block(hash),
            None => Ok(None),
        }
    }

    /// The block after `point` on the visible chain, `None` at its end. A point that is not on
    /// the chain is an error: there is no block after it.
    pub fn next_visible(&self, point: &Point) -> Result<Option<StoredBlock>, ChainDBError> {
        let hash = match point {
            Point::Specific(_, hash) if !point.denotes_origin() => hash,
            _ => {
                if let Some((slot, hash, cbor)) = self.immutable.get_block_at_or_after_slot(0)? {
                    return Ok(Some((SlotNo(slot), hash, cbor)));
                }
                return self.stored_visible(self.volatile.visible_blocks().next());
            }
        };
        if self.volatile.is_visible(hash) {
            return self.stored_visible(self.volatile.visible_after(hash));
        }
        // As `rollForwardImmutableDB`: on to the volatile blocks from the tip and nowhere else.
        if self.immutable_tip.is_some_and(|(_, tip, _)| tip == *hash) {
            return self.stored_visible(self.volatile.visible_blocks().next());
        }
        let Some(slot) = self.immutable.slot_of(hash)? else {
            return Err(ChainDBError::NotOnVisibleChain(point.clone()));
        };
        match self.immutable.get_next_block_after_point(slot, hash)? {
            Some((slot, hash, cbor)) => Ok(Some((SlotNo(slot), hash, cbor))),
            None => Err(ChainDBError::NotTheImmutableTip {
                slot,
                hash: hash.to_hex(),
                tip: self.immutable.tip_hash().to_hex(),
            }),
        }
    }

    /// The first visible block in `slot` or after it.
    pub fn visible_at_or_after(&self, slot: SlotNo) -> Result<Option<StoredBlock>, ChainDBError> {
        // Every visible block comes after the whole ImmutableDB.
        if let Some((slot, hash, cbor)) = self.immutable.get_block_at_or_after_slot(slot.0)? {
            return Ok(Some((SlotNo(slot), hash, cbor)));
        }
        let mut visible = self.volatile.visible_blocks();
        let in_range = |hash: &&Hash32| {
            let block = self.volatile.get_block(hash);
            block.is_none_or(|block| block.slot >= slot.0)
        };
        self.stored_visible(visible.find(in_range))
    }

    fn stored_visible(&self, hash: Option<&Hash32>) -> Result<Option<StoredBlock>, ChainDBError> {
        let Some(hash) = hash else {
            return Ok(None);
        };
        match self.volatile.get_block(hash) {
            Some(block) => Ok(Some((SlotNo(block.slot), *hash, block.cbor.to_vec()))),
            None => Err(ChainDBError::BlockNotFound(hash.to_hex())),
        }
    }

    /// The next instruction for `follower`, `None` at the end of the chain
    /// (`instructionHelper`, ouroboros-consensus 12.0.1 `ChainDB/Impl/Follower.hs`).
    pub fn instruction(
        &self,
        follower: &mut Follower,
    ) -> Result<Option<ChainUpdate>, ChainDBError> {
        match follower.state() {
            RollState::RollBackTo(point) => {
                if let Some(hash) = point.hash() {
                    if self.visible_slot_of(hash)?.is_none() {
                        return Err(ChainDBError::NotOnVisibleChain(point));
                    }
                }
                follower.set(RollState::RollForwardFrom(point.clone()));
                Ok(Some(ChainUpdate::RollBack(point)))
            }
            RollState::RollForwardFrom(point) => {
                let Some(next) = self.next_visible(&point)? else {
                    return Ok(None);
                };
                follower.set(RollState::RollForwardFrom(Point::Specific(next.0, next.1)));
                Ok(Some(ChainUpdate::AddBlock(next)))
            }
        }
    }

    /// Set `follower` to `point` if that is on the visible chain (`forward`): its next
    /// instruction is to roll back to it. Otherwise the follower stays where it is.
    ///
    /// A block has one slot. A point that names another is not on the chain.
    pub fn follow_from(
        &self,
        follower: &mut Follower,
        point: &Point,
    ) -> Result<bool, ChainDBError> {
        let point = match point {
            Point::Specific(slot, hash) if !point.denotes_origin() => {
                if self.visible_slot_of(hash)? != Some(*slot) {
                    return Ok(false);
                }
                point.clone()
            }
            _ => Point::Origin,
        };
        follower.set(RollState::RollBackTo(point));
        Ok(true)
    }
}
