//! The ChainSync forecast horizon is anchored on the ledger, never on the ChainDB.
//!
//! Haskell forecasts each header's ledger view from the ledger at the
//! candidate's intersection with the selected chain and blocks at `3k/f` past
//! it (ouroboros-consensus 5.4.0.1 `ChainSync/Client.hs` `checkTime`). Dugite
//! used to re-seed the horizon's tip watch from the ChainDB tip at startup, so
//! a restart over a ChainDB that was ahead of the ledger started the horizon
//! where the previous run's fetching had ended while the ledger had not moved.
//! After replay the node makes the ChainDB agree with the ledger
//! (`settle_chain_db_with_ledger`): the selection is cut back to the ledger
//! tip, never the ledger moved over blocks the replay did not validate, and a
//! ledger below the ImmutableDB tip is caught up over the final blocks or the
//! node halts. The main tests drive the real `Node::run` up to the end of the
//! startup replay (`stop_run_after_replay_for_test`).

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};

use super::era_tag_tests::Harness;

const PV: u64 = 10;

/// The watch value the forecast gate reads, as a peer subscribing now sees it.
fn gate_tip(h: &Harness) -> u64 {
    let tip = *h.node.ledger_tip_slot_tx.subscribe().borrow();
    tip.expect("the ledger has a block").0
}

/// A shutdown receiver that never fires.
fn no_shutdown() -> tokio::sync::watch::Receiver<bool> {
    tokio::sync::watch::channel(false).1
}

fn point(p: (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(p.0), p.1)
}

async fn fragment_tip(h: &Harness) -> Option<Hash32> {
    h.node
        .chain_fragment
        .read()
        .await
        .headers()
        .back()
        .map(|b| b.header_hash)
}

/// Through `run`: a ChainDB tip far ahead of the ledger (the stored block does
/// not decode, so the replay stops short of it) does not move the horizon, the
/// selection and the header fragment are cut back to the ledger tip, and the
/// stored block is gone.
#[tokio::test(flavor = "multi_thread")]
async fn run_cuts_a_chaindb_ahead_of_the_ledger_back_to_it() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    // The header of a block the live path had already pushed, whose stored bytes
    // are damaged.
    let cbor = h
        .forge_at(Era::Conway, PV, tip.0 + 1_000_000, 2, tip.1)
        .await;
    let ghost = h.decode(&cbor).expect("decodes");
    {
        let mut db = h.node.chain_db.write().await;
        db.add_block(
            *ghost.hash(),
            SlotNo(tip.0 + 1_000_000),
            BlockNo(2),
            tip.1,
            vec![0xff, 0x00, 0x01],
        )
        .expect("store");
        assert_eq!(
            db.get_tip().point.slot().map(|s| s.0),
            Some(tip.0 + 1_000_000)
        );
    }
    h.node
        .chain_fragment
        .write()
        .await
        .push(ghost.header.clone());
    assert_eq!(fragment_tip(&h).await, Some(*ghost.hash()));

    h.node.stop_run_after_replay_for_test = true;
    h.node.run().await.expect("startup");

    let ledger = point(tip);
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
    assert!(!h.node.chain_db.read().await.has_block(ghost.hash()));
    assert_eq!(
        fragment_tip(&h).await,
        Some(tip.1),
        "the header fragment is rolled back with the selection"
    );
}

/// Through `run`: a selection that already ends at the ledger tip is left alone.
#[tokio::test(flavor = "multi_thread")]
async fn run_leaves_a_selection_at_the_ledger_tip_untouched() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    h.node.stop_run_after_replay_for_test = true;
    h.node.run().await.expect("startup");
    assert_eq!(h.chain_db_tip_point().await, point(tip));
    assert!(h.node.chain_db.read().await.has_block(&tip.1));
    assert_eq!(gate_tip(&h), tip.0);
}

/// The second block of the chain, on `tip`, at a slot the pool does not lead: its slot,
/// number, bytes and hash. Its number in the header is 1. Only a strict
/// engine refuses that, so the harness is made one, and the refusal is a verdict on the
/// block, not the end of the forecast.
async fn block_of_no_leader(
    h: &mut Harness,
    tip: (u64, Hash32),
) -> (SlotNo, BlockNo, Vec<u8>, Hash32) {
    h.node.consensus.set_strict_verification(true);
    for slot in tip.0 + 1..tip.0 + 100 {
        let cbor = h.forge_at(Era::Conway, PV, slot, 2, tip.1).await;
        let block = h.decode(&cbor).expect("decodes");
        if let Err(e) = h.node.validate_peer_header_full(&block).await {
            assert!(super::refused::by_the_header_rules(&e), "{e}");
            return (block.slot(), block.block_number(), cbor, *block.hash());
        }
    }
    panic!("the pool leads every slot");
}

/// A VolatileDB block the settle step finds ahead of the ledger is not adopted,
/// even when the ledger would accept it: it stays stored, and the reselection
/// validates it. This one carries a header that fails Praos validation. (The startup
/// replay itself validates the ledger rules only, not headers: #1329.)
#[tokio::test(flavor = "multi_thread")]
async fn a_volatile_block_with_a_bad_header_is_not_adopted_by_the_settle_step() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    let (slot, number, cbor, hash) = block_of_no_leader(&mut h, tip).await;
    {
        let mut db = h.node.chain_db.write().await;
        db.add_block(hash, slot, number, tip.1, cbor)
            .expect("store");
    }

    h.node.settle_chain_db_with_ledger(&no_shutdown()).await;

    let ledger = point(tip);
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
    assert!(
        h.node.chain_db.read().await.has_block(&hash),
        "nothing has judged it yet"
    );
    h.node.reprocess_stored_blocks().await;
    assert_eq!(h.ledger_tip_point().await, ledger, "refused");
    assert_eq!(h.chain_db_tip_point().await, ledger);
    assert!(
        !h.node.chain_db.read().await.has_block(&hash),
        "the next start does not meet it"
    );
}

/// While the node runs, a refused block is kept out of chain selection in memory only:
/// how often that happens is up to the peers, and a removal rewrites the whole log.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_refused_while_the_node_runs_is_not_removed_from_the_log_at_once() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    h.node.settle_chain_db_with_ledger(&no_shutdown()).await;
    h.node.reprocess_stored_blocks().await;
    let (slot, number, cbor, hash) = block_of_no_leader(&mut h, tip).await;
    {
        let mut db = h.node.chain_db.write().await;
        db.add_block(hash, slot, number, tip.1, cbor)
            .expect("store");
        db.rollback_to_point(&point(tip)).expect("not selected");
    }
    h.node.reprocess_stored_blocks().await;
    assert_eq!(h.ledger_tip_point().await, point(tip), "refused");
    assert_eq!(h.chain_db_tip_point().await, point(tip));
    assert!(
        h.node.refused_blocks.lock().contains(&hash),
        "control: it was tried"
    );
    assert!(h.node.chain_db.read().await.has_block(&hash));
}

/// A replay that stopped short of a valid stored block for a reason of its own (a
/// read error) costs no block: no peer may have one we forged. It is on disk after the
/// settle step, and the reselection takes it without a peer.
#[tokio::test(flavor = "multi_thread")]
async fn a_valid_block_the_replay_did_not_reach_is_kept_and_selected_again() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, tip.0 + 1, tip.0 + 200, 2, tip.1)
        .await;
    let block = h.decode(&cbor).expect("decodes");
    {
        let mut db = h.node.chain_db.write().await;
        db.add_block(*block.hash(), SlotNo(slot), BlockNo(2), tip.1, cbor)
            .expect("store");
        db.persist().expect("persist");
    }

    h.node.settle_chain_db_with_ledger(&no_shutdown()).await;

    assert_eq!(h.chain_db_tip_point().await, point(tip), "cut");
    let image = tempfile::tempdir().expect("tempdir");
    super::startup_replay_tests::copy_crash_image(h.dir.path(), image.path());
    let node =
        super::era_tag_tests::build_node(image.path(), dugite_storage::StorageConfig::default());
    assert!(
        node.chain_db.read().await.has_block(block.hash()),
        "a crash now does not lose it"
    );
    h.node.reprocess_stored_blocks().await;
    let best = point((slot, *block.hash()));
    assert_eq!(h.ledger_tip_point().await, best);
    assert_eq!(h.chain_db_tip_point().await, best);
}

/// The ledger's own block must be on the CANONICAL chain before the selection is
/// cut: `rollback_to_point` falls back by slot and would cut to another block.
/// A stored FORK block is in the VolatileDB (it has block metadata) without being
/// on the selected chain, so the guard must not be "the block is stored".
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_tip_on_a_stored_fork_block_leaves_the_selection_alone() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    // The selected chain runs B1 -> G (a block the ledger cannot apply).
    let g = Hash32::from_bytes([0xAA; 32]);
    let g_slot = tip.0 + 500;
    // F: a real stored sibling of G on B1, at a lower slot, that the ledger sits on.
    let (f_slot, f_cbor) = h
        .honest_leader_block(Era::Conway, PV, tip.0 + 1, tip.0 + 200, 2, tip.1)
        .await;
    let f = h.decode(&f_cbor).expect("decodes");
    {
        let mut db = h.node.chain_db.write().await;
        db.add_block(g, SlotNo(g_slot), BlockNo(2), tip.1, vec![0xff])
            .expect("store G");
        db.add_block(*f.hash(), SlotNo(f_slot), f.block_number(), tip.1, f_cbor)
            .expect("store F");
        assert!(
            db.get_volatile_block_meta(f.hash()).is_some(),
            "F is a stored block"
        );
        assert!(
            !db.is_on_chain(f.hash()),
            "but a fork block, not on the chain"
        );
        assert!(db.is_on_chain(&g));
    }
    // The ledger sits on the fork block.
    h.node.ledger_state.write().await.tip.point = Point::Specific(SlotNo(f_slot), *f.hash());

    h.node.settle_chain_db_with_ledger(&no_shutdown()).await;

    assert!(
        h.node.chain_db.read().await.has_block(&g),
        "nothing was cut: the selected chain still holds G"
    );
    assert_eq!(h.chain_db_tip_point().await, point((g_slot, g)));
}

/// Builds a ledger that is BELOW the ImmutableDB tip: blocks B1..B6 applied with
/// k = 2 and flushed, then the ledger put back at B1. Returns the harness and
/// the ImmutableDB tip slot.
pub(super) async fn ledger_below_the_immutable_tip() -> (Harness, u64) {
    let mut h = Harness::new_with(PV, 2, dugite_storage::StorageConfig::default()).await;
    h.node.volatile_retain_override = Some(2);
    let mut tip = h.bootstrap(Era::Conway, PV).await;
    let at_b1 = h.node.ledger_state.read().await.clone();
    for n in 2..=7 {
        tip = super::startup_replay_tests::extend(&mut h, tip.0 + 1, n, tip.1).await;
        h.node.run_background_maintenance().await;
    }
    let imm = {
        let db = h.node.chain_db.read().await;
        db.get_immutable_tip_point()
            .and_then(|p| p.slot())
            .map(|s| s.0)
            .expect("blocks were flushed")
    };
    *h.node.ledger_state.write().await = at_b1;
    // As at a start.
    let mut db = h.node.chain_db.write().await;
    let visible = db.visible_volatile_blocks();
    db.hide_blocks(&visible);
    drop(db);
    (h, imm)
}

/// A ledger below the ImmutableDB tip is caught up over the final blocks, so the
/// horizon (anchored on the ledger) and the peers' intersection (the ChainDB
/// tip) cannot be 3k/f apart for good.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_below_the_immutable_tip_is_caught_up_over_the_final_blocks() {
    let (h, imm) = ledger_below_the_immutable_tip().await;
    assert!(h.ledger_tip_point().await.slot().map(|s| s.0) < Some(imm));

    h.node.settle_chain_db_with_ledger(&no_shutdown()).await;

    assert!(h.node.ledger_halted().is_none(), "no halt");
    let ledger_slot = h.ledger_tip_point().await.slot().map(|s| s.0);
    assert!(
        ledger_slot >= Some(imm),
        "the ledger reached the immutable tip"
    );
    assert_eq!(gate_tip(&h), ledger_slot.unwrap());
}

/// If the ledger cannot be brought up to the ImmutableDB tip the node halts
/// explicitly instead of parking every header for good.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_that_cannot_reach_the_immutable_tip_halts_the_node() {
    let mut h = Harness::new_with(PV, 2, dugite_storage::StorageConfig::default()).await;
    h.node.volatile_retain_override = Some(2);
    let tip = h.bootstrap(Era::Conway, PV).await;
    // ImmutableDB blocks the ledger cannot apply: their bytes do not decode.
    let mut prev = tip.1;
    for n in 2..=6u64 {
        let hash = Hash32::from_bytes([n as u8; 32]);
        h.node
            .chain_db
            .write()
            .await
            .add_block(hash, SlotNo(tip.0 + n), BlockNo(n), prev, vec![0x80])
            .expect("store");
        prev = hash;
    }
    h.node
        .chain_db
        .write()
        .await
        .shown()
        .flush_to_immutable_batch_retain(2, u64::MAX)
        .expect("flush");
    assert!(h
        .node
        .chain_db
        .read()
        .await
        .get_immutable_tip_point()
        .is_some());

    h.node.settle_chain_db_with_ledger(&no_shutdown()).await;

    assert!(h.node.ledger_halted().is_some(), "the node halts");
}

/// The ledger is AT the ImmutableDB tip's slot but on another block (a Byron EBB
/// shares its slot with the first main block of the epoch): by slot alone it
/// looks caught up. It must not pass for the final chain: the catch-up requires
/// the immutable tip itself, slot and hash, or the node halts.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_on_another_block_at_the_immutable_slot_is_not_caught_up() {
    let (h, imm) = ledger_below_the_immutable_tip().await;
    // The ledger sits at the immutable tip's slot on a block of its own.
    h.node.ledger_state.write().await.tip.point =
        Point::Specific(SlotNo(imm), Hash32::from_bytes([0xEE; 32]));

    h.node.settle_chain_db_with_ledger(&no_shutdown()).await;

    assert!(
        h.node.ledger_halted().is_some(),
        "a ledger that is not the immutable tip, by hash, halts the node"
    );
}

/// The catch-up over the ImmutableDB stops on shutdown instead of finishing a
/// long walk, and does not halt.
#[tokio::test(flavor = "multi_thread")]
async fn the_immutable_catch_up_stops_on_shutdown() {
    let (h, imm) = ledger_below_the_immutable_tip().await;
    let before = h.ledger_tip_point().await;
    let (_tx, rx) = tokio::sync::watch::channel(true);

    h.node.settle_chain_db_with_ledger(&rx).await;

    assert_eq!(h.ledger_tip_point().await, before, "nothing was applied");
    assert!(h.node.ledger_halted().is_none(), "and nothing halted");
    assert!(before.slot().map(|s| s.0) < Some(imm));
}

/// Through `run`: a ledger that cannot be caught up to the ImmutableDB tip makes
/// the node return the halt error, not run on.
#[tokio::test(flavor = "multi_thread")]
async fn run_returns_the_halt_error_when_the_ledger_cannot_reach_the_immutable_tip() {
    let mut h = Harness::new_with(PV, 2, dugite_storage::StorageConfig::default()).await;
    h.node.volatile_retain_override = Some(2);
    let tip = h.bootstrap(Era::Conway, PV).await;
    let mut prev = tip.1;
    for n in 2..=6u64 {
        let hash = Hash32::from_bytes([n as u8; 32]);
        h.node
            .chain_db
            .write()
            .await
            .add_block(hash, SlotNo(tip.0 + n), BlockNo(n), prev, vec![0x80])
            .expect("store");
        prev = hash;
    }
    h.node
        .chain_db
        .write()
        .await
        .shown()
        .flush_to_immutable_batch_retain(2, u64::MAX)
        .expect("flush");

    h.node.stop_run_after_replay_for_test = true;
    let err = h.node.run().await.expect_err("the node must not run on");

    assert!(
        err.to_string().contains("ledger halted"),
        "the halt error is returned: {err}"
    );
}
