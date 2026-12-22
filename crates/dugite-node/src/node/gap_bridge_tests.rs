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

/// The Phase-2 basis is forgotten, and the mempool's generation advanced, by a rollback that
/// MOVES the ledger, and by no other: a rollback to the tip the ledger already has (what a
/// future-block rejection does) changes nothing the verdicts stand on.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_rollback_that_moves_the_ledger_forgets_the_phase2_basis() {
    let (mut h, tip) = harness().await;
    let params = h
        .node
        .ledger_state
        .read()
        .await
        .epochs
        .protocol_params
        .clone();
    let recorded = || h.node.mempool_phase2_basis.lock().unwrap().is_some();
    *h.node.mempool_phase2_basis.lock().unwrap() =
        Some(dugite_ledger::validation::Phase2Basis::of(&params));
    let generation = h.node.mempool.phase2_generation();
    // The marker that makes the next block's Phase-2 re-run log as the rollback's.
    let marked = |h: &super::era_tag_tests::Harness| {
        h.node
            .phase2_basis_forgotten_by_rollback
            .load(std::sync::atomic::Ordering::SeqCst)
    };

    // To the tip the ledger already has: nothing moved.
    assert!(h.node.handle_ledger_rollback(&point(tip)).await);
    assert_eq!(h.ledger_tip_point().await, point(tip));
    assert!(recorded(), "a rollback that moves nothing keeps the basis");
    assert_eq!(h.node.mempool.phase2_generation(), generation);
    assert!(!marked(&h));

    // A rollback that moves the ledger (here the gap bridge applying a stored block).
    let b2 = store_unapplied(&mut h, tip, 2, vec![]).await;
    assert!(h.node.handle_ledger_rollback(&point(b2)).await);
    assert_ne!(h.ledger_tip_point().await, point(tip));
    assert!(
        h.node.mempool_phase2_basis.lock().unwrap().is_none(),
        "a rollback that moves the ledger forgets the basis"
    );
    assert!(h.node.mempool.phase2_generation() > generation);
    assert!(
        marked(&h),
        "the next block's re-run is logged as the rollback's"
    );

    // And a BACKWARD rollback inside the window (the LedgerSeq fast path): b3 and b4 are applied,
    // then the ledger returns to b3.
    let b3 = super::startup_replay_tests::extend(&mut h, b2.0 + 1, 3, b2.1).await;
    assert!(!marked(&h), "the next applied block consumes the marker");
    let _b4 = super::startup_replay_tests::extend(&mut h, b3.0 + 1, 4, b3.1).await;
    *h.node.mempool_phase2_basis.lock().unwrap() =
        Some(dugite_ledger::validation::Phase2Basis::of(&params));
    let generation = h.node.mempool.phase2_generation();
    assert!(h.node.handle_ledger_rollback(&point(b3)).await);
    assert_eq!(h.ledger_tip_point().await, point(b3));
    assert!(h.node.mempool_phase2_basis.lock().unwrap().is_none());
    assert!(h.node.mempool.phase2_generation() > generation);
    assert!(marked(&h));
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
    assert_eq!(
        (peer, kind),
        (
            server(),
            PeerFailureKind::ProtocolFault(super::peer_connection::ConnectionNumber::NONE)
        )
    );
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
    let mut h = Harness::new_with(PV, 2, dugite_storage::StorageConfig::default()).await;
    h.node.volatile_retain_override = Some(2);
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

    // The ledger falls back to B1 and replays up to the chain tip: X from the
    // ImmutableDB, the blocks above it from the VolatileDB.
    *h.node.ledger_state.write().await = at_b1;
    let target = point(tip);
    assert!(h.node.handle_ledger_rollback(&target).await);
    assert_eq!(h.ledger_tip_point().await, target);
    assert!(!h.is_marked_invalid(x.hash()).await);
}

/// A node whose ledger is at B5 (k = 2) while the ChainDB holds seven more
/// stored blocks the ledger never applied. Returns the slot of B3, the deepest
/// block that may be finalised: k blocks under the applied tip.
async fn ledger_behind_by_seven() -> (Harness, u64) {
    let mut h = Harness::new_with(PV, 2, dugite_storage::StorageConfig::default()).await;
    h.node.volatile_retain_override = Some(2);
    // The harness opens its ChainDB with the default k (no Byron genesis), so a
    // k-deep flush from the ChainDB tip would move nothing on this 12-block
    // chain and an ungated flush would pass these tests vacuously. Reopen it
    // with k = 2, the consensus k, as a node does from its Byron genesis.
    {
        let path = h.dir.path().join("chain-db-k2");
        let db = dugite_storage::ChainDB::open_with_config(
            &path,
            &dugite_storage::StorageConfig::default().immutable,
            2,
        )
        .expect("open ChainDB with k = 2");
        *h.node.chain_db.write().await = db;
    }
    assert_eq!(h.node.chain_db.read().await.security_param_k(), 2);
    let mut tip = h.bootstrap(Era::Conway, PV).await;
    let mut b3_slot = 0;
    for n in 2..=5u64 {
        tip = super::startup_replay_tests::extend(&mut h, tip.0 + 1, n, tip.1).await;
        if n == 3 {
            b3_slot = tip.0;
        }
    }
    let mut prev = tip.1;
    for n in 6..=12u64 {
        let hash = Hash32::from_bytes([n as u8; 32]);
        h.node
            .chain_db
            .write()
            .await
            .add_block(
                hash,
                SlotNo(tip.0 + n),
                dugite_primitives::time::BlockNo(n),
                prev,
                vec![0x80],
            )
            .expect("store");
        prev = hash;
    }
    (h, b3_slot)
}

async fn immutable_slot(h: &Harness) -> Option<u64> {
    let db = h.node.chain_db.read().await;
    db.get_immutable_tip_point()
        .and_then(|p| p.slot())
        .map(|s| s.0)
}

/// A block the ledger has not applied is never flushed to the ImmutableDB, and
/// k blocks of rollback room stay under the applied tip (lag + k, not lag), so
/// the "ImmutableDB blocks passed the ledger rules" premise holds.
#[tokio::test(flavor = "multi_thread")]
async fn flush_keeps_k_blocks_under_the_ledger_tip() {
    let (mut h, b3_slot) = ledger_behind_by_seven().await;
    h.node.run_background_maintenance().await;
    let imm = immutable_slot(&h).await;
    // Ledger tip B5, ChainDB tip B12, k = 2: lag 7 + k = 9 blocks retained,
    // so the ImmutableDB ends exactly at B3 (ledger tip - k).
    assert_eq!(
        imm,
        Some(b3_slot),
        "the runtime flush must end exactly at ledger tip - k (B3 is {b3_slot})"
    );
}

/// The shutdown flush is bounded the same way.
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_flush_keeps_k_blocks_under_the_ledger_tip() {
    let (h, b3_slot) = ledger_behind_by_seven().await;
    h.node.flush_chain_db_for_shutdown().await;
    let imm = immutable_slot(&h).await;
    // Ledger tip B5, ChainDB tip B12, k = 2: lag 7 + k = 9 blocks retained,
    // so the ImmutableDB ends exactly at B3 (ledger tip - k).
    assert_eq!(
        imm,
        Some(b3_slot),
        "the shutdown flush must end exactly at ledger tip - k (B3 is {b3_slot})"
    );
}

/// From Origin the first block's parent is genesis, not a block hash: the
/// parent check must not stop a bridge that starts at Origin.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_applies_from_origin_over_a_genesis_parent() {
    let genesis = Hash32::from_bytes([7; 32]);
    let mut h = Harness::new_with_byron_genesis(PV, genesis).await;
    let b1 = store_unapplied(&mut h, (0, genesis), 1, vec![]).await;
    assert_eq!(h.ledger_tip_point().await, Point::Origin);

    let reached = h.node.handle_ledger_rollback(&point(b1)).await;

    assert!(reached, "the bridge must start from Origin");
    assert_eq!(h.ledger_tip_point().await, point(b1));
}

/// A stored body that is not the one its header commits to: the copy is
/// discarded, the hash stays adoptable (never cached invalid), the chain is
/// truncated to the parent and the peer that served the bytes is reported.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_discards_a_stored_body_that_does_not_match_its_header() {
    let (mut h, tip) = harness().await;
    let (slot, _honest, bad) =
        super::body_binding_tests::honest_and_substituted(&mut h, tip, 2).await;
    let block = h.decode(&bad).expect("decodes");
    h.node
        .stored_block_peers
        .lock()
        .record(block.hash(), &bad, server());
    h.node
        .chain_db
        .write()
        .await
        .add_block(
            *block.hash(),
            SlotNo(slot),
            block.block_number(),
            tip.1,
            bad,
        )
        .expect("store");

    let reached = h
        .node
        .handle_ledger_rollback(&point((slot, *block.hash())))
        .await;

    assert!(!reached);
    assert_eq!(h.ledger_tip_point().await, point(tip));
    assert!(
        !h.node.chain_db.read().await.has_block(block.hash()),
        "the stored copy is removed"
    );
    assert!(
        !h.is_marked_invalid(block.hash()).await,
        "the hash stays adoptable"
    );
    assert_eq!(h.chain_db_tip_point().await, point(tip));
    let (peer, kind) = h.peer_rx.try_recv().expect("the serving peer is reported");
    assert_eq!(
        (peer, kind),
        (
            server(),
            PeerFailureKind::ProtocolFault(super::peer_connection::ConnectionNumber::NONE)
        )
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

/// The node's OWN transaction validator (the one N2C, N2N and the RPC submit are built with,
/// `Node::ledger_tx_validator`) stamps an admission with the generation of the node's mempool,
/// and the stamp follows an advance of it. Every other admission test uses a stand-in
/// validator or one with no mempool, so a production validator that stamps nothing (`None`
/// skips the stale-basis check at insert) or another mempool's generation went unseen.
#[tokio::test(flavor = "multi_thread")]
async fn the_node_validator_stamps_admissions_with_its_mempools_phase2_generation() {
    use dugite_network::TxValidator;
    let (h, _tip) = harness().await;
    let validator = h.node.ledger_tx_validator();
    let before = h.node.mempool.phase2_generation();
    assert_eq!(validator.admission_stamp(), Some(before));
    let after = h.node.mempool.advance_phase2_generation();
    assert_ne!(after, before);
    assert_eq!(
        validator.admission_stamp(),
        Some(after),
        "the stamp is the node mempool's live generation"
    );
}

/// Both production admission paths (N2C and N2N) must build their validator
/// through [`Node::ledger_tx_validator`], the one constructor that wires the
/// node's mempool in. An inline literal at either site could set
/// `mempool: None`, and its admissions would carry no stamp, so a basis
/// change during validation would go unnoticed there.
#[test]
fn both_admission_paths_build_their_validator_through_the_node_constructor() {
    let src = include_str!("mod.rs");
    let ctor = src
        .find("pub(crate) fn ledger_tx_validator(&self)")
        .expect("the node constructor exists");
    let ctor_end = ctor
        + src[ctor..]
            .find("\n    }\n")
            .expect("constructor body ends");
    let outside = format!("{}{}", &src[..ctor], &src[ctor_end..]);
    assert!(
        !outside.contains("LedgerTxValidator {"),
        "a validator is built inline outside the node constructor"
    );
    assert_eq!(
        outside.matches("self.ledger_tx_validator()").count(),
        2,
        "the N2C and N2N paths each build their validator through the node constructor"
    );
}

/// The bridge goes over whole epochs. A peer's chain can leave ours in any of them,
/// so the header check needs the view of each, and only a ledger in it has that.
#[tokio::test(flavor = "multi_thread")]
async fn the_bridge_shows_the_header_check_every_epoch_it_goes_over() {
    // The pool has no stake after two epochs. The views are what this is about, so
    // the bridge applies the blocks without judging them.
    if !super::stored_header_tests::run_in_trusted_catchup_child(
        "gap_bridge_tests::the_bridge_shows_the_header_check_every_epoch_it_goes_over",
    ) {
        return;
    }
    let (mut h, tip) = harness().await;
    let at_tip = h.node.ledger_state.read().await.clone();
    let mut last = tip;
    for (number, slot) in [(2, 110), (3, 210), (4, 310)] {
        let cbor = h.forge_at(Era::Conway, PV, slot, number, last.1).await;
        let block = h.decode(&cbor).expect("decodes");
        h.node
            .ledger_state
            .write()
            .await
            .apply_block(&block, dugite_ledger::BlockValidationMode::ApplyOnly)
            .expect("applies");
        let mut db = h.node.chain_db.write().await;
        db.add_block(
            *block.hash(),
            SlotNo(slot),
            block.block_number(),
            last.1,
            cbor,
        )
        .expect("store");
        last = (slot, *block.hash());
    }
    *h.node.ledger_state.write().await = at_tip;
    let shadow = h.node.header_shadow.clone();
    let shown = || (0..6).map(|e| shadow.has_view(e)).collect::<Vec<_>>();
    assert_eq!(
        shown(),
        [true, true, false, false, false, false],
        "control: the ledger was in epoch 0 when it was last shown"
    );
    assert!(h.node.handle_ledger_rollback(&point(last)).await);
    assert_eq!(shown(), [true, true, true, true, true, false]);
}
