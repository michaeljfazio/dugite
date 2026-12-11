//! The forger runs one leadership check per slot, never for an older slot.
//!
//! Haskell's forging loop (ouroboros-consensus 5.4.0.1,
//! `NodeKernel.forkBlockForging`) is a `Watcher` on the current-slot variable
//! (`knownSlotWatcher`, `blockUntilChanged`). It runs once per slot CHANGE, and
//! the variable written by the wall-clock thread
//! (`BlockchainTime/WallClock/HardFork.hs`) never decreases: a missed slot is
//! skipped, never replayed. A tick timer has neither property. After a process
//! stall tokio's default `Burst` ticker delivered one tick per missed second at
//! once, each re-entered the same wall-clock slot, and the forger signed several
//! distinct blocks for it with one key.
//!
//! These tests drive the real forge path, `Node::try_forge_block_at`, and the
//! real ticker constructor, `new_forge_ticker`.

use std::sync::atomic::Ordering;
use std::time::Duration;

use dugite_primitives::era::Era;
use dugite_primitives::time::SlotNo;

use super::era_tag_tests::Harness;

const PV: u64 = 10;
/// `ceil(3k/f)` for the harness's k = 40, f = 1/2.
const STABILITY_WINDOW: u64 = 240;

fn leader_checks(h: &Harness) -> u64 {
    h.node.metrics.leader_checks_total.load(Ordering::Relaxed)
}
fn forged(h: &Harness) -> u64 {
    h.node.metrics.blocks_forged.load(Ordering::Relaxed)
}
fn battles(h: &Harness) -> u64 {
    h.node
        .metrics
        .forge_slot_battles_total
        .load(Ordering::Relaxed)
}

async fn forging_node() -> (Harness, u64) {
    let mut h = Harness::new(PV).await;
    let (tip_slot, _) = h.bootstrap(Era::Conway, PV).await;
    h.enable_forging().await;
    (h, tip_slot)
}

/// A stall of N seconds delivers N back-to-back ticks under `Burst`; every one
/// re-read the same wall-clock slot. Live: 85, 14, 14, 8, 27 and 59 leadership
/// checks for one slot, and up to four distinct blocks signed for it. Once the
/// slot has been checked and its block forged, the rest of the burst must do
/// nothing: no check, no second block, no slot battle against our own block.
#[tokio::test(flavor = "multi_thread")]
async fn a_burst_of_ticks_after_a_stall_forges_one_block_for_the_slot() {
    let (mut h, tip) = forging_node().await;
    let (slot, _) = h
        .forge_first_block_in(tip + 1, tip + 100)
        .await
        .expect("the pool leads some slot");
    let checks = leader_checks(&h);
    let blocks = forged(&h);
    assert_eq!(blocks, 1, "exactly one block so far");
    let tip_after = h.ledger_tip_point().await;

    // The backlog: 85 ticks, all in the slot just forged.
    for _ in 0..85 {
        h.node.try_forge_block_at(SlotNo(slot)).await;
    }

    assert_eq!(leader_checks(&h), checks, "no further leadership check");
    assert_eq!(forged(&h), blocks, "no second block signed for the slot");
    assert_eq!(battles(&h), 0, "no slot battle against our own block");
    assert_eq!(h.ledger_tip_point().await, tip_after);
    assert_eq!(h.chain_db_tip_point().await, tip_after);
}

/// Two ticks inside one slot (timer jitter, or a one-second tick over a longer
/// slot) run one leadership check; a slot before the last checked one runs none
/// (a wall clock stepped back; Haskell's slot variable never decreases).
#[tokio::test(flavor = "multi_thread")]
async fn a_double_tick_in_one_slot_runs_one_leadership_check() {
    let (mut h, tip) = forging_node().await;
    assert_eq!(leader_checks(&h), 0);

    h.node.try_forge_block_at(SlotNo(tip + 5)).await;
    h.node.try_forge_block_at(SlotNo(tip + 5)).await;
    assert_eq!(leader_checks(&h), 1, "one check for one slot");

    // An older slot is never checked.
    h.node.try_forge_block_at(SlotNo(tip + 4)).await;
    h.node.try_forge_block_at(SlotNo(tip + 1)).await;
    assert_eq!(
        leader_checks(&h),
        1,
        "a slot behind the last one is skipped"
    );
}

/// A slot that exits before the leadership check (here the catch-up gate) does
/// not spend the slot: nothing was checked.
#[tokio::test(flavor = "multi_thread")]
async fn a_slot_skipped_by_the_catch_up_gate_is_not_spent() {
    let (mut h, tip) = forging_node().await;
    h.node
        .try_forge_block_at(SlotNo(tip + 1 + STABILITY_WINDOW))
        .await;
    assert_eq!(leader_checks(&h), 0);
    assert_eq!(h.node.last_leadership_slot, None);
}

/// The ticker drops the ticks a stall made it miss. Under tokio's default
/// `Burst` a 188 s stall (the live one) leaves 188 ticks ready at once; the
/// forge ticker must leave at most the one that fires now.
#[tokio::test(start_paused = true)]
async fn the_forge_ticker_skips_the_ticks_a_stall_missed() {
    let mut ticker = super::new_forge_ticker(None);
    ticker.tick().await; // the immediate first tick, as the run loop consumes it

    tokio::time::advance(Duration::from_secs(188)).await;

    let mut ready = 0u32;
    while tokio::time::timeout(Duration::ZERO, ticker.tick())
        .await
        .is_ok()
    {
        ready += 1;
        assert!(ready < 1000, "the ticker never stops firing");
    }
    assert_eq!(ready, 1, "one tick after the stall, not a backlog");
}
