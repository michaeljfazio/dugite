//! The visible chain: what peers and local clients are meant to see.
//!
//! cardano-node has one chain, `cdbChain`, and replaces it once the ledger has validated the
//! new one (`switchTo`, ouroboros-consensus 12.0.1 `ChainDB/Impl/ChainSel.hs`). Here chain
//! selection moves `selected_chain` first and the ledger follows. The visible chain has the part
//! of `cdbChain`: it ends at the last block that the ledger has validated, and moves when a
//! selection has settled.
//!
//! Only [`VolatileDB::show_chain_to`] moves it forward, and only to a better chain. It is cut
//! where a block of it is refused or removed; nothing else makes it worse.
//!
//! Parked blocks need no rule here. They are hidden from chain selection, so none is selected,
//! applied, or shown (`ignoreParkedCertRBSuc`, 12.0.1 `ChainDB/Impl/Leios.hs`).

use super::VolatileDB;
use dugite_primitives::hash::Hash32;
use std::collections::{HashMap, HashSet};
use tracing::{error, warn};

/// What a step of the visible chain to a new tip did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    /// The visible chain ends at the new tip now.
    Moved,
    /// It did already.
    NothingToDo,
    /// The new tip would drop visible blocks for a chain that is not strictly better.
    NotBetter,
    /// The new tip is in neither database.
    NotStored,
    /// The new tip is stored, but the blocks before it do not lead to the visible chain or to
    /// the tip of the ImmutableDB.
    DoesNotConnect,
}

impl VolatileDB {
    /// Move the visible chain to `tip`, which the ledger has validated. `immutable_tip` is the
    /// block that the volatile chains follow, `None` with an empty ImmutableDB.
    ///
    /// A block at the visible tip that cannot be read any more is cut off, or it would win for
    /// ever. This is so also when the answer is [`Shown::NotBetter`].
    pub(crate) fn show_chain_to(&mut self, tip: &Hash32, immutable_tip: Option<&Hash32>) -> Shown {
        if self.visible_chain.back().or(immutable_tip) == Some(tip) {
            return Shown::NothingToDo;
        }
        // The usual step adds one block to the tip, whatever the length of the visible chain.
        let parent = self.blocks.get(tip).map(|block| block.prev_hash);
        if parent.is_some() && self.visible_chain.back() == parent.as_ref() {
            self.visible_chain.push_back(*tip);
            return Shown::Moved;
        }
        // Back from the new tip to the first visible block, or to where a chain starts.
        // `kept` visible blocks stay, and `new` (newest first) come after them.
        let mut new: Vec<Hash32> = Vec::new();
        let visible = self.visible_chain.iter().enumerate();
        let index: HashMap<Hash32, usize> = visible.map(|(i, hash)| (*hash, i)).collect();
        let mut at = *tip;
        let kept = loop {
            if let Some(i) = index.get(&at) {
                break i + 1;
            }
            if immutable_tip == Some(&at) {
                break 0;
            }
            let Some(block) = self.blocks.get(&at) else {
                return match new.is_empty() {
                    true => Shown::NotStored,
                    false => Shown::DoesNotConnect,
                };
            };
            if new.len() == self.blocks.len() {
                return Shown::DoesNotConnect; // in a circle
            }
            new.push(at);
            if immutable_tip.is_none() && self.is_genesis_parent(&at, &block.prev_hash) {
                break 0;
            }
            at = block.prev_hash;
        };
        // A step back.
        if new.is_empty() {
            return Shown::NotBetter;
        }
        if kept < self.visible_chain.len() {
            let Some(view) = self.view_of(tip) else {
                return Shown::NotBetter;
            };
            while self.visible_chain.len() > kept {
                let old = self.visible_chain[self.visible_chain.len() - 1];
                match self.view_of(&old) {
                    // As chain selection compares a candidate with the current chain.
                    Some(old) if old.prefers(&view) => break,
                    Some(_) => return Shown::NotBetter,
                    None => {
                        warn!(block = %old, "Visible chain: its last block cannot be read, and \
                               is cut off");
                        self.visible_chain.pop_back();
                    }
                }
            }
        }
        self.visible_chain.truncate(kept);
        self.visible_chain.extend(new.into_iter().rev());
        Shown::Moved
    }

    /// Cut the visible chain before the first of `hashes` on it. Returns that block.
    pub(crate) fn hide_blocks(&mut self, hashes: &HashSet<Hash32>) -> Option<Hash32> {
        let first = self.visible_chain.iter().position(|h| hashes.contains(h))?;
        let hidden = self.visible_chain[first];
        self.visible_chain.truncate(first);
        Some(hidden)
    }

    /// The visible chain follows the ImmutableDB, whose tip is now `immutable_tip`.
    pub(super) fn anchor_visible_chain_at(&mut self, immutable_tip: &Hash32) {
        let Some(first) = self.visible_chain.front() else {
            return;
        };
        // The copied blocks are at the front.
        if let Some(i) = self.visible_chain.iter().position(|h| h == immutable_tip) {
            self.visible_chain.drain(..=i);
        } else if self.blocks.get(first).map(|b| b.prev_hash) != Some(*immutable_tip) {
            error!(
                %immutable_tip,
                blocks = self.visible_chain.len(),
                "Visible chain: the ImmutableDB was given another chain"
            );
            self.visible_chain.clear();
        }
    }

    /// The first visible block that is in `hashes`.
    pub(crate) fn first_visible_of(&self, hashes: &HashSet<Hash32>) -> Option<Hash32> {
        let mut visible = self.visible_chain.iter();
        visible.find(|hash| hashes.contains(*hash)).copied()
    }

    /// The last visible block, if it is not on the selected chain.
    pub(crate) fn visible_tip_off_selection(&self) -> Option<Hash32> {
        let tip = self.visible_chain.back()?;
        // At or near the end of the selected chain, unless the selection was cut.
        let on_it = self.selected_chain.iter().rev().any(|hash| hash == tip);
        (!on_it).then_some(*tip)
    }

    /// The visible blocks that are not in the ImmutableDB, oldest first.
    pub(crate) fn visible_blocks(&self) -> impl DoubleEndedIterator<Item = &Hash32> + Clone {
        self.visible_chain.iter()
    }
}
