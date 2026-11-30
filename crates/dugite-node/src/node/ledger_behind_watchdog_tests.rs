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

/// The real task halts a node whose ledger is stuck behind the ChainDB, and
/// names the restart as the remedy while the ledger tip is on the chain.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_stuck_behind_the_chain_db_halts_the_node() {
    let (h, tip) = watched_harness().await;
    put_chain_db_ahead(&h, tip).await;
    let _tx = start(&h);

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
    assert!(
        halted_within(&h, Duration::from_secs(5)).await,
        "a ledger that stays stuck after the lift is halted"
    );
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
