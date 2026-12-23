//! A block further than 3k/f slots from its parent is not invalid.
//!
//! `OutsideForecastRange` says that a ledger view cannot be had yet. Haskell meets
//! it in the ChainSync client, which waits (`header_wait_tests`), and in the forge,
//! which makes no block (`forge_gate_tests`). Its chain selection has the state at
//! the parent and ticks it to the block's slot, however far that is
//! (ouroboros-consensus 5.5.0.0 `Ledger/Extended.hs`), so such a block is judged by
//! the same rules as every other one. These tests put one before the two places
//! that judge a block here: the apply of a fetched block, and a fork's replay.
//!
//! A block two or more epochs after its parent is refused all the same: our nonce for
//! it is the parent's, not cardano-node's.

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use dugite_consensus::ConsensusError;

use super::era_tag_tests::{Harness, EPOCH_LENGTH};

const PV: u64 = 10;
const K: u64 = 10;
/// 3k/f with f = 1/2, less than an epoch as on the public networks.
const STABILITY_WINDOW: u64 = 60;

async fn harness() -> Harness {
    let h = Harness::new_with(PV, K, dugite_storage::StorageConfig::default()).await;
    assert_eq!(
        dugite_consensus::stability_window_slots(
            h.node.consensus.security_param,
            h.node.consensus.active_slot_coeff_rational,
        ),
        STABILITY_WINDOW
    );
    h
}

/// The first slot past the forecast range of a tip at `tip`.
fn past_the_range(tip: u64) -> u64 {
    tip + 1 + STABILITY_WINDOW
}

async fn assert_nobody_blamed(h: &mut Harness, hash: &Hash32) {
    assert!(!h.is_marked_invalid(hash).await, "not marked invalid");
    assert!(h.peer_rx.try_recv().is_err(), "no peer is reported");
    assert_eq!(h.header_failures(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_block_past_the_forecast_range_of_its_parent_is_applied() {
    let mut h = harness().await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let first = past_the_range(a.0);
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, first, first + 30, 2, a.1)
        .await;

    let b = h.deliver(&cbor).await;

    assert_nobody_blamed(&mut h, b.hash()).await;
    let tip = Point::Specific(SlotNo(slot), *b.hash());
    assert_eq!(h.ledger_tip_point().await, tip);
    assert_eq!(h.chain_db_tip_point().await, tip);

    // And the chain goes on from it.
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, slot + 1, slot + 40, 3, *b.hash())
        .await;
    let c = h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot), *c.hash())
    );
}

/// The longer fork A -> B -> C, where B lies past the range of A, wins over
/// A -> X. Its replay judges B from the state at A.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_with_such_a_gap_is_replayed() {
    let mut h = harness().await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let first = past_the_range(a.0);
    let (b_slot, b_cbor) = h
        .honest_leader_block(Era::Conway, PV, first, first + 20, 2, a.1)
        .await;
    let b = h.decode(&b_cbor).unwrap();
    let (c_slot, c_cbor) = h
        .honest_leader_block(Era::Conway, PV, b_slot + 1, b_slot + 20, 3, *b.hash())
        .await;
    let (x_slot, x_cbor) = h
        .honest_leader_block(Era::Conway, PV, a.0 + 1, a.0 + 30, 2, a.1)
        .await;
    let x = h.deliver(&x_cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(x_slot), *x.hash())
    );

    h.deliver(&b_cbor).await;
    let c = h.deliver(&c_cbor).await;

    assert_nobody_blamed(&mut h, b.hash()).await;
    let tip = Point::Specific(SlotNo(c_slot), *c.hash());
    assert_eq!(h.ledger_tip_point().await, tip);
    assert_eq!(h.chain_db_tip_point().await, tip);
}

/// The first slot of the epoch `epochs` after that of `slot`.
fn epochs_after(slot: u64, epochs: u64) -> u64 {
    (slot / EPOCH_LENGTH + epochs) * EPOCH_LENGTH
}

/// A block two epochs after its parent, made with the nonce of the parent's epoch,
/// which is the nonce we would check it against. cardano-node refuses it.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_two_epochs_after_its_parent_is_refused() {
    let mut h = harness().await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let before = h.ledger_tip_point().await;
    let first = epochs_after(a.0, 2);
    // Whether the pool leads the slot or not.
    for slot in first..first + 30 {
        let cbor = h.forge_at(Era::Conway, PV, slot, 2, a.1).await;
        let block = h.decode(&cbor).unwrap();
        let verdict = h.node.validate_peer_header_full(&block).await;
        assert!(
            matches!(verdict, Err(ConsensusError::OutsideForecast(_))),
            "slot {slot}: {verdict:?}"
        );
    }
    // The last slot of the next epoch is still judged by the other rules only.
    let cbor = h.forge_at(Era::Conway, PV, first - 1, 2, a.1).await;
    let block = h.decode(&cbor).unwrap();
    let verdict = h.node.validate_peer_header_full(&block).await;
    assert!(
        !matches!(verdict, Err(ConsensusError::OutsideForecast(_))),
        "{verdict:?}"
    );

    let cbor = h.forge_at(Era::Conway, PV, first, 2, a.1).await;
    let refused = h.deliver(&cbor).await;
    assert_eq!(h.ledger_tip_point().await, before);
    assert!(h.is_marked_invalid(refused.hash()).await);
    assert!(h.peer_rx.try_recv().is_ok(), "the peer is reported");
}

/// The same block in a longer fork: the fork is not adopted.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_with_a_gap_of_two_epochs_is_not_adopted() {
    let mut h = harness().await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let first = epochs_after(a.0, 2);
    let b_cbor = h.forge_at(Era::Conway, PV, first, 2, a.1).await;
    let b = h.decode(&b_cbor).unwrap();
    let c_cbor = h.forge_at(Era::Conway, PV, first + 1, 3, *b.hash()).await;
    let (x_slot, x_cbor) = h
        .honest_leader_block(Era::Conway, PV, a.0 + 1, a.0 + 30, 2, a.1)
        .await;
    let x = h.deliver(&x_cbor).await;
    let ours = Point::Specific(SlotNo(x_slot), *x.hash());
    assert_eq!(h.ledger_tip_point().await, ours);

    h.deliver(&b_cbor).await;
    h.deliver(&c_cbor).await;

    assert_eq!(h.ledger_tip_point().await, ours);
    assert_eq!(h.chain_db_tip_point().await, ours);
    assert!(h.is_marked_invalid(b.hash()).await);
}
