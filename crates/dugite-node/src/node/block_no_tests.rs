//! A peer block's number must be its predecessor's plus one.
//!
//! Chain selection prefers the longer chain by block number, so a header that
//! inflates its number would win selection over the honest chain. Haskell
//! refuses it in the header envelope (`validateEnvelope`,
//! `UnexpectedBlockNo`); the node does the same before the block reaches the
//! ledger, on the live path and on fork replay. These tests drive the real
//! node as `body_binding_tests` does: a block is pushed through the fetched-
//! block channel and `apply_fetched_block`.

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use super::body_binding_tests::restarted_with_stored_copy;
use super::connection_lifecycle::PeerFailureKind;
use super::era_tag_tests::Harness;
use super::startup_replay_tests::extend;

const PV: u64 = 10;

fn point(p: (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(p.0), p.1)
}

fn assert_peer_reported_once(h: &mut Harness) {
    let (_, kind) = h.peer_rx.try_recv().expect("the serving peer is reported");
    assert_eq!(kind, PeerFailureKind::ProtocolFault);
    assert!(h.peer_rx.try_recv().is_err(), "reported exactly once");
}

/// A block that extends the ledger tip with the wrong number (positions count
/// from 1: the honest successor of the bootstrap block is position 2) is
/// refused, its hash is cached invalid, the peer is faulted and the chain does
/// not move; the honest block at the same slot then applies and the chain
/// goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_with_the_wrong_number_extending_the_tip_is_rejected() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let parent = h.bootstrap(Era::Conway, PV).await;
    let (slot, honest) = h
        .honest_leader_block(Era::Conway, PV, parent.0 + 1, parent.0 + 200, 2, parent.1)
        .await;

    // 1: repeats the parent's number; 3: skips one; 9: a large inflation.
    for wrong in [1u64, 3, 9] {
        let bad = h.forge_at(Era::Conway, PV, slot, wrong, parent.1).await;
        let b = h.deliver(&bad).await;
        assert_eq!(
            h.ledger_tip_point().await,
            point(parent),
            "position {wrong}"
        );
        assert_eq!(
            h.chain_db_tip_point().await,
            point(parent),
            "position {wrong}"
        );
        assert!(
            h.is_marked_invalid(b.hash()).await,
            "the header names its number, so the hash is invalid (position {wrong})"
        );
        assert_peer_reported_once(&mut h);
    }

    let ok = h.deliver(&honest).await;
    assert_eq!(h.ledger_tip_point().await, point((slot, *ok.hash())));
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
    let next = extend(&mut h, slot + 1, 3, *ok.hash()).await;
    assert_eq!(h.ledger_tip_point().await, point(next), "the chain goes on");
}

/// The attack the check exists for: a competing block whose inflated number
/// makes chain selection prefer it over the honest tip. Selection switches to
/// it, the fork replay refuses it, and the node is back on the honest chain,
/// which then continues.
#[tokio::test(flavor = "multi_thread")]
async fn an_inflated_competing_block_does_not_win_chain_selection() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;

    // A sibling of x, 8 numbers ahead of where it belongs: strictly "longer".
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, x.0 + 1, x.0 + 200, 10, a.1)
        .await;
    let bad = h.forge_at(Era::Conway, PV, slot, 10, a.1).await;
    let b = h.deliver(&bad).await;

    // The abandoned fork is rolled back to its intersection with the honest
    // chain (a); the honest block x is still stored, and the next block on it
    // brings selection back. What must never happen is the node sitting on the
    // inflated block.
    let tip = h.ledger_tip_point().await;
    assert_ne!(
        tip,
        point((slot, *b.hash())),
        "the inflated block is not the tip"
    );
    assert!(
        tip == point(a) || tip == point(x),
        "the ledger is on the honest chain, got {tip:?}"
    );
    assert_eq!(h.chain_db_tip_point().await, tip);
    assert!(h.is_marked_invalid(b.hash()).await);

    let y = extend(&mut h, x.0 + 1, 3, x.1).await;
    assert_eq!(
        h.ledger_tip_point().await,
        point(y),
        "the honest chain wins on its next block"
    );
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
}

/// The first block of a chain is number 0 (`expectedFirstBlockNo`).
#[tokio::test(flavor = "multi_thread")]
async fn the_first_block_must_be_number_zero() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    // Position 2 is wire number 1: wrong for a first block.
    let (slot, bad) = h
        .honest_leader_block(Era::Conway, PV, 1, 200, 2, Hash32::ZERO)
        .await;
    let b = h.deliver(&bad).await;
    assert_eq!(h.ledger_tip_point().await, Point::Origin);
    assert!(h.is_marked_invalid(b.hash()).await);
    assert_peer_reported_once(&mut h);

    // Position 1 (wire number 0) at the same slot is the honest first block.
    let ok = h.forge_at(Era::Conway, PV, slot, 1, Hash32::ZERO).await;
    let b = h.deliver(&ok).await;
    assert_eq!(h.ledger_tip_point().await, point((slot, *b.hash())));
}

/// Startup replay: a stored VolatileDB block whose number is inflated (stored
/// before the check existed, or kept after a rejection: the invalid-block
/// cache does not survive a restart) is refused when the replay validates the
/// VolatileDB, the chain is kept at its parent, and the honest block then
/// applies.
#[tokio::test(flavor = "multi_thread")]
async fn startup_replay_refuses_a_stored_block_with_an_inflated_number() {
    let (mut h, tip, honest, stored) =
        restarted_with_stored_copy(false, |honest, _| honest.to_vec()).await;
    // The same slot and parent with the number 5 too high (positions count
    // from 1: the wire number is one less than the position).
    let inflated_position = stored.block_number().0 + 1 + 5;
    let bad_cbor = h
        .forge_at(
            Era::Conway,
            PV,
            stored.slot().0,
            inflated_position,
            *stored.prev_hash(),
        )
        .await;
    let bad = h.decode(&bad_cbor).expect("decodes");
    assert_eq!(bad.block_number().0, stored.block_number().0 + 5);
    {
        let mut db = h.node.chain_db.write().await;
        db.remove_volatile_blocks_durable(&[*stored.hash()]);
        db.add_block(
            *bad.hash(),
            bad.slot(),
            bad.block_number(),
            *bad.prev_hash(),
            bad_cbor,
        )
        .expect("store the inflated block");
    }
    assert_eq!(
        h.chain_db_tip_point().await,
        point((bad.slot().0, *bad.hash()))
    );

    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    h.node.replay_ledger_from_storage(shutdown_rx).await;

    assert_eq!(h.ledger_tip_point().await, point(tip), "the ledger stays");
    assert_eq!(
        h.chain_db_tip_point().await,
        point(tip),
        "the chain is cut back"
    );
    assert!(h.is_marked_invalid(bad.hash()).await, "its hash is invalid");

    let ok = h.deliver(&honest).await;
    assert_eq!(h.ledger_tip_point().await, point((ok.slot().0, *ok.hash())));
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
}
