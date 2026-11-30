//! The ledger-behind-the-rollback-target replay (the "gap bridge" in
//! `handle_rollback_inner`) applies VolatileDB blocks with full validation.
//!
//! A VolatileDB block is stored before the ledger applies it, so the bridge can
//! meet a block that a peer sent, that the ledger never accepted. Haskell
//! applies a block it has not applied before with `ValidateAll`; only a block
//! re-applied from its own ImmutableDB uses `ValidateNone`
//! (ouroboros-consensus `Ledger/Abstract.hs`). These tests drive the real
//! entry point, `handle_ledger_rollback`, on a node whose ChainDB holds blocks
//! the ledger has not applied.

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::Transaction;

use super::body_binding_tests::{forge_with, missing_input_spend};
use super::era_tag_tests::Harness;

const PV: u64 = 10;

/// A node with one applied block, and a block at the next leader slot that
/// carries `txs`, stored in the VolatileDB but NOT applied by the ledger.
/// Returns the harness, the applied tip and the stored block's `(slot, hash)`.
async fn ledger_behind_by_one(txs: Vec<Transaction>) -> (Harness, (u64, Hash32), (u64, Hash32)) {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    // The slot where the pool leads, so the forged header is honest.
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, tip.0 + 1, tip.0 + 200, 2, tip.1)
        .await;
    let cbor = forge_with(&mut h, slot, 2, tip.1, txs).await;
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
        assert!(
            db.get_volatile_block_meta(block.hash()).is_some(),
            "the block is a VolatileDB block"
        );
        let next = db
            .get_next_block_after_point(SlotNo(tip.0), &tip.1)
            .expect("read")
            .expect("the bridge sees the stored block");
        assert_eq!(next.1, *block.hash());
    }
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(tip.0), tip.1),
        "the ledger has not applied the stored block"
    );
    (h, tip, (slot, *block.hash()))
}

/// Control: an honest stored block is bridged, under full validation.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_applies_an_honest_volatile_block() {
    let (h, _tip, stored) = ledger_behind_by_one(vec![]).await;
    let target = Point::Specific(SlotNo(stored.0), stored.1);
    assert!(h.node.handle_ledger_rollback(&target).await);
    assert_eq!(h.ledger_tip_point().await, target);
    let seq_tip = h.node.ledger_seq.read().await.tip_point();
    assert_eq!(seq_tip, target, "the LedgerSeq follows the bridged ledger");
}

/// A stored block whose transaction the ledger rejects is not applied: the
/// bridge stops at the last accepted block, reports the target as not
/// reached, and leaves the ledger exactly as it was.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_does_not_apply_a_volatile_block_the_ledger_rejects() {
    let (h, tip, stored) = ledger_behind_by_one(vec![missing_input_spend()]).await;
    let parent = Point::Specific(SlotNo(tip.0), tip.1);
    let target = Point::Specific(SlotNo(stored.0), stored.1);

    let reached = h.node.handle_ledger_rollback(&target).await;

    assert_eq!(
        h.ledger_tip_point().await,
        parent,
        "an invalid block must not reach the ledger"
    );
    assert!(!reached, "the rollback target was not reached");
    let seq_tip = h.node.ledger_seq.read().await.tip_point();
    assert_eq!(seq_tip, parent, "the LedgerSeq describes the ledger tip");
}
