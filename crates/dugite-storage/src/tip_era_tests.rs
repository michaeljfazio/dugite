//! The era that picks the chain order is the era of the block's ENVELOPE, as in
//! cardano-node, where a header's type carries it. The protocol version in the
//! header is whatever the producer wrote: a tip that states major 0 or 1 is not a
//! Byron tip, and one that states 2 to 8 does not switch the 5-slot VRF window off.
//!
//! Every block here is a real Praos block, decoded from its bytes and submitted
//! through the real chain selection queue (or read back from a real WAL). The Byron
//! tests use a real main block and boundary blocks built around it.

use crate::chain_db::ChainDB;
use crate::chain_sel_queue::{AddBlockResult, ChainSelHandle};
use crate::praos_fixtures::{restated, Fixture, Spec};
use dugite_consensus::SelectView;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};
use std::sync::Arc;
use tokio::sync::RwLock;

/// Majors a Conway header can state: Byron's 0 and 1, pre-Conway 2 and 8, its own.
const STATED: [u8; 5] = [0, 1, 2, 8, 9];

const SLOT: u32 = 100_000_000;
const HEIGHT: u32 = 4_000_000;

/// The stored parent of the first Praos block of a test. No header may name the
/// all-zero hash as its parent.
fn base() -> Hash32 {
    Hash32::from_bytes([0xee; 32])
}

struct Net {
    _dir: tempfile::TempDir,
    db: Arc<RwLock<ChainDB>>,
    handle: ChainSelHandle,
}

impl Net {
    fn on(dir: tempfile::TempDir) -> Self {
        let db = Arc::new(RwLock::new(ChainDB::open(dir.path()).expect("open")));
        let (handle, runner) = ChainSelHandle::new(Arc::clone(&db));
        tokio::spawn(runner);
        Net {
            _dir: dir,
            db,
            handle,
        }
    }

    fn new() -> Self {
        Self::on(tempfile::tempdir().unwrap())
    }

    /// Submit as the node does: decode the bytes, hand the result to the queue.
    async fn submit(&self, f: &Fixture) -> AddBlockResult {
        let b = dugite_serialization::decode_block_minimal(&f.cbor).unwrap();
        if *b.prev_hash() == base() {
            self.submit_parent_of(f, base()).await;
        }
        self.handle
            .submit_block_with_view(
                *b.hash(),
                b.slot(),
                b.block_number(),
                *b.prev_hash(),
                f.cbor.clone(),
                SelectView::of_block(&b),
            )
            .await
            .expect("runner alive")
    }

    /// Store the parent of `f`; only its place in the chain matters.
    async fn submit_parent_of(&self, f: &Fixture, parent: Hash32) {
        self.handle
            .submit_block(
                parent,
                SlotNo(f.slot - 1),
                BlockNo(f.block_no - 1),
                Hash32::ZERO,
                vec![0],
            )
            .await
            .expect("runner alive");
    }

    async fn tip(&self) -> Hash32 {
        self.db.read().await.get_tip_info().expect("a tip").1
    }
}

fn block(era: Era, parent: Hash32, dh: u32, ds: u32, pool: u8, vrf: u8, major: u8) -> Fixture {
    restated(
        era,
        Spec {
            parent,
            slot: SLOT + ds,
            block_no: HEIGHT + dh,
            pool,
            vrf_first: vrf,
            major,
        },
    )
}

fn root() -> Fixture {
    block(Era::Conway, base(), 0, 0, 1, 0x80, 9)
}

/// A shorter fork is never preferred, however dense it is.
#[tokio::test]
async fn a_shorter_denser_fork_never_wins_whatever_version_our_tip_states() {
    let mut wrong = Vec::new();
    for major in STATED {
        let net = Net::new();
        let r = root();
        let a1 = block(Era::Conway, r.hash, 1, 10, 2, 0x80, 9);
        let a2 = block(Era::Conway, a1.hash, 2, 100, 2, 0x80, major);
        for f in [&r, &a1, &a2] {
            net.submit(f).await;
        }
        assert_eq!(net.tip().await, a2.hash, "our chain is selected first");
        let b1 = block(Era::Conway, r.hash, 1, 5, 3, 0x10, 9);
        let verdict = net.submit(&b1).await;
        if verdict != AddBlockResult::StoredAsFork || net.tip().await != a2.hash {
            wrong.push((major, verdict));
        }
    }
    assert!(wrong.is_empty(), "a shorter chain was selected: {wrong:?}");
}

/// The same with the numbers of a mainnet tip: one block and 40 slots.
#[tokio::test]
async fn an_orphan_one_block_shorter_does_not_replace_a_mainnet_tip_that_states_major_1() {
    let at = |parent, block_no, slot, pool, major| {
        restated(
            Era::Conway,
            Spec {
                parent,
                slot,
                block_no,
                pool,
                vrf_first: 0x80,
                major,
            },
        )
    };
    let r = at(base(), 12_999_998, 169_999_900, 1, 9);
    let a1 = at(r.hash, 12_999_999, 169_999_970, 2, 9);
    let tip = at(a1.hash, 13_000_000, 170_000_000, 2, 1);
    let orphan = at(r.hash, 12_999_999, 169_999_960, 3, 9);
    let net = Net::new();
    for f in [&r, &a1, &tip] {
        net.submit(f).await;
    }
    assert_eq!(net.submit(&orphan).await, AddBlockResult::StoredAsFork);
    assert_eq!(net.tip().await, tip.hash);
}

/// Submit two equally long forks and report whether the second displaced the first.
/// `second_at` is the second tip's slot relative to the first's.
async fn second_wins(first_major: u8, second_major: u8, second_at: i32) -> bool {
    let net = Net::new();
    let r = root();
    let a = block(Era::Conway, r.hash, 1, 50, 2, 0x80, first_major);
    let ds = (50 + second_at) as u32;
    let b = block(Era::Conway, r.hash, 1, ds, 3, 0x10, second_major);
    net.submit(&r).await;
    net.submit(&a).await;
    assert_eq!(net.tip().await, a.hash);
    let switched = matches!(net.submit(&b).await, AddBlockResult::TriggeredFork { .. });
    assert_eq!(net.tip().await, if switched { b.hash } else { a.hash });
    switched
}

/// `RestrictedVRFTiebreaker 5`: a lower VRF output wins up to 5 slots away, in
/// both directions, and not at 6.
#[tokio::test]
async fn a_lower_vrf_wins_only_within_five_slots_whatever_version_a_tip_states() {
    let mut wrong = Vec::new();
    for major in STATED {
        for (ours, theirs) in [(major, 9), (9, major), (major, major)] {
            for at in [-40i32, -6, -5, -1, 1, 5, 6, 40] {
                let expected = at.abs() <= 5;
                if second_wins(ours, theirs, at).await != expected {
                    wrong.push((ours, theirs, at, expected));
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "(our major, their major, slot distance, should switch): {wrong:?}"
    );
}

/// The choice among several candidates (after a failed switch) ranks them by VRF
/// output, whatever version the candidates state.
#[tokio::test]
async fn candidates_are_ranked_by_vrf_whatever_version_they_state() {
    let mut wrong = Vec::new();
    for major in STATED {
        // The lower VRF output is in the earlier block, then in the later one.
        for (first_vrf, second_vrf) in [(0x10, 0x80), (0x80, 0x10)] {
            let net = Net::new();
            let r = root();
            let a = block(Era::Conway, r.hash, 1, 50, 2, first_vrf, major);
            let b = block(Era::Conway, r.hash, 1, 53, 3, second_vrf, major);
            for f in [&r, &a, &b] {
                net.submit(f).await;
            }
            net.db
                .write()
                .await
                .rollback_to_point(&Point::Specific(SlotNo(r.slot), r.hash))
                .unwrap();
            net.handle
                .reselect_after_failed_fork(crate::FailedSwitch::default())
                .await;
            let best = if first_vrf < second_vrf { &a } else { &b };
            if net.tip().await != best.hash {
                wrong.push((major, first_vrf, second_vrf));
            }
        }
    }
    assert!(wrong.is_empty(), "(major, first VRF, second): {wrong:?}");
}

/// Store blocks, and the parent of the first, without selecting among them. Then
/// open the database again.
fn reopened_with(blocks: &[&Fixture]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut db = ChainDB::open(dir.path()).unwrap();
    let first = dugite_serialization::decode_block_minimal(&blocks[0].cbor).unwrap();
    let slot = blocks.iter().map(|f| f.slot).min().unwrap() - 1;
    db.add_block(
        *first.prev_hash(),
        SlotNo(slot),
        BlockNo(blocks[0].block_no - 1),
        Hash32::ZERO,
        vec![0],
    )
    .unwrap();
    for f in blocks {
        let b = dugite_serialization::decode_block_minimal(&f.cbor).unwrap();
        db.add_block(
            f.hash,
            SlotNo(f.slot),
            BlockNo(f.block_no),
            *b.prev_hash(),
            f.cbor.clone(),
        )
        .unwrap();
    }
    drop(db);
    dir
}

/// At a restart nothing is cached and the tips are decoded from the stored bytes:
/// the longest chain, then the lower VRF output at any distance.
#[tokio::test]
async fn a_restart_ranks_tips_whatever_version_they_state() {
    let mut wrong = Vec::new();
    for major in STATED {
        for (ours, theirs) in [(major, 9), (9, major), (major, major)] {
            for at in [44u32, 53, 90] {
                let r = root();
                let a = block(Era::Conway, r.hash, 1, 50, 2, 0x80, ours);
                let b = block(Era::Conway, r.hash, 1, at, 3, 0x10, theirs);
                let net = Net::on(reopened_with(&[&r, &a, &b]));
                if net.tip().await != b.hash {
                    wrong.push(("lower VRF", ours, theirs, at));
                }
                // The other output lower: whichever hash is smaller, one of the
                // two cases cannot be decided by enumeration order.
                let a = block(Era::Conway, r.hash, 1, 50, 2, 0x08, ours);
                let net = Net::on(reopened_with(&[&r, &a, &b]));
                if net.tip().await != a.hash {
                    wrong.push(("lower VRF, first", ours, theirs, at));
                }
            }
        }
        let r = root();
        let a1 = block(Era::Conway, r.hash, 1, 10, 2, 0x80, 9);
        let a2 = block(Era::Conway, a1.hash, 2, 100, 2, 0x80, major);
        let b1 = block(Era::Conway, r.hash, 1, 5, 3, 0x10, 9);
        let net = Net::on(reopened_with(&[&r, &a1, &a2, &b1]));
        if net.tip().await != a2.hash {
            wrong.push(("shorter", major, 9, 5));
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// The first block to arrive after a restart is compared with a tip that was only
/// read from disk: the same rules hold.
#[tokio::test]
async fn a_tip_read_from_disk_is_compared_like_any_other() {
    let mut wrong = Vec::new();
    for major in STATED {
        for at in [-6i32, -5, 5, 6] {
            let r = root();
            let a = block(Era::Conway, r.hash, 1, 50, 2, 0x80, major);
            let net = Net::on(reopened_with(&[&r, &a]));
            assert_eq!(net.tip().await, a.hash);
            let b = block(Era::Conway, r.hash, 1, (50 + at) as u32, 3, 0x10, 9);
            net.submit(&b).await;
            let expected = at.abs() <= 5;
            if (net.tip().await == b.hash) != expected {
                wrong.push((major, at, expected));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "(major, distance, should switch): {wrong:?}"
    );
}

/// Bytes that do not decode give no view. Such a tip never wins a tie: at a
/// restart the tip that decodes is taken, whichever is enumerated first, and a
/// tip we already have stays. A longer chain still wins by its stored length.
#[tokio::test]
async fn a_tip_that_does_not_decode_never_wins_a_tie() {
    let r = root();
    let good = block(Era::Conway, r.hash, 1, 50, 2, 0x80, 9);
    assert!(good.hash > Hash32::from_bytes([1; 32]) && good.hash < Hash32::from_bytes([0xff; 32]));
    for bad_hash in [Hash32::from_bytes([1; 32]), Hash32::from_bytes([0xff; 32])] {
        let store_bad = |db: &mut ChainDB, block_no: u64| {
            db.add_block(
                bad_hash,
                SlotNo(good.slot),
                BlockNo(block_no),
                r.hash,
                vec![0],
            )
            .unwrap()
        };
        let dir = reopened_with(&[&r, &good]);
        let mut db = ChainDB::open(dir.path()).unwrap();
        store_bad(&mut db, good.block_no);
        drop(db);
        let net = Net::on(dir);
        assert_eq!(net.tip().await, good.hash, "at a restart");

        // Ours does not decode: a new block of the same length does not replace it.
        let dir = reopened_with(&[&r]);
        let mut db = ChainDB::open(dir.path()).unwrap();
        assert!(store_bad(&mut db, good.block_no));
        drop(db);
        let net = Net::on(dir);
        assert_eq!(net.submit(&good).await, AddBlockResult::StoredAsFork);
        assert_eq!(net.tip().await, bad_hash);
        let next = block(Era::Conway, good.hash, 2, 60, 2, 0x80, 9);
        net.submit(&next).await;
        assert_eq!(net.tip().await, next.hash, "a longer chain replaces it");
    }
}

/// A Byron epoch boundary block.
fn boundary(parent: Hash32, epoch: u32, block_no: u32) -> Fixture {
    // [0, [[magic, prev, proof, [epoch, [number]], [{}]], [], [{}]]]
    let mut cbor = vec![0x82, 0x00, 0x83, 0x85, 0x01, 0x58, 0x20];
    cbor.extend(parent.as_bytes());
    cbor.extend([0x58, 0x20]);
    cbor.extend([0x22; 32]);
    cbor.extend([0x82, 0x1a]);
    cbor.extend(epoch.to_be_bytes());
    cbor.extend([0x81, 0x1a]);
    cbor.extend(block_no.to_be_bytes());
    cbor.extend([0x81, 0xa0, 0x80, 0x81, 0xa0]);
    fixture(cbor)
}

fn unhex(hex: &str) -> Vec<u8> {
    let hex = hex.trim();
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

fn fixture(cbor: Vec<u8>) -> Fixture {
    let b = dugite_serialization::decode_block_minimal(&cbor).expect("decodes");
    Fixture {
        hash: *b.hash(),
        slot: b.slot().0,
        block_no: b.block_number().0,
        cbor,
        vrf: vec![],
    }
}

/// Byron chains are compared by length too, not by density.
#[tokio::test]
async fn a_shorter_denser_byron_fork_never_wins() {
    let r = boundary(Hash32::ZERO, 100, 1_000_000);
    let a1 = boundary(r.hash, 101, 1_000_001);
    let a2 = boundary(a1.hash, 200, 1_000_002);
    let b1 = boundary(r.hash, 101, 1_000_001 - 1);
    let net = Net::new();
    for f in [&r, &a1, &a2] {
        net.submit(f).await;
    }
    assert_eq!(net.tip().await, a2.hash);
    assert_eq!(net.submit(&b1).await, AddBlockResult::StoredAsFork);
    assert_eq!(net.tip().await, a2.hash);
}

/// `PBftTiebreakerView`: at one block number a boundary block beats a main block,
/// whichever is there first, live and at a restart.
#[tokio::test]
async fn a_byron_boundary_block_wins_over_a_main_block_of_the_same_number() {
    let hex =
        include_str!("../../dugite-serialization/tests/fixtures/byron_blocks/pallas_byron1.hex");
    let main = fixture(unhex(hex));
    let decoded = dugite_serialization::decode_block_minimal(&main.cbor).unwrap();
    let parent = *decoded.prev_hash();
    let ebb = boundary(parent, (main.slot / 21600) as u32 + 1, main.block_no as u32);
    assert_eq!(ebb.block_no, main.block_no);

    for order in [[&main, &ebb], [&ebb, &main]] {
        let net = Net::new();
        net.submit_parent_of(&main, parent).await;
        for f in order {
            net.submit(f).await;
        }
        assert_eq!(net.tip().await, ebb.hash, "live");

        let net = Net::on(reopened_with(&order));
        assert_eq!(net.tip().await, ebb.hash, "after a restart");
    }
}

/// Two tips of equal length, ours at slot 50 and theirs with a lower VRF output
/// around it, with every pair of stated versions: the cases where we do not do what
/// `window` (whether the 5-slot limit applies) asks for.
async fn wrong_choices(ours: Era, theirs: Era, window: bool) -> Vec<(u8, u8, u32)> {
    let mut wrong = Vec::new();
    for our_major in [2u8, 8, 9, 11] {
        for their_major in [2u8, 8, 9, 11] {
            for at in [30u32, 44, 45, 55, 56, 70] {
                let net = Net::new();
                let r = block(Era::Babbage, base(), 0, 0, 1, 0x80, 8);
                let a = block(ours, r.hash, 1, 50, 2, 0x80, our_major);
                let b = block(theirs, r.hash, 1, at, 3, 0x10, their_major);
                for f in [&r, &a, &b] {
                    net.submit(f).await;
                }
                let stays = window && at.abs_diff(50) > 5;
                if net.tip().await != if stays { a.hash } else { b.hash } {
                    wrong.push((our_major, their_major, at));
                }
            }
        }
    }
    wrong
}

/// Babbage has no limit. A Babbage block of cardano-node 11.2.4 states the version
/// its node supports, 9 or more, and must not get Conway's limit for it.
#[tokio::test]
async fn a_babbage_tip_has_no_slot_limit_whatever_version_it_states() {
    let wrong = wrong_choices(Era::Babbage, Era::Babbage, false).await;
    assert!(wrong.is_empty(), "(ours, theirs, slot): {wrong:?}");
}

/// Between two eras the rule of the LATER one holds, also when our tip is the
/// earlier one.
#[tokio::test]
async fn a_conway_candidate_brings_its_slot_limit_against_a_babbage_tip() {
    let wrong = wrong_choices(Era::Babbage, Era::Conway, true).await;
    assert!(wrong.is_empty(), "(ours, theirs, slot): {wrong:?}");
}

/// The same with our tip in the later era.
#[tokio::test]
async fn a_conway_tip_keeps_its_slot_limit_against_a_babbage_candidate() {
    let wrong = wrong_choices(Era::Conway, Era::Babbage, true).await;
    assert!(wrong.is_empty(), "(ours, theirs, slot): {wrong:?}");
}

/// Byron against a later era at one block number: our chain stays, whichever it
/// is. A Byron tip has no VRF output, which must not count as the lowest one.
#[tokio::test]
async fn byron_and_shelley_tips_of_equal_length_do_not_displace_each_other() {
    let hex = include_str!("../../dugite-serialization/tests/test_vectors/shelley.hex");
    let shelley = fixture(unhex(hex));
    let decoded = dugite_serialization::decode_block_minimal(&shelley.cbor).unwrap();
    assert_eq!(decoded.era, Era::Shelley);
    let parent = *decoded.prev_hash();
    let byron = boundary(
        parent,
        (shelley.slot / 21600) as u32 + 1,
        shelley.block_no as u32,
    );
    for (ours, theirs) in [(&shelley, &byron), (&byron, &shelley)] {
        let net = Net::new();
        net.submit_parent_of(&shelley, parent).await;
        net.submit(ours).await;
        assert_eq!(net.tip().await, ours.hash);
        assert_eq!(net.submit(theirs).await, AddBlockResult::StoredAsFork);
        assert_eq!(net.tip().await, ours.hash);
    }
}

/// `comparePraos`, case `(True, EQ, True, _)`: one issuer, one slot, one issue
/// number, and the lower VRF output wins.
#[tokio::test]
async fn equal_issue_numbers_leave_the_choice_to_the_vrf_output() {
    for (first, second, second_wins) in [(0x80, 0x10, true), (0x10, 0x80, false)] {
        let net = Net::new();
        let r = root();
        let a = block(Era::Conway, r.hash, 1, 50, 2, first, 9);
        let b = block(Era::Conway, r.hash, 1, 50, 2, second, 9);
        for f in [&r, &a, &b] {
            net.submit(f).await;
        }
        let expected = if second_wins { &b } else { &a };
        assert_eq!(net.tip().await, expected.hash);
    }
}
