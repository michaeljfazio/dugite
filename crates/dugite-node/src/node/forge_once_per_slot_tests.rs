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

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dugite_primitives::era::Era;
use dugite_primitives::time::SlotNo;

use super::era_tag_tests::Harness;
use super::forge_clock::{spawn_slot_clock, CheckTime, CheckTimes, ForgeClock, SlotSignal};
use super::forge_task::ForgeTask;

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
    assert_eq!(h.node.forger().leadership.last_slot, None);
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

/// A check that waits, as for a block that is being written, shows by how much it is late.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_waits_shows_its_delay() {
    const WRITE: Duration = Duration::from_millis(1300);
    let (mut h, tip) = forging_node().await;
    h.node.copy_ledger_for_forger().await;
    let slot = SlotNo(tip + 1);
    let began = tokio::time::Instant::now();
    h.node
        .forger()
        .leadership
        .times
        .slot_began(slot, Some(began));
    let chain_db = h.node.chain_db.clone();
    let (held, is_held) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _db = chain_db.write().await;
        held.send(()).unwrap();
        tokio::time::sleep(WRITE).await;
    });
    is_held.await.unwrap();
    h.node.forge_on_copies_at(slot).await;

    let delay = &h.node.metrics.forge_check_delay;
    let last = delay.last_ms.load(Ordering::Relaxed);
    assert!(last >= WRITE.as_millis() as u64, "{last}");
    assert_eq!(delay.max_ms.load(Ordering::Relaxed), last);
    assert_delays_recorded(&h, 1);
}

/// The forger's task with the real slot clock: slots that begin while a check waits have none
/// of their own, but for the one after it, and are counted.
#[tokio::test(flavor = "multi_thread")]
async fn slots_that_begin_while_the_forger_waits_are_counted() {
    let (h, tip) = forging_node().await;
    h.node.copy_ledger_for_forger().await;
    // Just before the end of slot `tip + 1`, and a slot later with every step.
    let (at_start, _) = super::empty_topology_tests::counted_clock(&h, tip + 1, 1).await;
    let at_start = at_start();
    let steps = Arc::new(AtomicU64::new(0));
    let system_start = chrono::DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z").unwrap();
    let clock = spawn_slot_clock(ForgeClock::new(
        h.node.era_history.clone(),
        Some(dugite_primitives::time::SystemStart {
            utc_time: system_start.with_timezone(&chrono::Utc),
        }),
        Duration::from_secs(1),
        Box::new({
            let steps = steps.clone();
            move || at_start + chrono::Duration::seconds(steps.load(Ordering::SeqCst) as i64)
        }),
        Box::new(|| None),
    ));
    let (to_run_loop, mut blocks) = tokio::sync::mpsc::channel(4);
    let (_stop, shutdown) = tokio::sync::watch::channel(false);
    let task = ForgeTask {
        forger: h.node.new_forger(),
        clock: clock.slot_rx.clone(),
        blocks: to_run_loop,
        shutdown,
    };
    tokio::spawn(task.run());
    // No block of ours is taken.
    tokio::spawn(async move { while blocks.recv().await.is_some() {} });

    // The slot after `n` steps has begun, for the forger too.
    let begun = |n: u64| {
        let mut slots = clock.slot_rx.clone();
        async move {
            let slot = SlotNo(tip + 1 + n);
            let is_it =
                |signal: &SlotSignal| matches!(signal, SlotSignal::Slot(s, _) if *s == slot);
            let signal = slots.wait_for(is_it).await;
            drop(signal.expect("the clock runs"));
        }
    };
    let counted = |slots: u64| {
        let h = &h;
        async move {
            while leader_checks(h) + missed(h) < slots {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    };
    // The node starts in slot `tip + 1`, which is not checked.
    begun(0).await;
    for n in 1..=2 {
        steps.store(n, Ordering::SeqCst);
        begun(n).await;
        counted(n).await;
    }
    assert_eq!((leader_checks(&h), missed(&h)), (2, 0), "control");
    // At most four of these are checked: the forger may wait in the check of the second one, and
    // it makes up for the slot after the last one it checked, before that wait and after it.
    let db = h.node.chain_db.write().await;
    for n in 3..=8 {
        steps.store(n, Ordering::SeqCst);
        begun(n).await;
    }
    drop(db);
    counted(8).await;
    let (checks, missed) = (leader_checks(&h), missed(&h));
    assert!(missed >= 1, "{checks} checks");
    assert_eq!(checks + missed, 8);
}

/// While the chain is too far behind no check is due, so none is missed.
#[tokio::test(flavor = "multi_thread")]
async fn slots_in_which_no_check_was_due_are_not_missed() {
    let (mut h, tip) = forging_node().await;
    h.node.try_forge_block_at(SlotNo(tip + 1)).await;
    let too_far = tip + 1 + 2 * STABILITY_WINDOW;
    h.node.try_forge_block_at(SlotNo(too_far)).await;
    h.node.try_forge_block_at(SlotNo(tip + 50)).await;
    assert_eq!(
        h.node.forger().leadership.last_slot,
        Some(tip + 50),
        "control"
    );
    assert_eq!(missed(&h), 0);

    h.node.try_forge_block_at(SlotNo(tip + 60)).await;
    assert_eq!(missed(&h), 9);
    // Nobody said when these slots began.
    assert_delays_recorded(&h, 0);
}
