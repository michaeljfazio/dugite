//! The ledger-behind-the-rollback-target replay (the "gap bridge" behind
//! `handle_ledger_rollback`) applies VolatileDB blocks with full ledger
//! validation and handles a rejected block as chain selection does.
//!
//! A VolatileDB block is stored before the ledger applies it, so the bridge can
//! meet a block that a peer sent, that the ledger never accepted. Haskell
//! applies a block it has not applied before with `ValidateAll`
//! (ouroboros-consensus 5.4.0.1 `Ledger/Abstract.hs`, `Forker.hs` `mkAps`); on a
//! rejection `ChainSel.validateCandidate` truncates at the last valid block,
//! records the block invalid and punishes its peer (`ChainSel.hs:1318-1337`).
//! Only a block re-applied from the ImmutableDB uses `ValidateNone`. These tests
//! drive the real entry point, `handle_ledger_rollback`, on a node whose ChainDB
//! holds blocks the ledger has not applied.

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::Transaction;

use super::body_binding_tests::{forge_with, missing_input_spend};
use super::connection_lifecycle::PeerFailureKind;
use super::era_tag_tests::Harness;

const PV: u64 = 10;

fn point(p: (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(p.0), p.1)
}

fn server() -> std::net::SocketAddr {
    "127.0.0.1:3777".parse().unwrap()
}

/// Store a block with `txs` on top of `parent` in the VolatileDB, as a peer's
/// block is stored before the ledger applies it, and remember its server.
/// The ledger is NOT touched.
async fn store_unapplied(
    h: &mut Harness,
    parent: (u64, Hash32),
    block_no: u64,
    txs: Vec<Transaction>,
) -> (u64, Hash32) {
    // A slot where the pool leads, so the header is honest.
    let (slot, _) = h
        .honest_leader_block(
            Era::Conway,
            PV,
            parent.0 + 1,
            parent.0 + 200,
            block_no,
            parent.1,
        )
        .await;
    let cbor = forge_with(h, slot, block_no, parent.1, txs).await;
    let block = h.decode(&cbor).expect("decodes");
    h.node
        .stored_block_peers
        .lock()
        .record(block.hash(), &cbor, server());
    let mut db = h.node.chain_db.write().await;
    db.add_block(
        *block.hash(),
        SlotNo(slot),
        block.block_number(),
        parent.1,
        cbor,
    )
    .expect("store");
    assert!(db.get_volatile_block_meta(block.hash()).is_some());
    (slot, *block.hash())
}

async fn harness() -> (Harness, (u64, Hash32)) {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    (h, tip)
}

/// Control: an honest stored block is bridged, under full validation, and the
/// target is reported reached.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_applies_an_honest_volatile_block() {
    let (mut h, tip) = harness().await;
    let b2 = store_unapplied(&mut h, tip, 2, vec![]).await;
    assert!(h.node.handle_ledger_rollback(&point(b2)).await);
    assert_eq!(h.ledger_tip_point().await, point(b2));
    assert_eq!(h.node.ledger_seq.read().await.tip_point(), point(b2));
    assert!(h.peer_rx.try_recv().is_err(), "no one is punished");
}

/// A stored block the ledger rejects is not applied; as in
/// `ChainSel.validateCandidate` it is cached invalid, the selected chain is
/// truncated to its parent and the peer that served it is reported.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_rejects_a_volatile_block_the_ledger_rejects() {
    let (mut h, tip) = harness().await;
    let bad = store_unapplied(&mut h, tip, 2, vec![missing_input_spend()]).await;

    let reached = h.node.handle_ledger_rollback(&point(bad)).await;

    assert!(!reached, "the rollback target was not reached");
    assert_eq!(
        h.ledger_tip_point().await,
        point(tip),
        "an invalid block must not reach the ledger"
    );
    assert_eq!(h.node.ledger_seq.read().await.tip_point(), point(tip));
    assert!(h.is_marked_invalid(&bad.1).await, "cached invalid");
    assert_eq!(
        h.chain_db_tip_point().await,
        point(tip),
        "the selected chain is truncated at the last valid block"
    );
    let (peer, kind) = h.peer_rx.try_recv().expect("the serving peer is reported");
    assert_eq!((peer, kind), (server(), PeerFailureKind::ProtocolFault));
}

/// Several blocks: the honest prefix is applied, the invalid block and what
/// follows it are not, and the chain ends at the last valid block.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_applies_the_valid_prefix_then_rejects() {
    let (mut h, tip) = harness().await;
    let good = store_unapplied(&mut h, tip, 2, vec![]).await;
    let bad = store_unapplied(&mut h, good, 3, vec![missing_input_spend()]).await;
    let after = store_unapplied(&mut h, bad, 4, vec![]).await;

    let reached = h.node.handle_ledger_rollback(&point(after)).await;

    assert!(!reached);
    assert_eq!(h.ledger_tip_point().await, point(good));
    assert_eq!(h.node.ledger_seq.read().await.tip_point(), point(good));
    assert!(h.is_marked_invalid(&bad.1).await);
    assert_eq!(h.chain_db_tip_point().await, point(good));
    assert!(h.peer_rx.try_recv().is_ok(), "the serving peer is reported");
}

/// A target the ledger cannot reach is reported as not reached even when no
/// block was rejected: here the stored bytes do not decode.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_reports_a_target_it_could_not_reach() {
    let (h, tip) = harness().await;
    let hash = Hash32::from_bytes([0xAA; 32]);
    {
        let mut db = h.node.chain_db.write().await;
        db.add_block(
            hash,
            SlotNo(tip.0 + 50),
            dugite_primitives::time::BlockNo(2),
            tip.1,
            vec![0xff, 0x00],
        )
        .expect("store");
    }
    let reached = h
        .node
        .handle_ledger_rollback(&Point::Specific(SlotNo(tip.0 + 50), hash))
        .await;
    assert!(!reached, "an undecodable block ends the advance short");
    assert_eq!(h.ledger_tip_point().await, point(tip));
}

/// ImmutableDB side of the split: a block already in the ImmutableDB was
/// validated when it was applied and is re-applied, as Haskell's
/// `ValidateNone` reapply does. The same invalid block that the VolatileDB side
/// rejects is applied here, which proves the two sides differ.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_reapplies_immutable_blocks_without_validation() {
    std::env::set_var("DUGITE_VOLATILE_RETAIN", "2");
    let mut h = Harness::new_with(PV, 2, dugite_storage::StorageConfig::default()).await;
    let b1 = h.bootstrap(Era::Conway, PV).await;
    let at_b1 = h.node.ledger_state.read().await.clone();

    // A block the ledger rules reject, applied as a trusted one (the state the
    // ImmutableDB holds: blocks the ledger already applied).
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, b1.0 + 1, b1.0 + 200, 2, b1.1)
        .await;
    let cbor = forge_with(&mut h, slot, 2, b1.1, vec![missing_input_spend()]).await;
    let x = h.decode(&cbor).expect("decodes");
    h.node
        .ledger_state
        .write()
        .await
        .apply_block(&x, dugite_ledger::BlockValidationMode::ApplyOnly)
        .expect("trusted apply");
    h.node
        .chain_db
        .write()
        .await
        .add_block(*x.hash(), SlotNo(slot), x.block_number(), b1.1, cbor)
        .expect("store");
    let mut tip = (slot, *x.hash());
    for n in 3..=6 {
        tip = super::startup_replay_tests::extend(&mut h, tip.0 + 1, n, tip.1).await;
        h.node.run_background_maintenance().await;
    }
    {
        let db = h.node.chain_db.read().await;
        assert!(
            db.get_volatile_block_meta(x.hash()).is_none(),
            "the block is no longer volatile: it was flushed to the ImmutableDB"
        );
        assert!(db.has_block(x.hash()));
    }
    h.node.chain_db.write().await.persist().expect("persist");

    // The ledger falls back to B1 and replays up to the chain tip: X from the
    // ImmutableDB, the blocks above it from the VolatileDB.
    *h.node.ledger_state.write().await = at_b1;
    let target = point(tip);
    assert!(h.node.handle_ledger_rollback(&target).await);
    assert_eq!(h.ledger_tip_point().await, target);
    assert!(!h.is_marked_invalid(x.hash()).await);
}

/// A block the ledger has not applied is never flushed to the ImmutableDB, so
/// the "ImmutableDB blocks passed the ledger rules" premise holds.
#[tokio::test(flavor = "multi_thread")]
async fn flush_never_passes_the_ledger_tip() {
    std::env::set_var("DUGITE_VOLATILE_RETAIN", "2");
    let mut h = Harness::new_with(PV, 2, dugite_storage::StorageConfig::default()).await;
    let b1 = h.bootstrap(Era::Conway, PV).await;
    // Six stored blocks above B1 that the ledger never applied.
    let mut prev = b1.1;
    for n in 2..=7u64 {
        let hash = Hash32::from_bytes([n as u8; 32]);
        h.node
            .chain_db
            .write()
            .await
            .add_block(
                hash,
                SlotNo(b1.0 + n),
                dugite_primitives::time::BlockNo(n),
                prev,
                vec![0x80],
            )
            .expect("store");
        prev = hash;
    }
    h.node.run_background_maintenance().await;
    let db = h.node.chain_db.read().await;
    let imm = db
        .get_immutable_tip_point()
        .and_then(|p| p.slot())
        .map(|s| s.0);
    assert!(
        imm.is_none_or(|s| s <= b1.0),
        "the ImmutableDB took a block the ledger has not applied: {imm:?}"
    );
}

/// The bridge releases the ledger lock between blocks, so the ledger can be
/// moved by another writer. The walk's cursor then no longer matches the ledger
/// tip: the advance stops and NOTHING is rejected (the block was never judged
/// against its real parent). Here the cursor says "fork tip" while the ledger
/// is at B1, and the next stored block B2 extends B1: without the check it
/// would be applied on a walk that has lost track of the ledger.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_stops_without_rejecting_when_the_ledger_moved_under_it() {
    let (mut h, b1) = harness().await;
    let b2 = store_unapplied(&mut h, b1, 2, vec![]).await;
    let stale = Hash32::from_bytes([0xCC; 32]);

    let reached = h
        .node
        .bridge_ledger_to_point(&point(b2), b2.0, b1.0, stale)
        .await;

    assert!(!reached);
    assert_eq!(h.ledger_tip_point().await, point(b1), "nothing was applied");
    assert!(!h.is_marked_invalid(&b2.1).await, "nothing is blacklisted");
    assert_eq!(
        h.chain_db_tip_point().await,
        point(b2),
        "the chain is untouched"
    );
    assert!(h.peer_rx.try_recv().is_err(), "no peer is punished");
}

/// A stored block that does not extend the ledger tip fails for the tip, not
/// for its content: it must not be cached invalid and its peer must not be
/// punished. The cursor and the ledger agree on a tip B2 does not extend.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_never_rejects_a_block_that_does_not_extend_the_ledger_tip() {
    let (mut h, b1) = harness().await;
    let b2 = store_unapplied(&mut h, b1, 2, vec![]).await;
    // The ledger sits on another block at B1's slot (a fork the ChainDB does not
    // hold), and the walk's cursor agrees with it.
    let fork = Hash32::from_bytes([0xDD; 32]);
    h.node.ledger_state.write().await.tip.point = Point::Specific(SlotNo(b1.0), fork);

    let reached = h
        .node
        .bridge_ledger_to_point(&point(b2), b2.0, b1.0, fork)
        .await;

    assert!(!reached);
    assert!(
        !h.is_marked_invalid(&b2.1).await,
        "an honest hash must not be blacklisted"
    );
    assert!(
        h.peer_rx.try_recv().is_err(),
        "an honest peer must not be punished"
    );
    assert_eq!(h.chain_db_tip_point().await, point(b2));
}
