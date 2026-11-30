//! The ChainSync forecast horizon is anchored on the ledger, never on the ChainDB.
//!
//! Haskell forecasts each header's ledger view from the ledger at the
//! candidate's intersection with the selected chain and blocks at `3k/f` past
//! it (ouroboros-consensus 5.4.0.1 `ChainSync/Client.hs` `checkTime`). Dugite
//! used to re-seed the horizon's tip watch from the ChainDB tip at startup, so
//! a restart over a ChainDB that was ahead of the ledger started the horizon
//! where the previous run's fetching had ended while the ledger had not moved.
//! These tests drive the post-replay step the node runs before any peer
//! connects: the selected chain is cut back to the ledger tip, and the ledger
//! is never moved over blocks the replay did not validate.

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

/// A ChainDB tip far ahead of the ledger does not move the horizon, and the
/// stored block is not kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_chaindb_ahead_of_the_ledger_does_not_move_the_horizon() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    let ahead_slot = tip.0 + 1_000_000;
    let ahead = Hash32::from_bytes([0xAA; 32]);
    {
        let mut db = h.node.chain_db.write().await;
        db.add_block(
            ahead,
            SlotNo(ahead_slot),
            BlockNo(2),
            tip.1,
            vec![0xff, 0x00, 0x01],
        )
        .expect("store");
        assert_eq!(db.get_tip().point.slot().map(|s| s.0), Some(ahead_slot));
    }

    h.node.truncate_chain_db_to_ledger_tip().await;

    let ledger = Point::Specific(SlotNo(tip.0), tip.1);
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
    assert!(!h.node.chain_db.read().await.has_block(&ahead));
}

/// A VolatileDB block the replay did not apply is not adopted at startup, even
/// when the ledger would accept it: the normal validated path fetches it again.
/// This one carries a header that fails Praos validation (not the slot leader's).
#[tokio::test(flavor = "multi_thread")]
async fn a_volatile_block_with_a_bad_header_is_not_adopted_at_startup() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    // A slot where the pool is NOT elected: the header fails full validation,
    // the (empty) body is fine for the ledger.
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
        assert_eq!(db.get_tip().point.slot().map(|s| s.0), Some(slot));
    }

    h.node.truncate_chain_db_to_ledger_tip().await;

    let ledger = Point::Specific(SlotNo(tip.0), tip.1);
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
    assert_eq!(gate_tip(&h), tip.0);
}

/// A selection that already ends at the ledger tip is left alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_selection_at_the_ledger_tip_is_untouched() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    h.node.truncate_chain_db_to_ledger_tip().await;
    let ledger = Point::Specific(SlotNo(tip.0), tip.1);
    assert_eq!(h.chain_db_tip_point().await, ledger);
    assert!(h.node.chain_db.read().await.has_block(&tip.1));
    assert_eq!(gate_tip(&h), tip.0);
}
