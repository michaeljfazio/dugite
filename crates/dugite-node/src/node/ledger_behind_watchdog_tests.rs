//! The "ledger behind the ChainDB tip, not moving" watchdog (#1332).
//!
//! Stored blocks keep arriving above a stuck ledger. The node halts with an
//! error instead of letting the VolatileDB grow. The timeout is 300 s in
//! production (`LEDGER_BEHIND_STALL_TIMEOUT`, the longest "no ledger progress"
//! peer disconnect), counted as `timeout / interval` CONSECUTIVE ticks that saw
//! the ChainDB ahead and the ledger tip point unchanged. These tests run the
//! real watchdog task with millisecond values (20 ms ticks, 200 ms = 10 ticks).

use std::time::Duration;

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};

use super::era_tag_tests::Harness;
use super::{ledger_behind_ticks_needed, LedgerBehindTicks};

const PV: u64 = 10;
const TICK: Duration = Duration::from_millis(20);
const TIMEOUT: Duration = Duration::from_millis(200);

fn ahead_hash() -> Hash32 {
    Hash32::from_bytes([0xAA; 32])
}

/// Store a block far above `tip` in the ChainDB (it does not decode, so the
/// ledger can never apply it).
async fn put_chain_db_ahead(h: &Harness, tip: (u64, Hash32)) -> u64 {
    let slot = tip.0 + 1_000;
    h.node
        .chain_db
        .write()
        .await
        .add_block(ahead_hash(), SlotNo(slot), BlockNo(2), tip.1, vec![0xff])
        .expect("store");
    slot
}

async fn halted_within(h: &Harness, wait: Duration) -> bool {
    let deadline = std::time::Instant::now() + wait;
    while std::time::Instant::now() < deadline {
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
    assert_eq!(t.observe(&p2, false), 0, "not behind (or an LoE) resets");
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

    // Long enough for the cut (10 ticks) and several more periods.
    tokio::time::sleep(TIMEOUT * 4).await;

    assert!(
        h.node.ledger_halted().is_none(),
        "the selection is cut back, the node keeps running"
    );
    assert!(!h.node.chain_db.read().await.has_block(&ahead_hash()));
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
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while h.node.chain_db.read().await.has_block(&ahead_hash()) {
        assert!(
            std::time::Instant::now() < deadline,
            "the cut never happened"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The state recurs at the same ledger tip.
    put_chain_db_ahead(&h, tip).await;

    assert!(
        halted_within(&h, Duration::from_secs(5)).await,
        "the node must halt"
    );
    let reason = h.node.ledger_halted().unwrap();
    assert!(reason.contains("behind the ChainDB tip"), "{reason}");
    assert!(reason.contains("Restart the node"), "{reason}");
}

/// A ledger tip that is not on the ChainDB's chain is reproduced by the startup
/// replay, so a restart would loop: the remedy there is a re-import.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_off_the_chain_is_told_to_reimport_not_restart() {
    let (h, tip) = watched_harness().await;
    put_chain_db_ahead(&h, tip).await;
    h.node.ledger_state.write().await.tip.point =
        Point::Specific(SlotNo(tip.0), Hash32::from_bytes([0xEE; 32]));
    let _tx = start(&h);

    assert!(halted_within(&h, Duration::from_secs(5)).await);
    let reason = h.node.ledger_halted().unwrap();
    assert!(reason.contains("mithril-import"), "{reason}");
    assert!(!reason.contains("Restart the node"), "{reason}");
}

/// A ledger that keeps moving, however slowly, is never halted: every changed tip
/// resets the count.
#[tokio::test(flavor = "multi_thread")]
async fn a_slowly_progressing_ledger_is_not_halted() {
    let (h, tip) = watched_harness().await;
    put_chain_db_ahead(&h, tip).await;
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

/// Under a Genesis limit on eagerness the ledger is held back on purpose.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_held_back_by_the_loe_is_not_halted() {
    let (mut h, tip) = watched_harness().await;
    put_chain_db_ahead(&h, tip).await;
    let (_gsm_tx, gsm_rx) = tokio::sync::watch::channel(crate::gsm::GsmSnapshot {
        state: crate::gsm::GenesisSyncState::Syncing,
        loe_slot: Some(5),
    });
    h.node.gsm_snapshot_rx = gsm_rx;
    let _tx = start(&h);
    assert!(
        !halted_within(&h, Duration::from_millis(800)).await,
        "the LoE holds the ledger back by design"
    );
}

/// An LoE that lifts after a hold longer than the timeout does not halt the node
/// on the first tick: the count starts again from the lift. (A ledger that then
/// really stays stuck is still halted.)
#[tokio::test(flavor = "multi_thread")]
async fn a_lifted_loe_gives_the_ledger_a_full_timeout() {
    let (mut h, tip) = watched_harness().await;
    put_chain_db_ahead(&h, tip).await;
    let (gsm_tx, gsm_rx) = tokio::sync::watch::channel(crate::gsm::GsmSnapshot {
        state: crate::gsm::GenesisSyncState::Syncing,
        loe_slot: Some(5),
    });
    h.node.gsm_snapshot_rx = gsm_rx;
    let _tx = start(&h);
    // Held for twice the timeout.
    tokio::time::sleep(TIMEOUT * 2).await;
    gsm_tx.send_replace(crate::gsm::GsmSnapshot {
        state: crate::gsm::GenesisSyncState::CaughtUp,
        loe_slot: None,
    });
    assert!(
        !halted_within(&h, TIMEOUT / 2).await,
        "no halt before a full timeout has passed since the lift"
    );
    // A ledger that stays stuck after the lift is acted on after a full timeout:
    // the selection is cut back to the ledger tip.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while h.node.chain_db.read().await.has_block(&ahead_hash()) {
        assert!(
            std::time::Instant::now() < deadline,
            "a ledger that stays stuck after the lift must be acted on"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A node idle at tip for longer than the timeout, then a block that is the
/// ChainDB tip for a moment before the apply takes it: not a halt.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_arriving_after_a_long_idle_is_not_a_halt() {
    let (h, tip) = watched_harness().await;
    let _tx = start(&h);
    tokio::time::sleep(TIMEOUT * 2).await;

    let slot = put_chain_db_ahead(&h, tip).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.node.ledger_state.write().await.tip.point = Point::Specific(SlotNo(slot), ahead_hash());

    assert!(
        !halted_within(&h, Duration::from_millis(800)).await,
        "a block applied within a few ticks of arriving must not halt the node"
    );
}

/// A tick that runs late (the process was frozen, or the ledger lock was held
/// across a long apply) after a long idle sees the ChainDB ahead once: one
/// observation is not a stall.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_tick_after_a_freeze_is_not_a_halt() {
    let (h, tip) = watched_harness().await;
    let _tx = start(&h);
    tokio::time::sleep(TIMEOUT * 2).await;

    let slot = put_chain_db_ahead(&h, tip).await;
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
/// truncated to its parent, the serving peer reported. Before, only the ledger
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
    let (reported, kind) = h.peer_rx.try_recv().expect("the serving peer is reported");
    assert_eq!(
        (reported, kind),
        (
            peer,
            super::connection_lifecycle::PeerFailureKind::ProtocolFault
        )
    );
    let _tx = start(&h);
    assert!(
        !halted_within(&h, Duration::from_millis(800)).await,
        "nothing is left for the watchdog"
    );
}
