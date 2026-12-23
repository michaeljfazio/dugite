//! The governance gauges while the node catches up: refreshed at every epoch boundary, not at
//! every block.

use std::sync::atomic::Ordering;

use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;

use super::era_tag_tests::{Harness, EPOCH_LENGTH};
use super::forge_sequence_tests::register_drep;

const PV: u64 = 10;

/// Apply the next block, the first that the pool can make from slot `from` on.
async fn next_block(h: &mut Harness, from: u64, number: u64, parent: Hash32) -> (u64, Hash32) {
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, from, from + 90, number, parent)
        .await;
    let hash = *h.deliver(&cbor).await.hash();
    assert_eq!(h.ledger_tip_point().await.hash(), Some(&hash), "applied");
    (slot, hash)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_epoch_boundary_in_catch_up_refreshes_the_governance_gauges() {
    let mut h = Harness::new(PV).await;
    let (slot, hash) = h.bootstrap(Era::Conway, PV).await;
    register_drep(&mut *h.node.ledger_state.write().await);
    h.node.wall_clock_slot_for_test = Some(10_000_000);
    let dreps = |h: &Harness| h.node.metrics.drep_count.load(Ordering::Relaxed);

    let (slot, hash) = next_block(&mut h, slot + 1, 2, hash).await;
    assert!(slot < EPOCH_LENGTH);
    assert_eq!(dreps(&h), 0, "control: catching up, within an epoch");

    let (slot, hash) = next_block(&mut h, EPOCH_LENGTH, 3, hash).await;
    assert_eq!(h.ledger_epoch().await, 1);
    assert_eq!(dreps(&h), 1);

    // Only the boundary does: the governance state is not walked for every block.
    h.node.metrics.drep_count.store(0, Ordering::Relaxed);
    next_block(&mut h, slot + 1, 4, hash).await;
    assert_eq!(h.ledger_epoch().await, 1);
    assert_eq!(dreps(&h), 0);
}
