//! The ChainSync forecast horizon is anchored on the ledger, never on the ChainDB.
//!
//! Haskell forecasts each header's ledger view from the ledger at the
//! candidate's intersection with the selected chain and blocks at `3k/f` past
//! it (ouroboros-consensus 5.4.0.1 `ChainSync/Client.hs` `checkTime`). Dugite
//! used to re-seed the horizon's tip watch from the ChainDB tip at startup, so
//! a restart over a ChainDB that was ahead of the ledger started the horizon
//! where the previous run's fetching had ended while the ledger had not moved.
//! These tests drive the post-replay step the node runs before any peer
//! connects.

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

/// A ledger that cannot reach the stored block (its bytes do not decode) while
/// the ChainDB tip is far ahead: the horizon stays on the ledger tip.
#[tokio::test(flavor = "multi_thread")]
async fn a_chaindb_ahead_of_a_stuck_ledger_does_not_move_the_horizon() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    let ahead_slot = tip.0 + 1_000_000;
    {
        let mut db = h.node.chain_db.write().await;
        db.add_block(
            Hash32::from_bytes([0xAA; 32]),
            SlotNo(ahead_slot),
            BlockNo(2),
            tip.1,
            vec![0xff, 0x00, 0x01],
        )
        .expect("store");
        assert_eq!(
            db.get_tip().point.slot().map(|s| s.0),
            Some(ahead_slot),
            "the ChainDB tip is the stored block"
        );
    }

    h.node.catch_ledger_up_to_chain_db().await;

    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(tip.0), tip.1),
        "the ledger could not apply the stored block"
    );
    assert_eq!(
        gate_tip(&h),
        tip.0,
        "the forecast gate must measure from the ledger tip, not the ChainDB tip"
    );
}

/// A ledger that is merely behind is brought up to the ChainDB tip, and the
/// gate then follows it.
#[tokio::test(flavor = "multi_thread")]
async fn a_chaindb_ahead_of_a_healthy_ledger_is_caught_up() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, tip.0 + 1, tip.0 + 200, 2, tip.1)
        .await;
    let block = h.decode(&cbor).expect("decodes");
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
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(tip.0), tip.1)
    );

    h.node.catch_ledger_up_to_chain_db().await;

    let reached = Point::Specific(SlotNo(slot), *block.hash());
    assert_eq!(h.ledger_tip_point().await, reached);
    assert_eq!(gate_tip(&h), slot, "the gate follows the ledger");
}
