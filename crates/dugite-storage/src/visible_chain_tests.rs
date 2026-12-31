//! The visible chain against random stores, switches, refusals, removals, copies and collections,
//! and its rules one by one.

use crate::chain_db::{immutable_chunk_size, ChainDB, ChainUpdate};
use crate::chain_sel_queue::{run_selection_pass, AddBlockResult, Candidates, FailedSwitch};
use crate::config::ImmutableConfig;
use crate::immutable_validation::shelley_body_check;
use crate::volatile_db::{Follower, Shown};
use dugite_consensus::SelectView;
use dugite_primitives::block::{
    BlockHeader, HeaderProtocol, OperationalCert, Point, ProtocolVersion, VrfOutput,
};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const K: usize = 4;

fn hash(n: u32) -> Hash32 {
    let mut bytes = [0xAB; 32];
    bytes[..4].copy_from_slice(&n.to_be_bytes());
    Hash32::from_bytes(bytes)
}

fn open(dir: &Path) -> ChainDB {
    ChainDB::open_with_genesis_parents(
        dir,
        &ImmutableConfig::default(),
        K,
        immutable_chunk_size(K),
        &[],
        shelley_body_check,
    )
    .unwrap()
}

/// At equal length the lower `vrf` is better: in Babbage at any distance, in Conway up to 5 slots
/// apart.
fn view(era: Era, slot: u64, number: u64, vrf: u8) -> SelectView {
    let header = BlockHeader {
        header_hash: Hash32::ZERO,
        prev_hash: Hash32::ZERO,
        issuer_vkey: vec![vrf; 32],
        vrf_vkey: vec![],
        vrf_result: VrfOutput {
            output: vec![vrf; 32],
            proof: vec![],
        },
        block_number: BlockNo(number),
        slot: SlotNo(slot),
        epoch_nonce: Hash32::ZERO,
        body_size: 0,
        body_hash: Hash32::ZERO,
        operational_cert: OperationalCert {
            hot_vkey: vec![],
            sequence_number: 0,
            kes_period: 0,
            sigma: vec![],
        },
        protocol_version: ProtocolVersion { major: 8, minor: 0 },
        kes_signature: vec![],
        nonce_vrf_output: vec![],
        nonce_vrf_proof: vec![],
        header_protocol: HeaderProtocol::Praos,
        leios: None,
    };
    SelectView::of_header(era, &header, false)
}

#[derive(Clone)]
pub(crate) struct Stored {
    pub(crate) parent: Hash32,
    slot: u64,
    number: u64,
    vrf: u8,
    readable: bool,
}

/// A ChainDB and what the test knows of its blocks.
pub(crate) struct World {
    pub(crate) db: ChainDB,
    era: Era,
    pub(crate) blocks: HashMap<Hash32, Stored>,
    next: u32,
    _dir: tempfile::TempDir,
}

impl World {
    pub(crate) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self {
            db: open(dir.path()),
            era: Era::Babbage,
            blocks: HashMap::new(),
            next: 1,
            _dir: dir,
        }
    }

    /// Store a block, selected if it extends the selection. A block that is not readable has
    /// neither a view nor bytes to make one from.
    fn store(&mut self, parent: Hash32, block: Stored) -> Hash32 {
        self.store_in(parent, block, &[])
    }

    /// The same for one whose bytes begin with `envelope`.
    fn store_in(&mut self, parent: Hash32, block: Stored, envelope: &[u8]) -> Hash32 {
        let at = hash(self.next);
        self.next += 1;
        let (slot, number) = (SlotNo(block.slot), BlockNo(block.number));
        let bytes = [envelope, at.as_bytes()].concat();
        if block.readable {
            let view = view(self.era, block.slot, block.number, block.vrf);
            let add = self
                .db
                .add_block_with_view(at, slot, number, parent, bytes, view);
            add.unwrap();
        } else {
            self.db.add_block(at, slot, number, parent, bytes).unwrap();
        }
        self.blocks.insert(at, Stored { parent, ..block });
        at
    }

    /// The next block after `parent`.
    pub(crate) fn child(&mut self, parent: Hash32, vrf: u8) -> Hash32 {
        self.child_with(parent, vrf, true)
    }

    fn child_with(&mut self, parent: Hash32, vrf: u8, readable: bool) -> Hash32 {
        let (slot, number) = match self.blocks.get(&parent) {
            Some(parent) => (parent.slot + 1, parent.number + 1),
            None => (1, 1),
        };
        let block = Stored {
            parent,
            slot,
            number,
            vrf,
            readable,
        };
        self.store(parent, block)
    }

    /// An epoch boundary block after `parent` and the block after it, which is in the same slot,
    /// the first of its chunk.
    pub(crate) fn pair_in_a_slot(&mut self, parent: Hash32) -> [Hash32; 2] {
        let before = self.blocks[&parent].clone();
        let slot = (before.slot + 1).next_multiple_of(immutable_chunk_size(K));
        let of_an_ebb = [0x82, 0x00];
        let boundary = self.store_in(parent, Stored { slot, ..before }, &of_an_ebb);
        let number = before.number + 1;
        let block = Stored {
            slot,
            number,
            ..before
        };
        [boundary, self.store(boundary, block)]
    }

    pub(crate) fn point(&self, at: Hash32) -> Point {
        Point::Specific(SlotNo(self.blocks[&at].slot), at)
    }

    pub(crate) fn show(&mut self, at: Hash32) -> Shown {
        let to = self.point(at);
        self.db.show_chain_to(&to)
    }

    fn visible(&self) -> Vec<Hash32> {
        self.db.visible_volatile_blocks()
    }

    pub(crate) fn copy(&mut self, retain: u64) -> u64 {
        self.db
            .flush_to_immutable_batch_retain(retain, 100)
            .unwrap()
    }

    /// The chain up to `at`, oldest first, as far as it is in the VolatileDB.
    fn chain(&self, at: Hash32) -> Vec<Hash32> {
        let mut chain = vec![];
        let mut at = at;
        while self.db.get_volatile_block_meta(&at).is_some() {
            chain.push(at);
            at = self.blocks[&at].parent;
        }
        chain.reverse();
        chain
    }
}

// ---------------------------------------------------------------------------
// The rules one by one
// ---------------------------------------------------------------------------

#[test]
fn a_step_adds_the_blocks_up_to_the_new_tip() {
    let mut w = World::new();
    assert_eq!(w.db.show_chain_to(&Point::Origin), Shown::NothingToDo);
    assert_eq!(w.db.visible_tip(), Point::Origin);
    let one = w.child(Hash32::ZERO, 1);
    let two = w.child(one, 1);
    let three = w.child(two, 1);
    assert_eq!(w.visible(), [], "storing and selecting shows nothing");
    assert_eq!(w.show(two), Shown::Moved);
    assert_eq!(w.visible(), [one, two]);
    assert_eq!(w.db.visible_tip(), w.point(two));
    assert_eq!(w.show(two), Shown::NothingToDo);
    assert_eq!(w.show(three), Shown::Moved);
    assert_eq!(w.visible(), [one, two, three]);
}

#[test]
fn a_step_to_a_fork_needs_a_strictly_better_chain() {
    let mut w = World::new();
    let one = w.child(Hash32::ZERO, 1);
    let old = w.child(one, 5);
    assert_eq!(w.show(old), Shown::Moved);
    let equal = w.child(one, 5);
    let worse = w.child(one, 6);
    for tip in [one, equal, worse] {
        assert_eq!(w.show(tip), Shown::NotBetter);
        assert_eq!(w.visible(), [one, old]);
    }
    assert_eq!(w.db.show_chain_to(&Point::Origin), Shown::NotBetter);
    let better = w.child(one, 4);
    assert_eq!(w.show(better), Shown::Moved);
    assert_eq!(w.visible(), [one, better]);
    let longer = w.child(worse, 9);
    assert_eq!(w.show(longer), Shown::Moved);
    assert_eq!(w.visible(), [one, worse, longer]);
}

#[test]
fn a_tip_that_is_not_there_or_does_not_connect_moves_nothing() {
    let mut w = World::new();
    let one = w.child(Hash32::ZERO, 1);
    assert_eq!(w.show(one), Shown::Moved);
    let nowhere = Point::Specific(SlotNo(7), hash(99_999));
    assert_eq!(w.db.show_chain_to(&nowhere), Shown::NotStored);
    let orphan = Stored {
        parent: hash(88_888),
        slot: 50,
        number: 50,
        vrf: 0,
        readable: true,
    };
    let orphan = w.store(hash(88_888), orphan);
    let its_child = w.child(orphan, 0);
    assert_eq!(w.show(orphan), Shown::DoesNotConnect);
    assert_eq!(w.show(its_child), Shown::DoesNotConnect);
    assert_eq!(w.visible(), [one]);
}

/// With no visible volatile block only a child of the immutable tip fits, and one that follows
/// genesis does not.
#[test]
fn the_visible_chain_starts_after_the_immutable_tip() {
    let mut w = World::new();
    let mut chain = vec![w.child(Hash32::ZERO, 1)];
    for _ in 0..9 {
        chain.push(w.child(chain[chain.len() - 1], 1));
    }
    assert_eq!(w.show(chain[9]), Shown::Moved);
    assert_eq!(w.copy(4), 6);
    assert_eq!(w.db.hide_blocks(&[chain[6]]), Some(chain[6]));
    let tip = w.point(chain[5]);
    assert_eq!(w.db.visible_tip(), tip, "no volatile block is visible");
    assert_eq!(w.show(chain[5]), Shown::NothingToDo);
    assert_eq!(w.show(chain[2]), Shown::NotBetter, "below the tip");
    assert_eq!(w.db.show_chain_to(&Point::Origin), Shown::NotBetter);
    let genesis_child = Stored {
        parent: Hash32::ZERO,
        slot: 100,
        number: 100,
        vrf: 0,
        readable: true,
    };
    let genesis_child = w.store(Hash32::ZERO, genesis_child);
    assert_eq!(w.show(genesis_child), Shown::DoesNotConnect);
    assert_eq!(w.show(chain[8]), Shown::Moved);
    assert_eq!(w.visible(), chain[6..9]);
}

/// A ledger below the immutable tip, with visible blocks above it: they stay.
#[test]
fn a_ledger_below_the_immutable_tip_hides_nothing() {
    let mut w = World::new();
    let mut chain = vec![w.child(Hash32::ZERO, 1)];
    for _ in 0..9 {
        chain.push(w.child(chain[chain.len() - 1], 1));
    }
    assert_eq!(w.show(chain[9]), Shown::Moved);
    assert_eq!(w.copy(4), 6);
    for below in [0, 4, 5] {
        assert_eq!(w.show(chain[below]), Shown::NotBetter);
        assert_eq!(w.visible(), chain[6..]);
    }
}

#[test]
fn a_copied_block_leaves_the_visible_chain_at_its_start() {
    let mut w = World::new();
    let mut chain = vec![w.child(Hash32::ZERO, 1)];
    for _ in 0..9 {
        chain.push(w.child(chain[chain.len() - 1], 1));
    }
    assert_eq!(w.show(chain[9]), Shown::Moved);
    assert_eq!(w.copy(4), 6);
    assert_eq!(w.visible(), chain[6..]);
    assert_eq!(w.db.visible_tip(), w.point(chain[9]));
    // The selected chain goes on, and is not copied before it is visible.
    let more: Vec<_> = (0..10).fold(vec![chain[9]], |mut more, _| {
        more.push(w.child(more[more.len() - 1], 1));
        more
    });
    assert_eq!(w.db.get_tip().point, w.point(more[10]), "control");
    assert_eq!(w.copy(4), 0);
    // `retain` counts from the end of what is visible.
    assert_eq!(w.show(more[2]), Shown::Moved);
    assert_eq!(w.copy(4), 2);
    assert_eq!(w.show(more[10]), Shown::Moved);
    assert_eq!(w.copy(4), 8);
    assert_eq!(w.visible(), more[7..]);
}

/// The selection has switched and the ledger has not followed yet, or it was cut: only blocks
/// that are on both chains are copied.
#[test]
fn only_what_is_visible_and_selected_is_copied() {
    let mut w = World::new();
    let one = w.child(Hash32::ZERO, 1);
    let two = w.child(one, 1);
    let mut seen = vec![w.child(two, 9)];
    let mut other = vec![w.child(two, 1)];
    for _ in 0..6 {
        seen.push(w.child(seen[seen.len() - 1], 9));
        other.push(w.child(other[other.len() - 1], 1));
    }
    assert_eq!(w.show(seen[6]), Shown::Moved);
    assert!(w.db.switch_to_fork(&other[1], true).is_none(), "shorter");
    w.db.rollback_to_point(&w.point(one)).unwrap();
    assert_eq!(w.copy(0), 1, "the selection ends there");
    let plan = w.db.switch_to_fork(&other[6], true);
    assert_eq!(plan.unwrap().apply.len(), 8);
    assert_eq!(w.copy(0), 1, "`two`, and nothing after it");
    assert_eq!(w.copy(0), 0);
    assert_eq!(w.visible(), seen);
    let last = w.child(other[6], 1);
    assert_eq!(w.show(last), Shown::Moved);
    assert_eq!(w.copy(4), 4);
}

/// Nothing copies such a chain; the visible one would have a hole.
#[test]
fn an_import_of_another_chain_leaves_nothing_visible() {
    let mut w = World::new();
    let one = w.child(Hash32::ZERO, 1);
    assert_eq!(w.show(one), Shown::Moved);
    let (slot, at, number) = (SlotNo(9), hash(77), BlockNo(1));
    let bytes = at.as_bytes().to_vec();
    w.db.put_blocks_batch(&[(slot, &at, number, &bytes, false)])
        .unwrap();
    assert_eq!(w.visible(), []);
    assert_eq!(w.db.visible_tip(), w.db.get_immutable_tip().point);
}

#[test]
fn a_visible_block_is_never_collected() {
    let mut w = World::new();
    let one = w.child(Hash32::ZERO, 1);
    let two = w.child(one, 5);
    let fork = w.child(one, 6);
    let three = w.child(two, 1);
    assert_eq!(w.show(three), Shown::Moved);
    w.db.schedule_gc_for_test(SlotNo(3));
    w.db.expire_gc_schedule_for_test();
    assert_eq!(w.db.gc_volatile(), 1, "only the fork");
    assert!(!w.db.has_block(&fork));
    assert_eq!(w.visible(), [one, two, three]);
    assert!(w.db.has_block(&one) && w.db.has_block(&two));
}

/// An epoch boundary block has the slot and the number of a block next to it.
#[test]
fn a_boundary_block_is_shown_and_copied_like_any_other() {
    let mut w = World::new();
    let one = w.child(Hash32::ZERO, 1);
    let two = w.child(one, 1);
    let at = w.blocks[&two].clone();
    let boundary = w.store(two, Stored { slot: 3, ..at });
    let after = Stored {
        slot: 3,
        number: 3,
        ..w.blocks[&two].clone()
    };
    let after = w.store(boundary, after);
    assert_eq!(w.show(two), Shown::Moved);
    assert_eq!(w.show(boundary), Shown::Moved);
    assert_eq!(w.show(two), Shown::NotBetter, "a step back");
    assert_eq!(w.show(after), Shown::Moved);
    assert_eq!(w.visible(), [one, two, boundary, after]);
    let mut tip = after;
    for _ in 0..4 {
        tip = w.child(tip, 1);
    }
    assert_eq!(w.show(tip), Shown::Moved);
    assert_eq!(w.copy(5), 3, "up to the boundary block");
    assert_eq!(w.db.get_immutable_tip().point, w.point(boundary));
    assert_eq!(w.visible()[0], after);
    assert_eq!(w.visible().len(), 5);
}

#[test]
fn a_refused_or_removed_block_takes_those_after_it_along() {
    for removal in 0..5 {
        let mut w = World::new();
        let one = w.child(Hash32::ZERO, 1);
        let two = w.child(one, 1);
        let three = w.child(two, 1);
        assert_eq!(w.show(three), Shown::Moved);
        let fork = w.child(one, 9);
        match removal {
            0 => assert_eq!(w.db.hide_blocks(&[fork, two]), Some(two)),
            1 => w.db.remove_volatile_block(&two),
            2 => w.db.remove_volatile_blocks_durable(&[three, two]).unwrap(),
            3 => {
                w.db.hide_blocks(&[fork]);
                assert_eq!(w.visible(), [one, two, three]);
                w.db.remove_volatile_block(&fork);
                assert_eq!(w.visible(), [one, two, three], "it was not visible");
                w.db.remove_volatile_block(&two);
            }
            _ => {
                w.db.clear_volatile();
                assert_eq!(w.visible(), []);
                continue;
            }
        }
        assert_eq!(w.visible(), [one], "removal {removal}");
        // Shorter than what was visible, and shown: nothing visible is dropped for it.
        if w.db.has_block(&fork) {
            assert_eq!(w.show(fork), Shown::Moved);
        }
    }
}

/// `rollback_to_point` moves the selection only.
#[test]
fn a_cut_of_the_selection_leaves_the_visible_chain() {
    let mut w = World::new();
    let one = w.child(Hash32::ZERO, 1);
    let two = w.child(one, 1);
    assert_eq!(w.show(two), Shown::Moved);
    assert_eq!(w.db.rollback_to_point(&w.point(one)).unwrap(), [two]);
    assert_eq!(w.visible(), [one, two]);
}

#[test]
fn a_new_tip_that_cannot_be_read_does_not_win() {
    let mut w = World::new();
    let one = w.child(Hash32::ZERO, 1);
    let old = w.child(one, 9);
    assert_eq!(w.show(old), Shown::Moved);
    let fork = w.child(one, 1);
    let new = w.child_with(fork, 1, false);
    assert_eq!(w.show(new), Shown::NotBetter);
    assert_eq!(w.visible(), [one, old]);
    // It drops nothing: no comparison is needed.
    let after = w.child_with(old, 1, false);
    assert_eq!(w.show(after), Shown::Moved);
}

/// Otherwise it would win for ever.
#[test]
fn an_old_tip_that_cannot_be_read_does_not_stay() {
    let mut w = World::new();
    let one = w.child(Hash32::ZERO, 1);
    let two = w.child(one, 5);
    let three = w.child_with(two, 1, false);
    let four = w.child_with(three, 1, false);
    assert_eq!(w.show(four), Shown::Moved);
    let worse = w.child(one, 6);
    assert_eq!(w.show(worse), Shown::NotBetter, "`two` is better");
    assert_eq!(w.visible(), [one, two], "and is what is left");
    let better = w.child(one, 4);
    assert_eq!(w.show(better), Shown::Moved);
    assert_eq!(w.visible(), [one, better]);
}

// ---------------------------------------------------------------------------
// Random operations
// ---------------------------------------------------------------------------

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) as usize) % n
    }

    fn of(&mut self, from: &[Hash32]) -> Option<Hash32> {
        (!from.is_empty()).then(|| from[self.below(from.len())])
    }
}

/// How often each thing happened, so that a green run is known to have seen it.
#[derive(Default, Debug)]
struct Seen {
    moved: usize,
    dropped: usize,
    not_better: usize,
    refused: usize,
    removed: usize,
    copied: u64,
    boundary_tips: usize,
    collected: usize,
    unreadable: usize,
    /// Followers sent back by a cut, and blocks given to followers.
    rolled_back: usize,
    followed: usize,
}

/// A client with a follower, and what Haskell's follower would be at (`FollowerRollState`).
struct Client {
    follower: Follower,
    /// Whether it is to roll back to `at`, or has everything up to there. `None` is the origin.
    roll_back: bool,
    at: Option<Hash32>,
    /// What the client has been given.
    has: Vec<Hash32>,
}

/// Clients that read now and then, each compared with the rules of Follower.hs spelled out on
/// whole chains.
struct Clients {
    of: Vec<Client>,
    rolled_back: usize,
    followed: usize,
}

impl Clients {
    fn of(w: &World) -> Self {
        let client = |_| Client {
            follower: w.db.followers().follow(),
            roll_back: true,
            at: None,
            has: vec![],
        };
        Self {
            of: (0..6).map(client).collect(),
            rolled_back: 0,
            followed: 0,
        }
    }

    fn after_change(&mut self, w: &World, before: &[Hash32], random: &mut Random, what: &str) {
        let chain = w.full_visible();
        let kept = before.iter().zip(&chain).take_while(|(a, b)| a == b);
        let kept = kept.count();
        assert_eq!(w.db.followers().count(), self.of.len());
        for (n, client) in self.of.iter_mut().enumerate() {
            // `switchFork`
            if client.at.is_some_and(|at| before[kept..].contains(&at)) {
                client.at = before[..kept].last().copied();
                client.roll_back = true;
                self.rolled_back += 1;
            }
            // The first ones ask often, the last ones hardly ever.
            for _ in 0..random.below(24) / (4 * n + 1) {
                let next = w.db.instruction(&mut client.follower);
                let next = next.unwrap_or_else(|e| panic!("{what}, client {n}: {e}"));
                if client.roll_back {
                    client.roll_back = false;
                    let to = client.at.map_or(Point::Origin, |at| w.point(at));
                    assert_eq!(next, Some(ChainUpdate::RollBack(to)), "{what}, client {n}");
                    let place = client.at.map(|at| client.has.iter().position(|h| *h == at));
                    let keep = place.map_or(0, |place| place.expect("a block it has") + 1);
                    client.has.truncate(keep);
                    continue;
                }
                let place = client
                    .at
                    .map(|at| chain.iter().position(|h| *h == at).unwrap() + 1);
                let after = chain.get(place.unwrap_or(0));
                let Some(ChainUpdate::AddBlock((slot, at, bytes))) = next else {
                    assert_eq!((next, after), (None, None), "{what}, client {n}");
                    break;
                };
                assert_eq!(
                    (Some(&at), &bytes[..]),
                    (after, &at.as_bytes()[..]),
                    "{what}"
                );
                assert_eq!(slot.0, w.blocks[&at].slot);
                let last = client.has.last().copied().unwrap_or(Hash32::ZERO);
                assert_eq!(w.blocks[&at].parent, last, "{what}, client {n}");
                client.has.push(at);
                client.at = Some(at);
                self.followed += 1;
            }
            // `forward`, to a point that the client has.
            if random.below(40) == 0 {
                let Some(at) = random.of(&client.has) else {
                    continue;
                };
                let found = w.db.follow_from(&mut client.follower, &w.point(at));
                assert_eq!(found.unwrap(), chain.contains(&at), "{what}, client {n}");
                if chain.contains(&at) {
                    (client.at, client.roll_back) = (Some(at), true);
                }
            }
        }
    }
}

impl World {
    /// The whole visible chain, with the blocks of the ImmutableDB, oldest first.
    fn full_visible(&self) -> Vec<Hash32> {
        let mut at = self.db.visible_tip().hash().copied();
        let mut chain = vec![];
        while let Some(block) = at.and_then(|at| self.blocks.get(&at)) {
            chain.extend(at);
            at = Some(block.parent);
        }
        chain.reverse();
        chain
    }

    /// What must hold after every operation.
    fn check(&self, invalid: &HashSet<Hash32>, what: &str) {
        let visible = self.visible();
        let immutable = self.db.get_immutable_tip().point;
        let mut before = immutable.hash().copied().unwrap_or(Hash32::ZERO);
        for at in &visible {
            assert_eq!(self.blocks[at].parent, before, "{what}: not linked");
            let meta = self.db.get_volatile_block_meta(at);
            assert!(meta.is_some(), "{what}: not stored");
            assert!(!invalid.contains(at), "{what}: a refused block is visible");
            before = *at;
        }
        assert_eq!(self.db.first_visible_of(invalid), None, "{what}");
        let tip = visible.last().map_or(immutable, |at| self.point(*at));
        assert_eq!(self.db.visible_tip(), tip, "{what}");
    }

    /// The stored blocks whose chain holds no refused block and starts at the immutable tip.
    fn valid_tips(&self, invalid: &HashSet<Hash32>) -> Vec<Hash32> {
        let root = self.db.get_immutable_tip().point;
        let root = root.hash().copied().unwrap_or(Hash32::ZERO);
        let mut tips: Vec<_> = self.blocks.keys().copied().collect();
        tips.retain(|at| {
            let chain = self.chain(*at);
            !chain.is_empty()
                && self.blocks[&chain[0]].parent == root
                && !chain.iter().any(|at| invalid.contains(at))
        });
        tips.sort_by_key(|at| *at.as_bytes());
        tips
    }

    /// One step, compared with the rule spelled out on whole chains.
    fn checked_show(&mut self, at: Hash32, seen: &mut Seen) {
        let before = self.visible();
        let chain = self.chain(at);
        let kept = before.iter().zip(&chain).take_while(|(a, b)| a == b);
        let kept = kept.count();
        let (shown, after) = (self.show(at), self.visible());
        let expected = if before == chain {
            Shown::NothingToDo
        } else if kept == before.len() {
            Shown::Moved
        } else if kept == chain.len() || !self.blocks[&at].readable {
            Shown::NotBetter
        } else {
            let rank = |at: &Hash32| {
                let block = &self.blocks[at];
                (block.number, u8::MAX - block.vrf)
            };
            let readable = before[kept..].iter().rev();
            let mut readable = readable.filter(|at| self.blocks[*at].readable);
            match readable.next() {
                Some(old) if rank(&at) <= rank(old) => Shown::NotBetter,
                _ => Shown::Moved,
            }
        };
        assert_eq!(shown, expected, "{before:?} to {chain:?}");
        match shown {
            Shown::Moved => {
                assert_eq!(after, chain);
                seen.moved += 1;
                seen.dropped += usize::from(kept < before.len());
                let old = before[kept..].last();
                seen.unreadable += usize::from(old.is_some_and(|at| !self.blocks[at].readable));
            }
            Shown::NotBetter if self.blocks[&at].readable => {
                assert!(before.starts_with(&after));
                let lost = &before[after.len()..];
                assert!(lost.iter().all(|at| !self.blocks[at].readable));
                seen.not_better += 1;
                seen.unreadable += usize::from(!lost.is_empty());
            }
            _ => assert_eq!(after, before),
        }
    }
}

#[test]
fn the_visible_chain_is_sound_whatever_happens() {
    let mut seen = Seen::default();
    for seed in 0..12u64 {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) + 1);
        // Of their own, so that what happens to the chain does not depend on them.
        let mut asks = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) + 2);
        let mut w = World::new();
        let mut invalid = HashSet::new();
        let mut clients = Clients::of(&w);
        for step in 0..500 {
            let before = w.full_visible();
            let op = random.below(100);
            let tips = w.valid_tips(&invalid);
            match op {
                // A block, mostly near the best tip; now and then a boundary block.
                0..=44 => {
                    // A selected chain that is refused or cut off from the immutable tip takes
                    // no more blocks: the chain goes on from the immutable tip.
                    let best = w.db.get_tip().point.hash().copied();
                    let best = best.filter(|at| tips.contains(at));
                    let best = best.or(w.db.get_immutable_tip().point.hash().copied());
                    let parent = match random.below(4) {
                        0 => random.of(&tips).or(best),
                        // Next to the visible chain's last blocks.
                        1 => {
                            let visible = w.visible();
                            let last = visible.len().saturating_sub(3);
                            random.of(&visible[last..]).or(best)
                        }
                        _ => best,
                    };
                    let parent = parent.unwrap_or(Hash32::ZERO);
                    let vrf = random.below(4) as u8;
                    let readable = random.below(5) > 0;
                    match w.blocks.get(&parent).cloned() {
                        Some(of) if random.below(10) == 0 => {
                            let slot = of.slot + 1;
                            let boundary = Stored { slot, ..of };
                            w.store(parent, boundary);
                        }
                        _ => {
                            w.child_with(parent, vrf, readable);
                        }
                    }
                }
                // The ledger has validated a chain.
                45..=64 => {
                    if let Some(at) = random.of(&tips) {
                        w.checked_show(at, &mut seen);
                    }
                }
                // The selection switches, a block of the new chain may be refused, and the ledger
                // ends where the selection does.
                65..=76 => {
                    if let Some(at) = random.of(&tips) {
                        if w.db.switch_to_fork(&at, true).is_some() && random.below(3) == 0 {
                            let bad = random.of(&w.chain(at)).unwrap();
                            let parent = w.blocks[&bad].parent;
                            let to = match w.blocks.contains_key(&parent) {
                                true => w.point(parent),
                                false => Point::Origin,
                            };
                            w.db.rollback_to_point(&to).unwrap();
                            invalid.insert(bad);
                            w.db.hide_blocks(&[bad]);
                            seen.refused += 1;
                        }
                        let tip = w.db.get_tip().point.hash().copied();
                        if let Some(tip) = tip.filter(|at| !w.chain(*at).is_empty()) {
                            if !w.chain(tip).iter().any(|at| invalid.contains(at)) {
                                w.checked_show(tip, &mut seen);
                            }
                        }
                    }
                }
                // A visible block is refused. The caller names it.
                77..=79 => {
                    if let Some(bad) = random.of(&w.visible()) {
                        let first = w.visible().iter().position(|at| *at == bad).unwrap();
                        let before = w.visible();
                        invalid.insert(bad);
                        w.db.hide_blocks(&[bad]);
                        assert_eq!(w.visible(), before[..first]);
                        seen.refused += 1;
                    }
                }
                80..=83 => {
                    let stored: Vec<_> = tips;
                    if let Some(at) = random.of(&stored) {
                        seen.removed += usize::from(w.visible().contains(&at));
                        let gone = w.db.volatile_with_descendants(&[at]);
                        if random.below(2) == 0 {
                            w.db.remove_volatile_blocks_durable(&gone).unwrap();
                        } else {
                            gone.iter().for_each(|at| w.db.remove_volatile_block(at));
                        }
                    }
                }
                84..=93 => {
                    let retain = K as u64 + random.below(3) as u64;
                    // Mostly the selection has settled on the longest chain, and the ledger has
                    // caught up with it.
                    let longest = tips.iter().max_by_key(|at| w.blocks[*at].number);
                    if let Some(longest) = longest.filter(|_| random.below(4) > 0) {
                        w.db.switch_to_fork(longest, true);
                    }
                    let tip = w.db.get_tip().point.hash().copied();
                    if let Some(tip) = tip.filter(|tip| tips.contains(tip)) {
                        if random.below(4) > 0 {
                            w.checked_show(tip, &mut seen);
                        }
                    }
                    // The selection may hold a chain with a gap, which is not copied.
                    if let Ok(n) = w.db.flush_to_immutable_batch_retain(retain, 3) {
                        seen.copied += n;
                    }
                    if let Some(tip) = w.db.get_immutable_tip().point.hash() {
                        let tip = &w.blocks[tip];
                        let parent = w.blocks.get(&tip.parent);
                        let boundary = parent.is_some_and(|p| p.number == tip.number);
                        seen.boundary_tips += usize::from(boundary);
                    }
                }
                _ => {
                    w.db.expire_gc_schedule_for_test();
                    seen.collected += w.db.gc_volatile();
                }
            }
            let what = format!("seed {seed}, step {step}, op {op}");
            w.check(&invalid, &what);
            clients.after_change(&w, &before, &mut asks, &what);
        }
        seen.rolled_back += clients.rolled_back;
        seen.followed += clients.followed;
    }
    println!("{seen:?}");
    let Seen {
        moved,
        dropped,
        not_better,
        refused,
        removed,
        copied,
        boundary_tips,
        collected,
        unreadable,
        rolled_back,
        followed,
    } = seen;
    for (what, n) in [
        ("moved", moved),
        ("dropped", dropped),
        ("not better", not_better),
        ("refused", refused),
        ("removed", removed),
        ("copied", copied as usize),
        ("boundary tips", boundary_tips),
        ("collected", collected),
        ("unreadable", unreadable),
        ("rolled back", rolled_back),
        ("followed", followed),
    ] {
        assert!(n >= 5, "{what} happened {n} times only");
    }
}

/// The real selection pass, with a node around it that refuses some blocks, stops a selection at
/// its cap now and then, and looks at all stored chains later. `refused` names the bad blocks.
struct Selecting {
    w: World,
    refused: HashSet<Hash32>,
    invalid: HashSet<Hash32>,
    settled: bool,
    capped: usize,
    /// Selections that went back to the current chain after `cap` passes.
    given_up: usize,
    switched: usize,
    /// Switches back to the visible chain, which the selection had left.
    returned: usize,
}

impl Selecting {
    fn pass(&mut self, candidates: Candidates) -> AddBlockResult {
        run_selection_pass(&mut self.w.db, candidates, Some(&self.invalid), true, true)
            .unwrap_or(AddBlockResult::StoredAsFork)
    }

    /// The ledger refuses `bad`.
    fn refuse(&mut self, bad: Hash32) {
        self.invalid.insert(bad);
        self.w.db.hide_blocks(&[bad]);
        let parent = self.w.blocks[&bad].parent;
        let to = match self.w.blocks.contains_key(&parent) {
            true => self.w.point(parent),
            false => Point::Origin,
        };
        self.w.db.rollback_to_point(&to).unwrap();
    }

    /// What the node does with the answer of a pass. After `cap` more passes it goes back to its
    /// chain, or, if it `stops`, stays where it is.
    fn follow(
        &mut self,
        mut result: AddBlockResult,
        trigger: Option<Hash32>,
        cap: usize,
        stops: bool,
    ) {
        let mut failed = FailedSwitch {
            trigger,
            ..Default::default()
        };
        loop {
            match result {
                AddBlockResult::AddedAsTip { tip_hash, .. } => {
                    if self.refused.contains(&tip_hash) {
                        self.refuse(tip_hash);
                    }
                    return;
                }
                AddBlockResult::TriggeredFork { apply, .. } => {
                    self.switched += 1;
                    let visible = self.w.visible();
                    let back = visible.last() == apply.last();
                    assert!(back || !failed.given_up, "to {:?}", apply.last());
                    self.returned += usize::from(back);
                    let bad = apply.iter().find(|at| self.refused.contains(*at)).copied();
                    let Some(bad) = bad else {
                        self.settled = true;
                        return;
                    };
                    self.refuse(bad);
                    failed.tried.push(apply);
                    if failed.tried.len() > cap {
                        if stops {
                            self.capped += 1;
                            self.settled = false;
                            return;
                        }
                        self.given_up += usize::from(!failed.given_up);
                        failed.given_up = true;
                    }
                    result = self.pass(Candidates::After(failed.clone()));
                }
                AddBlockResult::StoredAsFork => {
                    self.settled |= trigger.is_none() || !failed.tried.is_empty();
                    return;
                }
                other => panic!("{other:?}"),
            }
        }
    }
}

/// Once a selection has settled, the visible chain ends where the selection and the ledger do.
/// If it did not, it would not later either: a node that makes the only blocks would never go on.
#[test]
fn a_settled_selection_is_visible() {
    let (mut capped, mut given_up, mut switched, mut returned) = (0, 0, 0, 0);
    for seed in 0..200u64 {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) + 7);
        let mut w = World::new();
        w.era = [Era::Conway, Era::Conway, Era::Babbage][seed as usize % 3];
        // Nothing opens the database again.
        w.db.set_volatile_wal_sync_per_write(false);
        let mut node = Selecting {
            w,
            refused: HashSet::new(),
            invalid: HashSet::new(),
            settled: true,
            capped: 0,
            given_up: 0,
            switched: 0,
            returned: 0,
        };
        for step in 0..150 {
            let cap = random.below(3);
            let stops = random.below(2) == 0;
            match random.below(10) {
                0..=6 => {
                    let mut near = node.w.visible();
                    near.drain(..near.len().saturating_sub(4));
                    near.extend(node.w.valid_tips(&node.invalid));
                    let parent = random
                        .of(&near)
                        .or(node.w.db.get_tip().point.hash().copied());
                    let parent = parent.unwrap_or(Hash32::ZERO);
                    let of = node.w.blocks.get(&parent);
                    let (slot, number) = of.map_or((0, 0), |of| (of.slot, of.number));
                    let block = Stored {
                        parent,
                        slot: slot + 1 + random.below(9) as u64,
                        number: number + 1,
                        vrf: random.below(6) as u8,
                        readable: true,
                    };
                    let selected = node.w.db.get_tip().point;
                    let at = hash(node.w.next);
                    node.w.next += 1;
                    let view = view(node.w.era, block.slot, block.number, block.vrf);
                    let (slot, number) = (SlotNo(block.slot), BlockNo(block.number));
                    let bytes = at.as_bytes().to_vec();
                    let db = &mut node.w.db;
                    db.store_block(at, slot, number, parent, bytes, Some(view))
                        .unwrap();
                    assert_eq!(db.get_tip().point, selected, "stored only");
                    node.w.blocks.insert(at, block);
                    if random.below(6) == 0 {
                        node.refused.insert(at);
                    }
                    // Several blocks can wait for the next selection.
                    if random.below(3) > 0 {
                        let result = node.pass(Candidates::Containing(at));
                        node.follow(result, Some(at), cap, stops);
                    }
                }
                7 if node.settled => {
                    let retain = K as u64 + random.below(3) as u64;
                    node.w.copy(retain);
                }
                _ => {
                    let result = node.pass(Candidates::All);
                    node.follow(result, None, cap, stops);
                }
            }
            let what = format!("seed {seed}, step {step}");
            let selected = node.w.db.get_tip().point;
            let shown = node.w.db.show_chain_to(&selected);
            if node.settled {
                assert!(
                    matches!(shown, Shown::Moved | Shown::NothingToDo),
                    "{what}: {shown:?}"
                );
                assert_eq!(node.w.db.visible_tip(), selected, "{what}");
            }
            node.w.check(&node.invalid, &what);
        }
        capped += node.capped;
        given_up += node.given_up;
        switched += node.switched;
        returned += node.returned;
    }
    println!("capped {capped}, given up {given_up}, switched {switched}, returned {returned}");
    assert!(capped >= 50 && given_up >= 50 && switched >= 200 && returned >= 20);
}

/// What the step adds to the time between a block's adoption and its announcement.
/// `cargo test --release -- --ignored --nocapture the_time_of_a_step`
#[test]
#[ignore = "a measurement"]
fn the_time_of_a_step() {
    let mut w = World::new();
    let mut tip = w.child(Hash32::ZERO, 1);
    for _ in 0..10_000 {
        tip = w.child(tip, 1);
    }
    let start = std::time::Instant::now();
    assert_eq!(w.show(tip), Shown::Moved);
    println!("first step, 10001 blocks: {:?}", start.elapsed());
    let mut times = vec![];
    for _ in 0..1_000 {
        tip = w.child(tip, 1);
        let start = std::time::Instant::now();
        assert_eq!(w.show(tip), Shown::Moved);
        times.push(start.elapsed());
    }
    times.sort();
    println!("one block: median {:?}, worst {:?}", times[500], times[999]);
    let fork = w.blocks[&w.blocks[&tip].parent].parent;
    let fork = w.child(fork, 0);
    let mut fork = w.child(fork, 0);
    fork = w.child(fork, 0);
    let start = std::time::Instant::now();
    assert_eq!(w.show(fork), Shown::Moved);
    println!("a switch over 2 blocks: {:?}", start.elapsed());
}

/// How long the ChainDB is locked to show a block, and until when the last of the followers that
/// wait for it has it.
/// `cargo test --release -- --ignored --nocapture the_time_with_many_followers`
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "a measurement"]
async fn the_time_with_many_followers() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    const BLOCKS: usize = 2_000;
    for followers in [0, 1, 10, 100, 1_000] {
        let mut w = World::new();
        let chain = w.chain_of(Hash32::ZERO, BLOCKS, 5);
        let points: Vec<_> = chain.iter().map(|at| w.point(*at)).collect();
        let db = Arc::new(crate::SharedChainDb::new(w.db));
        let told = Arc::new(AtomicUsize::new(0));
        let all = Arc::new(tokio::sync::Notify::new());
        for _ in 0..followers {
            let (db, told, all) = (db.clone(), told.clone(), all.clone());
            let mut at = db.read().await.followers().follow();
            assert!(db.read().await.instruction(&mut at).unwrap().is_some());
            tokio::spawn(async move {
                let mut changes = at.changes();
                loop {
                    changes.borrow_and_update();
                    while db.read().await.instruction(&mut at).unwrap().is_some() {
                        if (told.fetch_add(1, Ordering::SeqCst) + 1) % followers == 0 {
                            all.notify_one();
                        }
                    }
                    if changes.changed().await.is_err() {
                        return;
                    }
                }
            });
        }
        let (mut locked, mut last) = (vec![], vec![]);
        for point in points {
            tokio::time::sleep(std::time::Duration::from_micros(300)).await;
            let start = std::time::Instant::now();
            assert_eq!(db.write().await.show_chain_to(&point), Shown::Moved);
            locked.push(start.elapsed());
            if followers > 0 {
                all.notified().await;
            }
            last.push(start.elapsed());
        }
        for times in [&mut locked, &mut last] {
            times.sort();
        }
        println!(
            "{followers} followers: locked {:?} (99%: {:?}), the last has it after {:?} (99%: {:?})",
            locked[BLOCKS / 2],
            locked[BLOCKS * 99 / 100],
            last[BLOCKS / 2],
            last[BLOCKS * 99 / 100],
        );
    }
}
