//! A rejected block must never take the node down because the in-memory
//! LedgerSeq cannot undo it.
//!
//! A failed apply is undone from the seq's tip. When the seq is incoherent or
//! not tipped on the ledger tip, nothing can rebuild the pre-block state, and
//! the node used to call `process::exit(1)`. Every path that applies a block
//! now re-anchors an unusable seq on the live ledger first. These tests drive
//! the real node (`apply_fetched_block`, `apply_fork_switch_plan`) as
//! `body_binding_tests` does.

use dugite_primitives::era::Era;

use super::body_binding_tests::{forge_with, missing_input_spend, point};
use super::connection_lifecycle::PeerFailureKind;
use super::era_tag_tests::Harness;
use super::startup_replay_tests::extend;

const PV: u64 = 10;

/// Anchor the seq on `tip` with no deltas, as after a bulk advance of the
/// ledger that skipped the re-anchor: it cannot reconstruct any other tip.
pub(super) async fn anchor_seq_at(h: &Harness, tip: (u64, dugite_primitives::hash::Hash32)) {
    let mut anchor = h.node.ledger_state.read().await.clone_without_utxos();
    anchor.tip.point = point(tip);
    h.node.ledger_seq.write().await.reset_anchor(anchor);
}

async fn assert_seq_usable(h: &Harness) {
    assert!(
        h.node
            .ledger_state
            .read()
            .await
            .failed_apply_is_undoable(&*h.node.ledger_seq.read().await),
        "the seq was re-anchored on the live ledger before the apply"
    );
}

fn assert_peer_reported_once(h: &mut Harness) {
    let (_, kind) = h.peer_rx.try_recv().expect("the serving peer is reported");
    assert_eq!(
        kind,
        PeerFailureKind::ProtocolFault(super::peer_connection::ConnectionNumber::NONE)
    );
    assert!(h.peer_rx.try_recv().is_err(), "reported exactly once");
}

/// Live path: a seq that cannot reconstruct the ledger tip is no reason for
/// an INVALID peer block to end the process. The failed apply is undone
/// through a seq re-anchored on the live ledger, the block is rejected as
/// usual, and the next honest block applies.
#[tokio::test(flavor = "multi_thread")]
async fn invalid_peer_block_with_an_unusable_ledger_seq_is_rejected_and_the_node_keeps_running() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;

    anchor_seq_at(&h, a).await;
    assert_eq!(
        h.node.ledger_seq.read().await.find_rollback_n(&point(x)),
        None,
        "control: the seq cannot reconstruct the ledger tip"
    );
    let errors_before = h
        .node
        .metrics
        .ledger_seq_unusable_reanchors
        .load(std::sync::atomic::Ordering::Relaxed);

    // A bound block that fails the ledger.
    let (bad_slot, _) = h
        .honest_leader_block(Era::Conway, PV, x.0 + 1, x.0 + 200, 3, x.1)
        .await;
    let bad_cbor = forge_with(&mut h, bad_slot, 3, x.1, vec![missing_input_spend()]).await;
    let bad = h.deliver(&bad_cbor).await;

    assert_eq!(h.ledger_tip_point().await, point(x));
    assert_eq!(h.chain_db_tip_point().await, point(x));
    assert!(
        h.is_marked_invalid(bad.hash()).await,
        "a bound body that fails the ledger is cached as invalid"
    );
    assert_peer_reported_once(&mut h);
    assert_seq_usable(&h).await;
    assert_eq!(
        h.node
            .metrics
            .ledger_seq_unusable_reanchors
            .load(std::sync::atomic::Ordering::Relaxed),
        errors_before + 1,
        "the re-anchor is counted"
    );

    let next = extend(&mut h, bad_slot + 1, 3, x.1).await;
    assert_eq!(h.ledger_tip_point().await, point(next));
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
}

/// Fork replay: a rollback whose target is the ledger tip answers `true`
/// without consulting the seq, so replay applied peer blocks onto an unusable
/// seq and a bad block in the replay ended the process. The chain is
/// A -> P -> B -> E with B failing the ledger; the ledger sits on A and the
/// seq is anchored elsewhere.
#[tokio::test(flavor = "multi_thread")]
async fn fork_replay_with_an_unusable_ledger_seq_rejects_the_bad_block_and_keeps_running() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;

    // Store the fork without selecting it: P valid, B fails the ledger, E child of B.
    let (p_slot, p_cbor) = h
        .honest_leader_block(Era::Conway, PV, a.0 + 1, a.0 + 200, 2, a.1)
        .await;
    let p = h.decode(&p_cbor).unwrap();
    h.node
        .chain_db
        .write()
        .await
        .add_block(
            *p.hash(),
            p.slot(),
            p.block_number(),
            *p.prev_hash(),
            p_cbor,
        )
        .unwrap();
    // `add_block` extended the selected chain with P; select A again, as when a
    // peer's fork is held beside the chain.
    h.node
        .chain_db
        .write()
        .await
        .rollback_to_point(&point(a))
        .unwrap();
    let (b_slot, _) = h
        .honest_leader_block(Era::Conway, PV, p_slot + 1, p_slot + 200, 3, *p.hash())
        .await;
    let b_cbor = forge_with(&mut h, b_slot, 3, *p.hash(), vec![missing_input_spend()]).await;
    let b = h.decode(&b_cbor).unwrap();
    h.node
        .chain_db
        .write()
        .await
        .add_block(
            *b.hash(),
            b.slot(),
            b.block_number(),
            *b.prev_hash(),
            b_cbor,
        )
        .unwrap();
    h.node
        .chain_db
        .write()
        .await
        .rollback_to_point(&point(a))
        .unwrap();
    let (_, e_cbor) = h
        .honest_leader_block(Era::Conway, PV, b_slot + 1, b_slot + 200, 4, *b.hash())
        .await;

    // The ledger is on A; the seq is anchored on a different point.
    let mut elsewhere = h.node.ledger_state.read().await.clone_without_utxos();
    elsewhere.tip.point = dugite_primitives::block::Point::Specific(
        dugite_primitives::time::SlotNo(a.0 + 1000),
        dugite_primitives::hash::Hash32::from_bytes([0x77; 32]),
    );
    h.node.ledger_seq.write().await.reset_anchor(elsewhere);
    assert_eq!(h.ledger_tip_point().await, point(a));

    // E: its chain A -> P -> B -> E is switched to; replay applies P, then B fails.
    h.deliver(&e_cbor).await;

    assert!(h.is_marked_invalid(b.hash()).await, "B is rejected");
    assert_seq_usable(&h).await;
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);

    // And the chain goes on from wherever it settled.
    let tip = h.ledger_tip_point().await;
    let block_no = h.node.ledger_state.read().await.tip.block_number.0;
    let tip_pair = (
        tip.slot().map(|s| s.0).unwrap(),
        *tip.hash().expect("a block tip"),
    );
    // The recovered ledger tip carries the number its block's header declares
    // (Haskell's `annTipBlockNo` is `blockNo hdr`): the block-number check of
    // the next block reads it.
    let stored = h
        .node
        .chain_db
        .read()
        .await
        .get_block(&tip_pair.1)
        .unwrap()
        .expect("the tip block is stored");
    assert_eq!(
        h.decode(&stored).unwrap().block_number().0,
        block_no,
        "the ledger tip's block number is its block's own"
    );
    // `extend` takes a harness position, one more than the wire number: the
    // successor's wire number is `block_no + 1`, its position `block_no + 2`.
    let next = extend(&mut h, tip_pair.0 + 50, block_no + 2, tip_pair.1).await;
    assert_eq!(h.ledger_tip_point().await, point(next));
}

/// The snapshot slow path of a rollback adopts a snapshot and replays the
/// stored chain to the target. The stored copy of the first block after the
/// snapshot is replaced by `corrupt(bytes)` (same hash), in the ImmutableDB if
/// `immutable` says so, the seq is made unusable, and a rollback to that block is
/// attempted. Returns the two blocks, too: the snapshot's and the replaced one.
async fn slow_path_rollback_over(
    immutable: bool,
    corrupt: impl FnOnce(&[u8]) -> Vec<u8>,
) -> (Harness, bool, [(u64, dugite_primitives::hash::Hash32); 2]) {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    h.node.save_ledger_snapshot().await;
    let x1 = extend(&mut h, a.0 + 1, 2, a.1).await;
    let _x2 = extend(&mut h, x1.0 + 1, 3, x1.1).await;

    {
        let mut db = h.node.chain_db.write().await;
        let bytes = db.get_block(&x1.1).unwrap().expect("x1 stored");
        let bad = corrupt(&bytes);
        let block = dugite_serialization::decode_block_with_byron_epoch_length(
            &bytes,
            h.node.byron_epoch_length,
        )
        .unwrap();
        // Selected chain back on the snapshot's tip, so the corrupted copy
        // extends it and is the stored successor the replay reads.
        db.rollback_to_point(&point(a)).unwrap();
        db.remove_volatile_blocks_durable(&[x1.1]).unwrap();
        let (slot, number) = (block.slot(), block.block_number());
        if immutable {
            let a_bytes = db.get_block(&a.1).unwrap().expect("a stored");
            let (a_slot, a_number) = db.get_volatile_block_meta(&a.1).expect("a volatile");
            db.put_blocks_batch(&[
                (a_slot, &a.1, a_number, &a_bytes, false),
                (slot, &x1.1, number, &bad, false),
            ])
            .unwrap();
            // The copy takes them out of the VolatileDB.
            db.remove_volatile_blocks_durable(&[a.1]).unwrap();
            assert!(db.get_volatile_block_meta(&x1.1).is_none(), "control");
        } else {
            db.add_block(x1.1, slot, number, *block.prev_hash(), bad)
                .unwrap();
        }
    }
    // Anchored on a point that is on no chain here: it can reconstruct neither
    // the rollback target nor the snapshot tip the ledger will be put at.
    anchor_seq_at(
        &h,
        (
            a.0 + 500,
            dugite_primitives::hash::Hash32::from_bytes([0x77; 32]),
        ),
    )
    .await;
    let ok = h.node.handle_ledger_rollback(&point(x1)).await;
    (h, ok, [a, x1])
}

/// The replay after the snapshot adoption stops short without a partial apply
/// (a stored block does not decode): the ledger is a state of the chain but
/// the seq describes the chain it replaced, so it is re-anchored; the rollback
/// reports failure and the node keeps running.
#[tokio::test(flavor = "multi_thread")]
async fn snapshot_rollback_that_stops_short_reanchors_the_seq() {
    let (h, ok, _) =
        slow_path_rollback_over(false, |bytes| bytes[..bytes.len() / 2].to_vec()).await;
    assert!(!ok, "the rollback did not reach its target");
    assert!(
        h.node.ledger_halted().is_none(),
        "no partial apply: no halt"
    );
    assert_seq_usable(&h).await;
}

/// A block of the ImmutableDB that fails its `ApplyOnly` apply after the snapshot
/// replaced the ledger leaves a partially applied ledger with no undo: the node
/// halts (the next start recovers from a snapshot) instead of carrying on.
#[tokio::test(flavor = "multi_thread")]
async fn snapshot_rollback_that_fails_to_apply_a_stored_block_halts_the_ledger() {
    // A Babbage era tag on a Conway ledger: it decodes, and the apply refuses it.
    let retag = |bytes: &[u8]| super::era_tag_tests::retag(bytes, 6);
    let (h, ok, _) = slow_path_rollback_over(true, retag).await;
    assert!(!ok);
    let halted = h.node.ledger_halted().unwrap_or_default();
    assert!(
        halted.contains("A block of the ImmutableDB"),
        "a failed apply during the replay halts the ledger: {halted:?}"
    );
}

/// The same block in the VolatileDB is judged, as every block nobody is known to have
/// judged: it is refused before anything of it is applied, so there is nothing to halt
/// for. The ledger and the selection stay at its parent.
#[tokio::test(flavor = "multi_thread")]
async fn snapshot_rollback_refuses_a_volatile_block_the_ledger_does_not_accept() {
    let retag = |bytes: &[u8]| super::era_tag_tests::retag(bytes, 6);
    let (h, ok, [a, x1]) = slow_path_rollback_over(false, retag).await;
    assert!(!ok);
    assert!(h.node.ledger_halted().is_none(), "nothing was half applied");
    assert_eq!(h.ledger_tip_point().await, point(a));
    assert_eq!(h.chain_db_tip_point().await, point(a), "one chain again");
    let stored = h.node.chain_db.read().await.get_volatile_block_meta(&x1.1);
    assert!(stored.is_none(), "the wrong copy is gone");
    assert_seq_usable(&h).await;
}
