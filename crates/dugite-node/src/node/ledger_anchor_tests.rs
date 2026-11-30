//! The ChainSync forecast horizon is anchored on the ledger, never on the ChainDB.
//!
//! Haskell forecasts each header's ledger view from the ledger at the
//! candidate's intersection with the selected chain and blocks at `3k/f` past
//! it (ouroboros-consensus 5.4.0.1 `ChainSync/Client.hs` `checkTime`). Dugite
//! used to re-seed the horizon's tip watch from the ChainDB tip at startup, so
//! a restart over a ChainDB that was ahead of the ledger started the horizon
//! where the previous run's fetching had ended while the ledger had not moved.
//! After replay the node makes the ChainDB agree with the ledger
//! (`settle_chain_db_with_ledger`): the selection is cut back to the ledger
//! tip, never the ledger moved over blocks the replay did not validate, and a
//! ledger below the ImmutableDB tip is caught up over the final blocks or the
//! node halts. The main tests drive the real `Node::run` up to the end of the
//! startup replay (`stop_run_after_replay_for_test`).

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};

use super::era_tag_tests::Harness;

const PV: u64 = 10;

/// The watch value the forecast gate reads, as a peer subscribing now sees it.
fn gate_tip(h: &Harness) -> u64 {
    *h.node.ledger_tip_slot_tx.subscribe().borrow()
}

fn point(p: (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(p.0), p.1)
}

async fn fragment_tip(h: &Harness) -> Option<Hash32> {
    h.node
        .chain_fragment
        .read()
        .await
        .headers()
        .back()
        .map(|b| b.header_hash)
}

/// Through `run`: a ChainDB tip far ahead of the ledger (the stored block does
/// not decode, so the replay stops short of it) does not move the horizon, the
/// selection and the header fragment are cut back to the ledger tip, and the
/// stored block is gone.
#[tokio::test(flavor = "multi_thread")]
async fn run_cuts_a_chaindb_ahead_of_the_ledger_back_to_it() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    // The header of a block the live path had already pushed, whose stored bytes
    // are damaged.
    let cbor = h
        .forge_at(Era::Conway, PV, tip.0 + 1_000_000, 2, tip.1)
        .await;
    let ghost = h.decode(&cbor).expect("decodes");
    {
        let mut db = h.node.chain_db.write().await;
        db.add_block(
            *ghost.hash(),
            SlotNo(tip.0 + 1_000_000),
            BlockNo(2),
            tip.1,
            vec![0xff, 0x00, 0x01],
        )
        .expect("store");
        assert_eq!(
            db.get_tip().point.slot().map(|s| s.0),
            Some(tip.0 + 1_000_000)
        );
    }
    h.node
        .chain_fragment
        .write()
        .await
        .push(ghost.header.clone());
    assert_eq!(fragment_tip(&h).await, Some(*ghost.hash()));

    h.node.stop_run_after_replay_for_test = true;
    h.node.run().await.expect("startup");

    let ledger = point(tip);
    assert_eq!(h.ledger_tip_point().await, ledger);
    assert_eq!(
        gate_tip(&h),
        tip.0,
        "the forecast gate must measure from the ledger tip, not the ChainDB tip"
    );
    assert_eq!(
        h.chain_db_tip_point().await,
        ledger,
        "selection cut to the ledger"
    );
    assert!(!h.node.chain_db.read().await.has_block(ghost.hash()));
    assert_eq!(
        fragment_tip(&h).await,
        Some(tip.1),
        "the header fragment is rolled back with the selection"
    );
}

/// Through `run`: a selection that already ends at the ledger tip is left alone.
#[tokio::test(flavor = "multi_thread")]
async fn run_leaves_a_selection_at_the_ledger_tip_untouched() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    h.node.stop_run_after_replay_for_test = true;
    h.node.run().await.expect("startup");
    assert_eq!(h.chain_db_tip_point().await, point(tip));
    assert!(h.node.chain_db.read().await.has_block(&tip.1));
    assert_eq!(gate_tip(&h), tip.0);
}

/// A VolatileDB block the settle step finds ahead of the ledger is not adopted,
/// even when the ledger would accept it: the normal validated path fetches it
/// again. This one carries a header that fails Praos validation. (The startup
/// replay itself validates the ledger rules only, not headers: #1329.)
#[tokio::test(flavor = "multi_thread")]
async fn a_volatile_block_with_a_bad_header_is_not_adopted_by_the_settle_step() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    let mut bad = None;
    for slot in tip.0 + 1..tip.0 + 400 {
        let cbor = h.forge_at(Era::Conway, PV, slot, 2, tip.1).await;
        let block = h.decode(&cbor).expect("decodes");
        if h.node.validate_peer_header_full(&block).await.is_err() {
            bad = Some((slot, cbor, block));
            break;
        }
    }
    let (slot, cbor, block) = bad.expect("a slot the pool does not lead");
    {
        let mut db = h.node.chain_db.write().await;
        db.add_block(
            *block.hash(),
            SlotNo(slot),
            block.block_number(),
            tip.1,
            cbor,
        )
        .expect("store");
    }

    h.node.settle_chain_db_with_ledger().await;

    let ledger = point(tip);
    assert_eq!(
        h.ledger_tip_point().await,
        ledger,
        "the block was not applied"
    );
    assert_eq!(
        h.chain_db_tip_point().await,
        ledger,
        "and not kept as the tip"
    );
    assert!(!h.node.chain_db.read().await.has_block(block.hash()));
}

/// The ledger's own block must be on the selected chain before the selection is
/// cut: `rollback_to_point` falls back by slot and would cut to another block.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_tip_off_the_selected_chain_leaves_the_selection_alone() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    let ahead = Hash32::from_bytes([0xAA; 32]);
    h.node
        .chain_db
        .write()
        .await
        .add_block(ahead, SlotNo(tip.0 + 50), BlockNo(2), tip.1, vec![0xff])
        .expect("store");
    // The ledger sits on a block of its own at B1's slot.
    h.node.ledger_state.write().await.tip.point =
        Point::Specific(SlotNo(tip.0), Hash32::from_bytes([0xEE; 32]));

    h.node.settle_chain_db_with_ledger().await;

    assert!(
        h.node.chain_db.read().await.has_block(&ahead),
        "nothing was cut"
    );
}

/// Builds a ledger that is BELOW the ImmutableDB tip: blocks B1..B6 applied with
/// k = 2 and flushed, then the ledger put back at B1. Returns the harness and
/// the ImmutableDB tip slot.
async fn ledger_below_the_immutable_tip() -> (Harness, u64) {
    let mut h = Harness::new_with(PV, 2, dugite_storage::StorageConfig::default()).await;
    h.node.volatile_retain_override = Some(2);
    let mut tip = h.bootstrap(Era::Conway, PV).await;
    let at_b1 = h.node.ledger_state.read().await.clone();
    for n in 2..=7 {
        tip = super::startup_replay_tests::extend(&mut h, tip.0 + 1, n, tip.1).await;
        h.node.run_background_maintenance().await;
    }
    let imm = {
        let db = h.node.chain_db.read().await;
        db.get_immutable_tip_point()
            .and_then(|p| p.slot())
            .map(|s| s.0)
            .expect("blocks were flushed")
    };
    h.node.chain_db.write().await.persist().expect("persist");
    *h.node.ledger_state.write().await = at_b1;
    (h, imm)
}

/// A ledger below the ImmutableDB tip is caught up over the final blocks, so the
/// horizon (anchored on the ledger) and the peers' intersection (the ChainDB
/// tip) cannot be 3k/f apart for good.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_below_the_immutable_tip_is_caught_up_over_the_final_blocks() {
    let (h, imm) = ledger_below_the_immutable_tip().await;
    assert!(h.ledger_tip_point().await.slot().map(|s| s.0) < Some(imm));

    h.node.settle_chain_db_with_ledger().await;

    assert!(h.node.ledger_halted().is_none(), "no halt");
    let ledger_slot = h.ledger_tip_point().await.slot().map(|s| s.0);
    assert!(
        ledger_slot >= Some(imm),
        "the ledger reached the immutable tip"
    );
    assert_eq!(gate_tip(&h), ledger_slot.unwrap());
}

/// If the ledger cannot be brought up to the ImmutableDB tip the node halts
/// explicitly instead of parking every header for good.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_that_cannot_reach_the_immutable_tip_halts_the_node() {
    let mut h = Harness::new_with(PV, 2, dugite_storage::StorageConfig::default()).await;
    h.node.volatile_retain_override = Some(2);
    let tip = h.bootstrap(Era::Conway, PV).await;
    // ImmutableDB blocks the ledger cannot apply: their bytes do not decode.
    let mut prev = tip.1;
    for n in 2..=6u64 {
        let hash = Hash32::from_bytes([n as u8; 32]);
        h.node
            .chain_db
            .write()
            .await
            .add_block(hash, SlotNo(tip.0 + n), BlockNo(n), prev, vec![0x80])
            .expect("store");
        prev = hash;
    }
    h.node
        .chain_db
        .write()
        .await
        .flush_to_immutable_batch_retain(2, u64::MAX)
        .expect("flush");
    assert!(h
        .node
        .chain_db
        .read()
        .await
        .get_immutable_tip_point()
        .is_some());

    h.node.settle_chain_db_with_ledger().await;

    assert!(h.node.ledger_halted().is_some(), "the node halts");
}
