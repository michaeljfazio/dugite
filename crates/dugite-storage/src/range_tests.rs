//! Ranges of the visible chain (`chain_db/range.rs`).

use crate::chain_db::{ChainDBError, VisibleRange};
use crate::visible_chain_tests::World;
use crate::volatile_db::Shown;
use dugite_primitives::block::Point;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

impl World {
    fn range(&self, from: &Point, to: &Point) -> Option<VisibleRange> {
        self.db.visible_range(from, to).unwrap()
    }

    fn rest(&self, range: &mut VisibleRange) -> Result<Vec<Hash32>, ChainDBError> {
        let mut blocks = vec![];
        while let Some((slot, hash, bytes)) = self.db.next_in(range)? {
            assert!(bytes.ends_with(hash.as_bytes()));
            assert_eq!(Point::Specific(slot, hash), self.point(hash));
            blocks.push(hash);
        }
        Ok(blocks)
    }

    /// `n` blocks after `parent` that become the chain.
    fn switch(&mut self, parent: Hash32, n: usize) {
        let fork = self.chain_of(parent, n, 5);
        self.db.switch_to_fork(&fork[n - 1], true).unwrap();
        assert_eq!(self.show(fork[n - 1]), Shown::Moved);
    }

    /// A chain of `n` blocks, of which `copied` are in the ImmutableDB, visible.
    fn chain_with(&mut self, n: usize, copied: usize) -> Vec<Hash32> {
        let chain = self.chain_of(Hash32::ZERO, n, 5);
        assert_eq!(self.show(chain[n - 1]), Shown::Moved);
        assert_eq!(self.copy((n - copied) as u64), copied as u64);
        chain
    }
}

/// Every pair of blocks, with every part of the chain in the ImmutableDB.
#[test]
fn a_range_is_the_blocks_from_one_point_to_the_other() {
    for copied in 0..=5 {
        let mut w = World::new();
        let chain = w.chain_with(9, copied);
        for to in 0..9 {
            let end = w.point(chain[to]);
            let mut all = w.range(&Point::Origin, &end).unwrap();
            assert_eq!(w.rest(&mut all).unwrap(), chain[..=to], "{copied}");
            for from in 0..9 {
                let range = w.range(&w.point(chain[from]), &end);
                let case = format!("{copied} copied, {from} to {to}");
                match range {
                    Some(mut range) => {
                        assert_eq!(w.rest(&mut range).unwrap(), chain[from..=to], "{case}");
                        assert_eq!(w.db.next_in(&mut range).unwrap(), None, "{case}");
                    }
                    None => assert!(from > to, "{case}"),
                }
            }
        }
    }
}

#[test]
fn an_end_that_is_not_on_the_visible_chain_has_no_range() {
    let mut w = World::new();
    let chain = w.chain_with(9, 4);
    let selected = w.child(chain[8], 5);
    let fork = w.child(chain[6], 9);
    let on = w.point(chain[5]);
    let another_slot = |at: Hash32| Point::Specific(SlotNo(99), at);
    for off in [
        w.point(selected),
        w.point(fork),
        another_slot(Hash32::from_bytes([9; 32])),
        another_slot(chain[1]),
        another_slot(chain[8]),
    ] {
        assert!(w.range(&on, &off).is_none(), "to {off}");
        assert!(w.range(&off, &w.point(chain[8])).is_none(), "from {off}");
    }
    assert!(w.range(&on, &Point::Origin).is_none());
}

/// Two blocks in one slot, in either database and on its border.
#[test]
fn a_boundary_block_and_the_one_after_it_are_two_blocks() {
    // The boundary block has the number of the block before it, and the two are copied together.
    for (retain, copied) in [(8, 0), (7, 1), (6, 3), (5, 4), (4, 5)] {
        let mut w = World::new();
        let mut chain = w.chain_of(Hash32::ZERO, 2, 5);
        let pair = w.pair_in_a_slot(chain[1]);
        chain.extend(pair);
        chain.extend(w.chain_of(pair[1], 5, 5));
        assert_eq!(w.show(chain[8]), Shown::Moved);
        assert_eq!(w.copy(retain), copied);
        assert_eq!(w.point(pair[0]).slot(), w.point(pair[1]).slot());
        for (from, to) in [(2, 2), (3, 3), (2, 3), (0, 2), (0, 3), (2, 8), (3, 8)] {
            let range = w.range(&w.point(chain[from]), &w.point(chain[to]));
            let blocks = w.rest(&mut range.unwrap()).unwrap();
            assert_eq!(blocks, chain[from..=to], "{copied} copied, {from} to {to}");
        }
        let (first, second) = (w.point(chain[2]), w.point(chain[3]));
        assert!(w.range(&second, &first).is_none(), "{copied} copied");
    }
}

/// The path was settled when the range was opened: a switch, a copy and a collection of other
/// blocks change nothing. A block that is gone is an error.
#[test]
fn a_range_outlives_a_switch() {
    for read in 0..9 {
        for fork_at in 5..9 {
            let mut w = World::new();
            let chain = w.chain_with(9, 4);
            let mut range = w.range(&w.point(chain[0]), &w.point(chain[8])).unwrap();
            for block in &chain[..read] {
                assert_eq!(w.db.next_in(&mut range).unwrap().unwrap().1, *block);
            }
            w.switch(chain[fork_at - 1], 11 - fork_at);
            assert!(w.db.visible_slot_of(&chain[8]).unwrap().is_none());
            let case = format!("{read} read, a fork at {fork_at}");
            assert_eq!(w.copy(6), 1, "{case}");
            w.db.expire_gc_schedule_for_test();
            w.db.gc_volatile();
            assert_eq!(w.rest(&mut range).unwrap(), chain[read..], "{case}");
        }
    }
}

#[test]
fn a_collected_block_ends_the_range() {
    let mut w = World::new();
    let chain = w.chain_with(9, 4);
    let mut range = w.range(&w.point(chain[0]), &w.point(chain[8])).unwrap();
    w.switch(chain[5], 12);
    assert_eq!(w.copy(4), 10);
    w.db.expire_gc_schedule_for_test();
    assert!(w.db.gc_volatile() > 0);
    for block in &chain[..6] {
        let next = w.db.next_in(&mut range).unwrap();
        assert_eq!(next.unwrap().1, *block, "copied since");
    }
    let gone = w.db.next_in(&mut range);
    assert!(
        matches!(&gone, Err(ChainDBError::BlockNotFound(hash)) if *hash == chain[6].to_hex()),
        "{gone:?}"
    );
}
