//! The "ledger behind the ChainDB tip, not moving" watchdog (#1332).
//!
//! Stored blocks keep arriving above a stuck ledger. The node halts with an
//! error instead of letting the VolatileDB grow. The timeout is 300 s in
//! production (`LEDGER_BEHIND_STALL_TIMEOUT`, the longest "no ledger progress"
//! peer disconnect), counted as `timeout / interval` CONSECUTIVE ticks that saw
//! the ChainDB ahead and the ledger tip point unchanged. These tests run the
//! real watchdog task with millisecond values (20 ms ticks, 200 ms = 10 ticks).

use std::sync::Arc;
use std::time::Duration;

use dugite_consensus::loe::LoeState;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};

use super::era_tag_tests::Harness;
use super::{ledger_behind_ticks_needed, LedgerBehindTicks};
use crate::gsm::{GenesisSyncState, GsmSnapshot};

const PV: u64 = 10;
const TICK: Duration = Duration::from_millis(20);
const TIMEOUT: Duration = Duration::from_millis(200);
/// How long a multi-thread test waits for a cut or a halt it expects: a hang
/// guard, far above the 200 ms the watchdog needs, so CPU load on the host
/// cannot fail it; a cut or halt that never comes still fails the test.
const HANG_GUARD: Duration = Duration::from_secs(30);

fn ahead_hash() -> Hash32 {
    Hash32::from_bytes([0xAA; 32])
}

/// Store a block far above `tip` in the ChainDB (it does not decode, so the
/// ledger can never apply it).
async fn put_chain_db_ahead(h: &Harness, tip: (u64, Hash32)) -> u64 {
    put_chain_db_ahead_as(h, tip, ahead_hash()).await
}

async fn put_chain_db_ahead_as(h: &Harness, tip: (u64, Hash32), hash: Hash32) -> u64 {
    let slot = tip.0 + 1_000;
    h.node
        .chain_db
        .write()
        .await
        .add_block(hash, SlotNo(slot), BlockNo(2), tip.1, vec![0xff])
        .expect("store");
    slot
}

/// Wait until the ChainDB selection ends at `point` (the cut happened).
async fn wait_for_selection_at(h: &Harness, point: &Point) {
    let deadline = tokio::time::Instant::now() + HANG_GUARD;
    while h.chain_db_tip_point().await != *point {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the cut never happened"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Polls on the tokio clock, so on a paused clock `wait` is watchdog time, not
/// wall time.
async fn halted_within(h: &Harness, wait: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + wait;
    while tokio::time::Instant::now() < deadline {
        if h.node.ledger_halted().is_some() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

async fn watched_harness() -> (Harness, (u64, Hash32)) {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    (h, tip)
}

/// The tests whose claim is about watchdog TIME (a tick cadence against a tick
/// count) run on a paused clock, where CPU load cannot stretch the gap between
/// two of the test's steps into extra watchdog ticks. A paused clock needs a
/// current-thread runtime, on which block apply (`block_in_place`) cannot run,
/// so the ledger tip is set by hand to a block stored as the ChainDB tip,
/// which is the state the bootstrap apply leaves behind.
async fn paused_harness() -> (Harness, (u64, Hash32)) {
    let h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let hash = Hash32::from_bytes([0x11; 32]);
    h.node
        .chain_db
        .write()
        .await
        .add_block(hash, SlotNo(1), BlockNo(1), Hash32::ZERO, vec![0xff])
        .expect("store");
    let tip = Point::Specific(SlotNo(1), hash);
    h.node.ledger_state.write().await.tip.point = tip.clone();
    assert_eq!(
        h.chain_db_tip_point().await,
        tip,
        "the ledger is at the tip"
    );
    (h, (1, hash))
}

/// The ChainDB selection ends at the block `put_chain_db_ahead` stored.
async fn assert_selection_ahead(h: &Harness, slot: u64) {
    assert_eq!(
        h.chain_db_tip_point().await,
        Point::Specific(SlotNo(slot), ahead_hash()),
        "the ChainDB selection is at the stored block"
    );
}

fn start(h: &Harness) -> tokio::sync::watch::Sender<bool> {
    let (tx, rx) = tokio::sync::watch::channel(false);
    h.node.spawn_ledger_behind_watchdog(TICK, TIMEOUT, rx);
    tx
}

#[test]
fn the_tick_counter_needs_consecutive_stuck_observations() {
    assert_eq!(
        ledger_behind_ticks_needed(Duration::from_secs(30), Duration::from_secs(300)),
        10
    );
    let p1 = Point::Specific(SlotNo(1), Hash32::from_bytes([1; 32]));
    let p2 = Point::Specific(SlotNo(2), Hash32::from_bytes([2; 32]));
    let mut t = LedgerBehindTicks::default();
    assert_eq!(
        t.observe(&p1, true),
        0,
        "the first observation only records"
    );
    assert_eq!(t.observe(&p1, true), 1);
    assert_eq!(t.observe(&p1, true), 2);
    assert_eq!(t.observe(&p2, true), 0, "a moved tip resets");
    assert_eq!(t.observe(&p2, true), 1);
    assert_eq!(t.observe(&p2, false), 0, "not behind resets");
    assert_eq!(
        t.observe(&p2, true),
        1,
        "and counting restarts from the next tick"
    );
}

/// Defence in depth: before stopping the node the watchdog cuts the ChainDB
/// selection back to the ledger tip, when the ledger's own block is on the chain.
/// Whatever left the selection ahead is dropped and fetched again; no halt.
#[tokio::test(flavor = "multi_thread")]
async fn a_stuck_ledger_has_the_selection_cut_back_before_any_halt() {
    let (h, tip) = watched_harness().await;
    put_chain_db_ahead(&h, tip).await;
    let _tx = start(&h);

    // The cut (10 ticks), waited for under the hang guard, then several more
    // periods in which a halt would show.
    wait_for_selection_at(&h, &Point::Specific(SlotNo(tip.0), tip.1)).await;
    tokio::time::sleep(TIMEOUT * 2).await;

    assert!(
        h.node.ledger_halted().is_none(),
        "the selection is cut back, the node keeps running"
    );
    assert!(
        h.node.chain_db.read().await.has_block(&ahead_hash()),
        "the block stays stored (as a fork): Haskell's ChainSel never deletes stored blocks"
    );
    {
        let mut db = h.node.chain_db.write().await;
        db.schedule_gc_for_test(SlotNo(tip.0));
        db.expire_gc_schedule_for_test();
        assert!(db.gc_volatile_is_due(), "control: a GC does run");
        db.gc_volatile();
        assert!(!db.gc_volatile_is_due(), "control: and it ran");
        assert!(
            db.has_block(&ahead_hash()),
            "and a GC keeps it: without it a child that arrives has no parent"
        );
    }
    assert_eq!(
        h.chain_db_tip_point().await,
        Point::Specific(SlotNo(tip.0), tip.1),
        "the selection ends at the ledger tip"
    );
}

/// If the cut does not help (the ChainDB is ahead of the SAME ledger tip again),
/// the node halts, and names the restart as the remedy while the ledger tip is on
/// the chain.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_still_stuck_after_the_cut_halts_the_node() {
    let (h, tip) = watched_harness().await;
    put_chain_db_ahead(&h, tip).await;
    let _tx = start(&h);
    // Wait for the cut.
    wait_for_selection_at(&h, &Point::Specific(SlotNo(tip.0), tip.1)).await;
    // The state recurs at the same ledger tip (another block above it).
    put_chain_db_ahead_as(&h, tip, Hash32::from_bytes([0xBB; 32])).await;

    assert!(halted_within(&h, HANG_GUARD).await, "the node must halt");
    let reason = h.node.ledger_halted().unwrap();
    assert!(reason.contains("behind the ChainDB tip"), "{reason}");
    assert!(reason.contains("Restart the node"), "{reason}");
}

/// A start takes only a ledger snapshot that is on the ChainDB's chain, so a restart
/// also clears a ledger tip that is not: it comes first, and the re-import only if the
/// halt comes back.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_off_the_chain_is_told_to_restart_and_then_to_reimport() {
    let (h, tip) = watched_harness().await;
    put_chain_db_ahead(&h, tip).await;
    h.node.ledger_state.write().await.tip.point =
        Point::Specific(SlotNo(tip.0), Hash32::from_bytes([0xEE; 32]));
    let _tx = start(&h);

    assert!(halted_within(&h, HANG_GUARD).await);
    let reason = h.node.ledger_halted().unwrap();
    assert!(reason.contains("is not on the ChainDB's chain"), "{reason}");
    let restart = reason.find("Restart the node").expect("a restart first");
    let reimport = reason.find("mithril-import").expect("then a re-import");
    assert!(restart < reimport, "{reason}");
}

/// A ledger that keeps moving, however slowly, is never halted: every changed tip
/// resets the count.
#[tokio::test(start_paused = true)]
async fn a_slowly_progressing_ledger_is_not_halted() {
    let (h, tip) = paused_harness().await;
    let slot = put_chain_db_ahead(&h, tip).await;
    assert_selection_ahead(&h, slot).await;
    let _tx = start(&h);
    for i in 1..=15u64 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        h.node.ledger_state.write().await.tip.point =
            Point::Specific(SlotNo(tip.0 + i), Hash32::from_bytes([i as u8; 32]));
    }
    assert!(
        h.node.ledger_halted().is_none(),
        "progress must reset the count"
    );
}

/// Publish a Genesis limit on eagerness as the GSM actor does: the peers agree on
/// nothing past the origin, so at most `k` blocks may be selected.
fn publish_limit(h: &mut Harness, k: u64) -> tokio::sync::watch::Sender<GsmSnapshot> {
    h.node.loe_out.store(Arc::new(LoeState::Fragment {
        anchor: None,
        entries: Vec::new(),
        k,
    }));
    let (tx, rx) = tokio::sync::watch::channel(GsmSnapshot {
        state: GenesisSyncState::Syncing,
        loe_slot: Some(0),
        genesis_mode: true,
    });
    h.node.gsm_snapshot_rx = rx;
    tx
}

/// A Genesis limit on eagerness holds back the selection, never the ledger: a
/// selection AHEAD of the ledger is a stall under it too. It is cut back once, and
/// a second stall at the same ledger tip halts the node.
#[tokio::test(start_paused = true)]
async fn a_stall_under_a_genesis_limit_is_cut_back_and_then_halts() {
    let (mut h, tip) = paused_harness().await;
    let _gsm = publish_limit(&mut h, 40);
    let slot = put_chain_db_ahead(&h, tip).await;
    assert_selection_ahead(&h, slot).await;
    let _tx = start(&h);

    wait_for_selection_at(&h, &Point::Specific(SlotNo(tip.0), tip.1)).await;
    assert!(h.node.ledger_halted().is_none(), "the cut comes first");

    let again = Hash32::from_bytes([0xBB; 32]);
    let slot = put_chain_db_ahead_as(&h, tip, again).await;
    assert_eq!(
        h.chain_db_tip_point().await,
        Point::Specific(SlotNo(slot), again),
        "the selection is ahead again"
    );
    assert!(halted_within(&h, HANG_GUARD).await, "the node must halt");
    let reason = h.node.ledger_halted().unwrap();
    assert!(reason.contains("behind the ChainDB tip"), "{reason}");
}

/// A limit that comes and goes during a stall does not start the count again.
#[tokio::test(start_paused = true)]
async fn a_limit_that_moves_does_not_restart_the_count() {
    let (mut h, tip) = paused_harness().await;
    let gsm = publish_limit(&mut h, 40);
    let limited = *gsm.borrow();
    let free = GsmSnapshot {
        state: GenesisSyncState::CaughtUp,
        loe_slot: None,
        ..limited
    };
    gsm.send_replace(free);
    let slot = put_chain_db_ahead(&h, tip).await;
    let _tx = start(&h);
    tokio::time::sleep(TIMEOUT / 2).await;
    gsm.send_replace(limited);
    tokio::time::sleep(TIMEOUT / 4).await;
    gsm.send_replace(free);
    assert_selection_ahead(&h, slot).await;
    // The tenth stuck tick comes one timeout after the start.
    tokio::time::sleep(TIMEOUT / 4 + TICK * 2).await;
    assert_eq!(
        h.chain_db_tip_point().await,
        Point::Specific(SlotNo(tip.0), tip.1),
        "cut back one timeout after the start"
    );
}

/// A block beyond the limit is stored and not selected. However long that lasts,
/// the ledger is not behind: no cut and no halt.
#[tokio::test(start_paused = true)]
async fn a_block_the_limit_defers_is_no_stall() {
    let (mut h, tip) = paused_harness().await;
    let at_tip = Point::Specific(SlotNo(tip.0), tip.1);
    let _gsm = publish_limit(&mut h, 1);
    put_chain_db_ahead(&h, tip).await;
    assert!(h.node.chain_db.read().await.has_block(&ahead_hash()));
    assert_eq!(
        h.chain_db_tip_point().await,
        at_tip,
        "the second block is beyond a limit of one"
    );
    let _tx = start(&h);

    assert!(!halted_within(&h, TIMEOUT * 4).await, "no halt");
    assert_eq!(h.chain_db_tip_point().await, at_tip);
    assert!(
        !h.node.reselect.take(),
        "no cut: it would have asked for a reselection"
    );

    // Control: only the limit held the block back.
    h.node.loe_out.store(Arc::new(LoeState::Disabled));
    let free = Hash32::from_bytes([0xBB; 32]);
    let slot = put_chain_db_ahead_as(&h, tip, free).await;
    assert_eq!(
        h.chain_db_tip_point().await,
        Point::Specific(SlotNo(slot), free)
    );
}

/// A node idle at tip for longer than the timeout, then a block that is the
/// ChainDB tip for a moment before the apply takes it: not a halt.
#[tokio::test(start_paused = true)]
async fn a_block_arriving_after_a_long_idle_is_not_a_halt() {
    let (h, tip) = paused_harness().await;
    let _tx = start(&h);
    tokio::time::sleep(TIMEOUT * 2).await;

    let slot = put_chain_db_ahead(&h, tip).await;
    assert_selection_ahead(&h, slot).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.node.ledger_state.write().await.tip.point = Point::Specific(SlotNo(slot), ahead_hash());

    assert!(
        !halted_within(&h, Duration::from_millis(800)).await,
        "a block applied within a few ticks of arriving must not halt the node"
    );
    // Nor was the selection cut back under it (the watchdog's step before a halt).
    assert_selection_ahead(&h, slot).await;
}

/// A tick that runs late (the process was frozen, or the ledger lock was held
/// across a long apply) after a long idle sees the ChainDB ahead once: one
/// observation is not a stall.
#[tokio::test(start_paused = true)]
async fn a_late_tick_after_a_freeze_is_not_a_halt() {
    let (h, tip) = paused_harness().await;
    let _tx = start(&h);
    tokio::time::sleep(TIMEOUT * 2).await;

    let slot = put_chain_db_ahead(&h, tip).await;
    assert_selection_ahead(&h, slot).await;
    // Hold the ledger lock for far longer than the timeout: the tick is stuck on
    // it, then resumes the moment the lock is released.
    let guard = h.node.ledger_state.write().await;
    tokio::time::sleep(TIMEOUT * 3).await;
    drop(guard);
    tokio::time::sleep(Duration::from_millis(40)).await;
    h.node.ledger_state.write().await.tip.point = Point::Specific(SlotNo(slot), ahead_hash());

    assert!(
        !halted_within(&h, Duration::from_millis(800)).await,
        "one late tick must not halt the node"
    );
    // Nor cut the selection back (the watchdog's step before a halt).
    assert_selection_ahead(&h, slot).await;
}

/// A ledger at the ChainDB tip (an idle node at tip) is never halted.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_at_the_chain_db_tip_is_not_halted() {
    let (h, _tip) = watched_harness().await;
    let _tx = start(&h);
    assert!(!halted_within(&h, Duration::from_millis(800)).await);
}

/// A block the deferred Phase-2 flush finds block-fatal (path:
/// `flush_pending_phase2`, `DUGITE_DEFER_PHASE2_WINDOW`): the ledger has been
/// rolled back to the last confirmed block, and the block must be rejected as the
/// synchronous apply path rejects a ledger failure: cached invalid, the selection
/// truncated to its parent, the serving peer held to it. Before, only the ledger
/// moved: the block stayed the selected tip above a ledger that would never apply
/// it (the refetch is `AlreadyKnown`), so one invalid block from a peer left the
/// node stuck, and the watchdog halted it.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_the_deferred_phase_2_flush_rejects_is_not_left_on_the_chain() {
    let (mut h, tip) = watched_harness().await;
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, tip.0 + 1, tip.0 + 200, 2, tip.1)
        .await;
    let block = h.decode(&cbor).expect("decodes");
    let peer: std::net::SocketAddr = "127.0.0.1:3555".parse().unwrap();
    h.node
        .stored_block_peers
        .lock()
        .record(block.hash(), &cbor, peer);
    h.node
        .chain_db
        .write()
        .await
        .add_block(
            *block.hash(),
            SlotNo(slot),
            block.block_number(),
            tip.1,
            cbor,
        )
        .expect("store");
    assert_eq!(
        h.chain_db_tip_point().await,
        Point::Specific(SlotNo(slot), *block.hash())
    );
    let parent = Point::Specific(SlotNo(tip.0), tip.1);
    let error = dugite_ledger::state::LedgerError::Phase2CollectErrors {
        slot,
        tx_hash: "00".into(),
        error: "collect".into(),
    };

    h.node
        .reject_phase2_fatal_block(&block, &error, &parent)
        .await;

    assert_eq!(h.chain_db_tip_point().await, parent, "selection truncated");
    assert!(
        h.is_marked_invalid(block.hash()).await,
        "cached invalid (its body is bound to its header)"
    );
    super::deferred_phase2_tests::assert_forgiven_once(&mut h, peer, &block).await;
}

/// The cut reads the ledger tip before it takes the ChainDB write lock; the apply
/// loop can advance the ledger in between. The cut must re-check under the lock
/// and abandon: deleting blocks the ledger has applied would corrupt the node.
/// Here a ChainDB read guard holds the cut waiting for the write lock until the
/// ledger has applied the block that was ahead; the cut must then NOT run.
#[tokio::test(flavor = "multi_thread")]
async fn the_cut_does_not_delete_a_block_the_ledger_applied_in_the_meantime() {
    let (h, tip) = watched_harness().await;
    let slot = put_chain_db_ahead(&h, tip).await;
    let _tx = start(&h);

    // Hold the ChainDB for reading: the watchdog still observes, but its cut (a
    // write) waits here once the count is reached.
    let guard = h.node.chain_db.read().await;
    tokio::time::sleep(TIMEOUT * 3).await;
    // The apply loop catches up: the ledger now applies the block that was ahead.
    h.node.ledger_state.write().await.tip.point = Point::Specific(SlotNo(slot), ahead_hash());
    drop(guard);
    tokio::time::sleep(TIMEOUT * 2).await;

    assert!(
        h.node.chain_db.read().await.has_block(&ahead_hash()),
        "a block the ledger has applied must not be cut out of the ChainDB"
    );
    assert_eq!(
        h.chain_db_tip_point().await,
        Point::Specific(SlotNo(slot), ahead_hash())
    );
    assert!(h.node.ledger_halted().is_none());
}

/// After the cut nothing is deleted and nothing is disconnected: the next block
/// that extends the cut blocks reaches the real fetch path (`apply_fetched_block`),
/// chain selection prefers the fork through them again, and the fork switch
/// re-applies the blocks with the full ledger rules. The ledger then catches up.
#[tokio::test(flavor = "multi_thread")]
async fn after_the_cut_the_blocks_are_applied_again_when_a_child_arrives() {
    let (mut h, b1) = watched_harness().await;
    // B2: an honest block, stored and selected, that the ledger never applied.
    let (s2, c2) = h
        .honest_leader_block(Era::Conway, PV, b1.0 + 1, b1.0 + 200, 2, b1.1)
        .await;
    let b2 = h.decode(&c2).expect("decodes");
    h.node
        .chain_db
        .write()
        .await
        .add_block(*b2.hash(), SlotNo(s2), b2.block_number(), b1.1, c2)
        .expect("store");
    let b1_point = Point::Specific(SlotNo(b1.0), b1.1);
    assert_eq!(
        h.chain_db_tip_point().await,
        Point::Specific(SlotNo(s2), *b2.hash())
    );
    // B3, a child of B2, to be delivered afterwards.
    let (s3, c3) = h
        .honest_leader_block(Era::Conway, PV, s2 + 1, s2 + 200, 3, *b2.hash())
        .await;
    let _tx = start(&h);
    wait_for_selection_at(&h, &b1_point).await;
    assert!(h.node.ledger_halted().is_none(), "cut, not halted");
    assert_eq!(
        h.ledger_tip_point().await,
        b1_point,
        "the ledger is still at B1"
    );

    // The child arrives through the real fetch path.
    let b3 = h.deliver(&c3).await;

    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(s3), *b3.hash()),
        "B2 and B3 are applied again"
    );
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
}

/// The deferred Phase-2 flush (`flush_pending_phase2`, call site and all) finds a
/// block-fatal collection error: the block must leave the chain, be cached
/// invalid and its peer held to it, not only the ledger rolled back.
#[tokio::test(flavor = "multi_thread")]
async fn the_deferred_phase_2_flush_rejects_a_block_with_a_fatal_collect_error() {
    use super::body_binding_tests::{forge_with, missing_input_spend};
    let (mut h, tip) = watched_harness().await;
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, tip.0 + 1, tip.0 + 200, 2, tip.1)
        .await;
    // A block that carries a transaction, so a work item has something to refer to.
    let cbor = forge_with(&mut h, slot, 2, tip.1, vec![missing_input_spend()]).await;
    let block = h.decode(&cbor).expect("decodes");
    let peer: std::net::SocketAddr = "127.0.0.1:3556".parse().unwrap();
    h.node
        .stored_block_peers
        .lock()
        .record(block.hash(), &cbor, peer);
    h.node
        .chain_db
        .write()
        .await
        .add_block(
            *block.hash(),
            SlotNo(slot),
            block.block_number(),
            tip.1,
            cbor,
        )
        .expect("store");
    let parent = Point::Specific(SlotNo(tip.0), tip.1);
    assert_eq!(
        h.chain_db_tip_point().await,
        Point::Specific(SlotNo(slot), *block.hash())
    );
    // A deferred window of one block whose only transaction cannot be collected
    // (no transaction bytes): `MissingTxCbor`, a block-fatal collect error in
    // Babbage and later.
    let item = dugite_ledger::plutus::Phase2WorkItem {
        tx_idx: 0,
        is_valid: true,
        tx_cbor: Vec::new(),
        utxo_pairs: Vec::new(),
        cost_models_cbor: None,
        max_ex: (1, 1),
        slot_config: dugite_ledger::plutus::SlotConfig::default(),
        protocol_major: 10,
        era: Era::Conway,
        utxo_complete: true,
    };
    h.node.pending_phase2 = vec![super::PendingPhase2 {
        block: Box::new(block.clone()),
        items: vec![item],
        parent: parent.clone(),
    }];
    h.node.pending_phase2_anchor = Some(parent.clone());
    h.node.defer_phase2_window = 4;

    h.node.flush_pending_phase2(false, None).await;

    assert_eq!(
        h.node.defer_phase2_window, 0,
        "the flush reached its fatal arm"
    );
    assert_eq!(h.chain_db_tip_point().await, parent, "selection truncated");
    assert!(h.is_marked_invalid(block.hash()).await, "cached invalid");
    super::deferred_phase2_tests::assert_forgiven_once(&mut h, peer, &block).await;
}

/// A ledger tip BELOW the ImmutableDB tip is not cut: rolling the volatile chain
/// back to a point that is not on it would drain the whole volatile chain. The
/// node halts instead and the volatile chain is untouched.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_below_the_immutable_tip_halts_without_a_cut() {
    let (h, _imm) = super::ledger_anchor_tests::ledger_below_the_immutable_tip().await;
    let before = h.chain_db_tip_point().await;
    let counts = |db: &dugite_storage::ChainDB| {
        (
            db.volatile_block_count(),
            db.volatile_selected_chain_count(),
        )
    };
    let stored = counts(&*h.node.chain_db.read().await);
    assert!(stored.0 > 0);
    let _tx = start(&h);

    assert!(halted_within(&h, HANG_GUARD).await, "the node must halt");
    assert_eq!(
        h.chain_db_tip_point().await,
        before,
        "the selection is untouched"
    );
    assert_eq!(
        counts(&*h.node.chain_db.read().await),
        stored,
        "no rollback ran: nothing was deleted or unselected"
    );
}
