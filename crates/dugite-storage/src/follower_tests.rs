//! What a follower of the visible chain is told, message by message, as cardano-node's is
//! (ouroboros-consensus 12.0.1 `ChainDB/Impl/Follower.hs`). The random test in
//! `visible_chain_tests` compares followers with the same rules on whole chains.

use crate::chain_db::{ChainDBError, ChainUpdate};
use crate::visible_chain_tests::World;
use crate::volatile_db::{Follower, Shown};
use dugite_primitives::block::Point;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};

#[derive(Debug, PartialEq, Eq)]
enum Told {
    Back(Point),
    Block(Hash32),
}
use Told::{Back, Block};

impl World {
    /// `n` more blocks after `after`, visible.
    pub(crate) fn chain_of(&mut self, after: Hash32, n: usize, vrf: u8) -> Vec<Hash32> {
        let mut chain = vec![];
        let mut last = after;
        for _ in 0..n {
            last = self.child(last, vrf);
            chain.push(last);
        }
        chain
    }

    fn shown(&mut self, tip: Hash32) {
        assert_eq!(self.show(tip), Shown::Moved);
    }

    /// Everything `follower` is told up to the end of the chain.
    fn all(&self, follower: &mut Follower) -> Vec<Told> {
        let mut told = vec![];
        while let Some(next) = self.db.instruction(follower).unwrap() {
            told.push(match next {
                ChainUpdate::RollBack(to) => Back(to),
                ChainUpdate::AddBlock((_, hash, bytes)) => {
                    assert_eq!(bytes, hash.as_bytes());
                    Block(hash)
                }
            });
        }
        told
    }

    fn follower_at(&self, at: Hash32) -> Follower {
        let mut follower = self.db.followers().follow();
        let found = self.db.follow_from(&mut follower, &self.point(at));
        assert!(found.unwrap());
        follower
    }
}

fn blocks(of: &[Hash32]) -> Vec<Told> {
    of.iter().copied().map(Block).collect()
}

/// `RollBackTo GenesisPoint` is where a new follower starts (`newFollower`).
#[test]
fn a_new_follower_is_sent_to_genesis_and_gets_the_whole_chain() {
    let mut w = World::new();
    let mut follower = w.db.followers().follow();
    assert_eq!(w.all(&mut follower), [Back(Point::Origin)]);
    let chain = w.chain_of(Hash32::ZERO, 10, 1);
    assert_eq!(w.all(&mut follower), [], "selected, and not visible");
    w.shown(chain[9]);
    assert_eq!(w.copy(4), 6);
    assert_eq!(w.all(&mut follower), blocks(&chain), "both databases");
    let mut late = w.db.followers().follow();
    let mut all = vec![Back(Point::Origin)];
    all.extend(blocks(&chain));
    assert_eq!(w.all(&mut late), all);
}

#[test]
fn an_intersection_is_a_rollback_and_a_failed_one_changes_nothing() {
    let mut w = World::new();
    let chain = w.chain_of(Hash32::ZERO, 10, 1);
    w.shown(chain[9]);
    assert_eq!(w.copy(4), 6);
    let selected = w.child(chain[9], 1);
    let fork = w.child(chain[7], 9);
    // In the ImmutableDB, its tip, the first volatile block, the last one.
    for at in [2, 5, 6, 9] {
        let mut told = vec![Back(w.point(chain[at]))];
        told.extend(blocks(&chain[at + 1..]));
        assert_eq!(w.all(&mut w.follower_at(chain[at])), told);
    }
    let mut follower = w.follower_at(chain[7]);
    let another_slot = |at: Hash32| Point::Specific(SlotNo(99), at);
    let unknown = Hash32::from_bytes([9; 32]);
    for (no, what) in [
        (another_slot(unknown), "unknown"),
        (w.point(selected), "selected, not visible"),
        (w.point(fork), "stored on a fork"),
        (another_slot(chain[1]), "wrong slot, copied"),
        (another_slot(chain[8]), "wrong slot"),
    ] {
        assert!(!w.db.follow_from(&mut follower, &no).unwrap(), "{what}");
    }
    let told = [Back(w.point(chain[7])), Block(chain[8]), Block(chain[9])];
    assert_eq!(w.all(&mut follower), told);
    assert!(w.db.follow_from(&mut follower, &Point::Origin).unwrap());
    assert_eq!(w.all(&mut follower)[0], Back(Point::Origin));
}

/// `switchFork`: only a follower whose point is on the old suffix moves, whichever its state.
#[test]
fn a_switch_moves_the_followers_on_the_old_suffix_to_the_fork() {
    let mut w = World::new();
    let old = w.chain_of(Hash32::ZERO, 6, 5);
    w.shown(old[5]);
    let new = w.chain_of(old[2], 4, 5);
    let mut at: Vec<_> = (0..6).map(|n| w.follower_at(old[n])).collect();
    // The same places, with the rollback done.
    let mut done: Vec<_> = (0..6).map(|n| w.follower_at(old[n])).collect();
    for follower in &mut done {
        w.db.instruction(follower).unwrap();
    }
    w.shown(new[3]);
    for n in 0..6 {
        let from = n.min(2);
        let mut told: Vec<_> = blocks(&old[from + 1..3]);
        told.extend(blocks(&new));
        assert_eq!(
            w.db.instruction(&mut at[n]).unwrap(),
            Some(ChainUpdate::RollBack(w.point(old[from]))),
            "{n}"
        );
        assert_eq!(w.all(&mut at[n]), told, "{n}");
        if n > 2 {
            told.insert(0, Back(w.point(old[2])));
        }
        assert_eq!(w.all(&mut done[n]), told, "{n}");
    }
}

/// However long a client asks for nothing, and whatever is left of the old branches.
#[test]
fn an_idle_follower_keeps_its_place_through_any_number_of_cuts() {
    let mut w = World::new();
    let trunk = w.chain_of(Hash32::ZERO, 2, 5);
    let old = w.chain_of(trunk[1], 3, 5);
    w.shown(old[2]);
    let mut follower = w.follower_at(old[2]);
    w.db.instruction(&mut follower).unwrap();
    w.db.hide_blocks(&old[..1]);
    w.db.remove_volatile_blocks_durable(&old).unwrap();
    for _ in 0..300 {
        let new = w.child(trunk[1], 5);
        w.shown(new);
        assert_eq!(w.db.hide_blocks(&[new]), Some(new));
        w.db.remove_volatile_block(&new);
    }
    let last = w.chain_of(trunk[1], 2, 5);
    w.shown(last[1]);
    let mut told = vec![Back(w.point(trunk[1]))];
    told.extend(blocks(&last));
    assert_eq!(w.all(&mut follower), told);
}

#[test]
fn a_refused_block_sends_its_followers_to_the_one_before_it() {
    let mut w = World::new();
    let chain = w.chain_of(Hash32::ZERO, 10, 1);
    w.shown(chain[9]);
    assert_eq!(w.copy(4), 6);
    let mut above = w.follower_at(chain[9]);
    let mut below = w.follower_at(chain[7]);
    let mut copied = w.follower_at(chain[3]);
    w.db.hide_blocks(&[chain[8]]);
    assert_eq!(w.all(&mut above), [Back(w.point(chain[7]))]);
    assert_eq!(w.all(&mut below), [Back(w.point(chain[7]))]);
    // Down to the immutable tip.
    w.db.hide_blocks(&[chain[6]]);
    assert_eq!(w.all(&mut above), [Back(w.point(chain[5]))]);
    assert_eq!(w.all(&mut copied)[1..], blocks(&chain[4..6]));
    // They go on from there.
    let new = w.chain_of(chain[5], 2, 1);
    w.shown(new[1]);
    for follower in [&mut above, &mut below, &mut copied] {
        let told = w.all(follower);
        assert_eq!(told[told.len() - 2..], blocks(&new));
    }
    // With nothing in the ImmutableDB it is genesis.
    let mut w = World::new();
    let one = w.child(Hash32::ZERO, 1);
    w.shown(one);
    let mut follower = w.follower_at(one);
    w.db.clear_volatile();
    assert_eq!(w.all(&mut follower), [Back(Point::Origin)]);
}

/// A follower that stands on a block when it is copied goes on as if nothing had happened.
#[test]
fn a_copy_moves_no_follower() {
    let mut w = World::new();
    let chain = w.chain_of(Hash32::ZERO, 10, 1);
    w.shown(chain[9]);
    let mut at: Vec<_> = (0..10).map(|n| w.follower_at(chain[n])).collect();
    for follower in &mut at[..5] {
        w.db.instruction(follower).unwrap();
    }
    assert_eq!(w.copy(4), 6);
    for (n, follower) in at.iter_mut().enumerate() {
        let mut told = blocks(&chain[n + 1..]);
        if n >= 5 {
            told.insert(0, Back(w.point(chain[n])));
        }
        assert_eq!(w.all(follower), told, "{n}");
    }
}

/// Never a guess: where the old chain and the new one part is not known, so the session ends.
#[test]
fn a_place_that_is_gone_without_a_cut_is_an_error() {
    let mut w = World::new();
    let one = w.child(Hash32::ZERO, 1);
    w.shown(one);
    let mut to_roll_back = w.follower_at(one);
    let mut to_go_on = w.follower_at(one);
    w.db.instruction(&mut to_go_on).unwrap();
    let other = Hash32::from_bytes([77; 32]);
    let block = (SlotNo(9), &other, BlockNo(1), &other.as_bytes()[..], false);
    w.db.put_blocks_batch(&[block]).unwrap();
    for follower in [&mut to_roll_back, &mut to_go_on] {
        let end = w.db.instruction(follower).unwrap_err();
        assert!(matches!(end, ChainDBError::NotOnVisibleChain(_)), "{end}");
    }
}

#[test]
fn every_change_wakes_and_nothing_else_does() {
    let mut w = World::new();
    let one = w.child(Hash32::ZERO, 5);
    let two = w.child(one, 5);
    let follower = w.db.followers().follow();
    let mut changes = follower.changes();
    let mut woken = || {
        let woken = changes.has_changed().unwrap();
        changes.mark_unchanged();
        woken
    };
    woken();
    assert!(!woken());
    w.shown(two);
    assert!(woken());
    let worse = w.child(one, 6);
    assert_eq!(w.show(two), Shown::NothingToDo);
    assert_eq!(w.show(worse), Shown::NotBetter);
    w.db.rollback_to_point(&w.point(one)).unwrap();
    assert_eq!(w.copy(0), 1);
    assert!(!woken(), "neither a selection nor a copy is a change");
    let better = w.child(worse, 5);
    w.shown(better);
    assert!(woken());
    assert_eq!(w.db.hide_blocks(&[two]), None);
    assert!(!woken());
    assert_eq!(w.db.hide_blocks(&[better]), Some(better));
    assert!(woken());
}

#[test]
fn a_dropped_follower_is_forgotten() {
    let w = World::new();
    let one = w.db.followers().follow();
    let two = w.db.followers().follow_within();
    let count = || (w.db.followers().count(), w.db.followers().clients());
    assert_eq!(count(), (2, 1));
    drop(one);
    assert_eq!(count(), (1, 0));
    drop(two);
    assert_eq!(count(), (0, 0));
}
