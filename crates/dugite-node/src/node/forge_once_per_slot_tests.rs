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
//! These tests drive the real forge path, `Node::try_forge_block_at`. The clock
//! that wakes it at slot boundaries is tested in `forge_clock_tests`.

use std::sync::atomic::Ordering;
use std::time::Duration;

use dugite_primitives::era::Era;
use dugite_primitives::time::SlotNo;

use super::era_tag_tests::Harness;
use super::forge_clock::{spawn_slot_clock, CheckTime, CheckTimes, ForgeClock};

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
    assert_eq!(h.node.leadership.last_slot, None);
}

fn missed(h: &Harness) -> u64 {
    let metrics = &h.node.metrics;
    metrics.forge_slots_missed_total.load(Ordering::Relaxed)
}

/// How many checks say how late they were.
fn assert_delays_recorded(h: &Harness, count: u64) {
    let text = h.node.metrics.to_prometheus();
    let line = format!("dugite_forge_check_delay_ms_count {count}\n");
    assert!(text.contains(&line), "not {count} delays");
}

/// A slot that began while nothing was to be checked, and is checked after all because a SIGHUP
/// turned forging on: the check did not wait for the node.
#[test]
fn a_check_that_a_sighup_makes_due_has_no_delay() {
    let mut times = CheckTimes::default();
    let began = tokio::time::Instant::now();
    times.slot_began(SlotNo(5), Some(began));
    times.not_due();
    let (delay, missed) = (None, 0);
    assert_eq!(times.check_begins(5), CheckTime { delay, missed });

    times.slot_began(SlotNo(6), Some(began));
    assert!(times.check_begins(6).delay.is_some(), "control");
}

/// A check that waits for the ledger, as during the application of a block, shows by how
/// much it is late.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_waits_for_the_ledger_shows_its_delay() {
    const APPLY: Duration = Duration::from_millis(1300);
    let (mut h, tip) = forging_node().await;
    let slot = SlotNo(tip + 1);
    let began = tokio::time::Instant::now();
    h.node.leadership.times.slot_began(slot, Some(began));
    let ledger = h.node.ledger_state.clone().write_owned().await;
    tokio::spawn(async move {
        tokio::time::sleep(APPLY).await;
        drop(ledger);
    });
    h.node.try_forge_block_at(slot).await;

    let delay = &h.node.metrics.forge_check_delay;
    let last = delay.last_ms.load(Ordering::Relaxed);
    assert!(last >= APPLY.as_millis() as u64, "{last}");
    assert_eq!(delay.max_ms.load(Ordering::Relaxed), last);
    assert_delays_recorded(&h, 1);
}

/// The run loop's slot arm with the real slot clock: slots that begin while the loop does
/// something else have no check, and are counted.
#[tokio::test(flavor = "multi_thread")]
async fn slots_that_begin_while_the_loop_is_busy_are_counted() {
    let (mut h, tip) = forging_node().await;
    // Just before the end of slot `tip + 1`, and from there on with the real time.
    let (at_start, _) = super::empty_topology_tests::counted_clock(&h, tip + 1, 1).await;
    let (at_start, started) = (at_start(), tokio::time::Instant::now());
    let system_start = chrono::DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z").unwrap();
    let mut clock = spawn_slot_clock(ForgeClock::new(
        h.node.era_history.clone(),
        Some(dugite_primitives::time::SystemStart {
            utc_time: system_start.with_timezone(&chrono::Utc),
        }),
        Duration::from_secs(1),
        Box::new(move || at_start + chrono::Duration::from_std(started.elapsed()).unwrap()),
        Box::new(|| None),
    ));
    let mut checked = Vec::new();
    for busy_ms in [0, 0, 2500] {
        tokio::time::sleep(Duration::from_millis(busy_ms)).await;
        let changed = clock.slot_rx.changed().await;
        assert_eq!(h.node.on_slot_clock_change(changed, &mut clock).await, None);
        checked.push(h.node.leadership.last_slot.expect("a slot was checked"));
    }
    let without: u64 = checked.windows(2).map(|w| w[1] - w[0] - 1).sum();
    assert!(without >= 1, "control: the loop was busy: {checked:?}");
    assert_eq!(missed(&h), without, "{checked:?}");
    // The clock started in the first slot; its check was not late.
    if checked[0] == tip + 1 {
        assert_delays_recorded(&h, 2);
    }
}

/// While the chain is too far behind no check is due, so none is missed.
#[tokio::test(flavor = "multi_thread")]
async fn slots_in_which_no_check_was_due_are_not_missed() {
    let (mut h, tip) = forging_node().await;
    h.node.try_forge_block_at(SlotNo(tip + 1)).await;
    let too_far = tip + 1 + 2 * STABILITY_WINDOW;
    h.node.try_forge_block_at(SlotNo(too_far)).await;
    h.node.try_forge_block_at(SlotNo(tip + 50)).await;
    assert_eq!(h.node.leadership.last_slot, Some(tip + 50), "control");
    assert_eq!(missed(&h), 0);

    h.node.try_forge_block_at(SlotNo(tip + 60)).await;
    assert_eq!(missed(&h), 9);
    // Nobody said when these slots began.
    assert_delays_recorded(&h, 0);
}
