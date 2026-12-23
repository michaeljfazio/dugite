//! A block at a checkpointed number must have the checkpoint's hash.
//!
//! Haskell `validateIfCheckpoint` (ouroboros-consensus 5.5.0.0
//! `HeaderValidation.hs` L431-440), called from `validateEnvelope` (L387) after
//! the block-number, slot and prev-hash checks and before
//! `additionalEnvelopeChecks` (where the era is compared). `validateHeader` runs
//! it on every header the ChainSync client receives and on every block chain
//! selection applies for the first time, the node's own included.
//!
//! These drive the real node. The ChainSync client's side is in
//! `connection_lifecycle.rs` (`byron_intake_tests`, `forecast_horizon_intake_tests`),
//! and `DUGITE_TRUSTED_CATCHUP`'s in `stored_header_tests.rs`.

use dugite_consensus::ConsensusError;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use super::block_no_tests::{preprod_byron_era, preprod_harness};
use super::body_binding_tests::restarted_with_stored_copy;
use super::connection_lifecycle::PeerFailureKind;
use super::era_tag_tests::{retag, Harness};

const PV: u64 = 10;

/// A hash no block has.
fn other() -> Hash32 {
    Hash32::from_bytes([0xcc; 32])
}

fn point(p: (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(p.0), p.1)
}

fn checkpoint(h: &mut Harness, block_no: u64, hash: Hash32) {
    h.node
        .consensus
        .set_checkpoints([(block_no, hash)].into_iter().collect());
}

fn assert_mismatch(r: Result<(), ConsensusError>, at: u64, want: Hash32, have: Hash32) {
    match r {
        Err(ConsensusError::CheckpointMismatch {
            block_no,
            expected,
            got,
        }) => assert_eq!((block_no, expected, got), (at, want, have)),
        other => panic!("expected CheckpointMismatch at {at}, got {other:?}"),
    }
}

/// A valid peer block that is not the checkpointed one is refused, its hash is
/// recorded invalid and its peer reported; the checkpointed block then applies.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_block_that_contradicts_a_checkpoint_is_rejected() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    // Two valid successors of `a`, at different slots.
    let (slot, first) = h
        .honest_leader_block(Era::Conway, PV, a.0 + 1, a.0 + 200, 2, a.1)
        .await;
    let (_, second) = h
        .honest_leader_block(Era::Conway, PV, slot + 1, slot + 200, 2, a.1)
        .await;
    let (bad, good) = (h.decode(&first).unwrap(), h.decode(&second).unwrap());
    assert_eq!(bad.block_number().0, 1);
    h.node
        .validate_peer_header_full(&bad)
        .await
        .expect("control: only the checkpoint is wrong with it");

    checkpoint(&mut h, 1, *good.hash());
    assert_mismatch(
        h.node.validate_peer_header_full(&bad).await,
        1,
        *good.hash(),
        *bad.hash(),
    );
    h.deliver(&first).await;
    assert_eq!(h.ledger_tip_point().await, point(a));
    assert_eq!(h.chain_db_tip_point().await, point(a));
    assert!(h.is_marked_invalid(bad.hash()).await);
    let (_, kind) = h.peer_rx.try_recv().expect("the serving peer is reported");
    assert_eq!(
        kind,
        PeerFailureKind::ProtocolFault(super::peer_connection::ConnectionNumber::NONE)
    );

    h.deliver(&second).await;
    assert_eq!(
        h.ledger_tip_point().await,
        point((good.slot().0, *good.hash()))
    );
}

/// Haskell's order: block number, then checkpoint, then era.
#[tokio::test(flavor = "multi_thread")]
async fn the_checkpoint_is_checked_after_the_block_number_and_before_the_era() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, a.0 + 1, a.0 + 200, 2, a.1)
        .await;
    let retagged = h.decode(&retag(&cbor, 6)).unwrap();
    // Position 4 is wire number 3; the tip's successor is 1.
    let skipped = h.forge_at(Era::Conway, PV, slot, 4, a.1).await;
    let skipped = h.decode(&skipped).unwrap();
    h.node
        .consensus
        .set_checkpoints([(1, other()), (3, other())].into_iter().collect());

    assert_mismatch(
        h.node.validate_peer_header_full(&retagged).await,
        1,
        other(),
        *retagged.hash(),
    );
    assert!(matches!(
        h.node.validate_peer_header_full(&skipped).await,
        Err(ConsensusError::UnexpectedBlockNo {
            expected: 1,
            actual: 3
        })
    ));

    // A re-tagged copy of the CHECKPOINTED block has its hash, so it is still a
    // wrong era, which never blacklists the hash.
    checkpoint(&mut h, 1, *retagged.hash());
    assert!(matches!(
        h.node.validate_peer_header_full(&retagged).await,
        Err(ConsensusError::WrongEra(_))
    ));
}

/// The fork-switch replay refuses a fork through a contradicted checkpoint.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_that_contradicts_a_checkpoint_is_abandoned() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let (_, cbor) = h
        .honest_leader_block(Era::Conway, PV, a.0 + 1, a.0 + 200, 2, a.1)
        .await;
    let block = h.decode(&cbor).unwrap();
    {
        let mut db = h.node.chain_db.write().await;
        db.add_block(
            *block.hash(),
            block.slot(),
            block.block_number(),
            *block.prev_hash(),
            cbor,
        )
        .unwrap();
        db.rollback_to_point(&point(a)).unwrap();
    }
    checkpoint(&mut h, 1, other());

    h.node
        .apply_fork_switch_plan(None, a.1, SlotNo(a.0), Vec::new(), vec![*block.hash()])
        .await;

    assert_eq!(h.ledger_tip_point().await, point(a));
    assert_eq!(h.chain_db_tip_point().await, point(a));
    assert!(h.is_marked_invalid(block.hash()).await);
}

/// Byron headers have no Praos crypto and return early from the header check:
/// the checkpoints are checked before that, for main blocks and for an EBB.
#[tokio::test(flavor = "multi_thread")]
async fn real_byron_blocks_are_held_to_the_checkpoints() {
    let mut h = preprod_harness().await;
    for (i, cbor) in preprod_byron_era().iter().take(4).enumerate() {
        let i = i as u64;
        let block = h.decode(cbor).unwrap();
        assert_eq!(block.is_byron_ebb(), i == 0);

        checkpoint(&mut h, i, other());
        assert_mismatch(
            h.node.validate_peer_header_full(&block).await,
            i,
            other(),
            *block.hash(),
        );

        checkpoint(&mut h, i, *block.hash());
        h.deliver(cbor).await;
        assert_eq!(
            h.ledger_tip_point().await,
            Point::Specific(block.slot(), *block.hash()),
            "block {i}, which is the checkpointed one, applies"
        );
    }
}

/// The startup replay validates VolatileDB blocks, so it holds them to the
/// checkpoints (a checkpoints file added between two runs).
#[tokio::test(flavor = "multi_thread")]
async fn startup_replay_refuses_a_stored_block_that_contradicts_a_checkpoint() {
    let (mut h, tip, _, stored) =
        restarted_with_stored_copy(false, |honest, _| honest.to_vec()).await;
    checkpoint(&mut h, stored.block_number().0, other());

    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    h.node.replay_ledger_from_storage(shutdown_rx).await;

    assert_eq!(h.ledger_tip_point().await, point(tip));
    assert_eq!(h.chain_db_tip_point().await, point(tip));
    assert!(h.is_marked_invalid(stored.hash()).await);
}

/// The node's own block is validated by chain selection in Haskell, so a forged
/// block that contradicts a checkpoint is not adopted. Without the checkpoint
/// the same forge produces a block.
#[tokio::test(flavor = "multi_thread")]
async fn a_forged_block_that_contradicts_a_checkpoint_is_not_adopted() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    h.enable_forging().await;
    checkpoint(&mut h, 1, other());

    assert_eq!(h.forge_first_block_in(a.0 + 1, a.0 + 60).await, None);
    assert_eq!(h.chain_db_tip_point().await, point(a));
    assert_eq!(h.ledger_tip_point().await, point(a));

    h.node.consensus.set_checkpoints(Default::default());
    h.forge_first_block_in(a.0 + 60, a.0 + 260)
        .await
        .expect("control: the forge works without the checkpoint");
}
