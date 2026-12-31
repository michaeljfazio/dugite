//! The forge clock wakes at slot boundaries and checks every slot exactly once, at
//! or after the slot's start, from the exact system start.
//!
//! All time here is tokio's paused clock: `mock_clock` reads
//! `origin + (tokio now - tokio start)`, so nothing sleeps for real. The system
//! start carries a sub-second part (`.348`) so a boundary never falls on a whole
//! second of the wall clock.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use dugite_consensus::era_history::{EraHistory, EraParams};
use dugite_primitives::time::{SlotNo, SystemStart};
use tokio::sync::RwLock;

use super::forge_clock::{
    slot_and_next_start, spawn_slot_clock, ForgeClock, SlotSignal, SystemClockMovedBack,
};

/// `next_wake`, bounded: a clock that stays in "unknown" fails the test at once
/// (tokio time is paused) instead of hanging it until the runner's limit.
async fn bounded_wake(sc: &mut ForgeClock) -> Result<Option<SlotNo>, SystemClockMovedBack> {
    tokio::time::timeout(Duration::from_secs(600), sc.next_wake())
        .await
        .expect("next_wake is bounded")
}

fn system_start() -> SystemStart {
    SystemStart {
        utc_time: DateTime::parse_from_rfc3339("2022-10-25T00:00:00.348Z")
            .unwrap()
            .with_timezone(&Utc),
    }
}

fn params(epoch_size: u64, slot_length_ms: u64) -> EraParams {
    EraParams {
        epoch_size,
        slot_length_ms,
        safe_zone: 1_000_000,
        genesis_window: 0,
    }
}

/// One-second slots from the system start (no Byron).
fn shelley_only() -> EraHistory {
    EraHistory::from_genesis(params(100, 20_000), params(1_000, 1_000), 0)
}

/// Byron 20 s slots, 10 to an epoch, for one epoch (200 s), then Shelley 1 s slots.
fn byron_then_shelley() -> EraHistory {
    EraHistory::from_genesis(params(10, 20_000), params(1_000, 1_000), 1)
}

/// A wall clock that is `origin` now and follows tokio's (paused) time.
fn mock_clock(origin: DateTime<Utc>) -> Box<dyn Fn() -> DateTime<Utc> + Send + Sync> {
    let base = tokio::time::Instant::now();
    Box::new(move || origin + chrono::Duration::from_std(base.elapsed()).unwrap())
}

fn at(start: &SystemStart, secs: f64) -> DateTime<Utc> {
    start.utc_time + chrono::Duration::nanoseconds((secs * 1e9) as i64)
}

fn clock_for(eh: EraHistory, origin: DateTime<Utc>) -> (ForgeClock, EraHistory) {
    let sc = ForgeClock::new(
        Arc::new(RwLock::new(eh.clone())),
        Some(system_start()),
        Duration::from_secs(1),
        mock_clock(origin),
        Box::new(|| None),
    );
    (sc, eh)
}

/// What the old fixed-period ticker did: a one-second `interval` (missed ticks
/// skipped) whose handler reads the clock after some delay of its own, then checks
/// the slot it reads. Returns the slots checked.
async fn old_ticker_checks(
    eh: &EraHistory,
    origin: DateTime<Utc>,
    jitter_ms: &[u64],
    checks: usize,
) -> Vec<u64> {
    let clock = mock_clock(origin);
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval.tick().await; // the immediate first tick
    let mut slots = Vec::new();
    for k in 0..checks {
        interval.tick().await;
        tokio::time::sleep(Duration::from_millis(jitter_ms[k % jitter_ms.len()])).await;
        slots.push(
            eh.wallclock_to_slot(clock(), &system_start())
                .expect("in the history")
                .0,
        );
    }
    slots
}

/// The new clock for the same phase and jitter: every wake is followed by the same
/// processing delay. Returns `(slot, time of the check)`.
async fn new_clock_checks(
    mut sc: ForgeClock,
    origin: DateTime<Utc>,
    jitter_ms: &[u64],
    checks: usize,
) -> Vec<(u64, DateTime<Utc>)> {
    let clock = mock_clock(origin);
    let mut out = Vec::new();
    for k in 0..checks {
        let slot = bounded_wake(&mut sc).await.unwrap().expect("a slot");
        out.push((slot.0, clock()));
        tokio::time::sleep(Duration::from_millis(jitter_ms[k % jitter_ms.len()])).await;
    }
    out
}

/// A check for `slot` made at `when` is at or after the slot's start and before
/// its end.
fn assert_in_slot(eh: &EraHistory, slot: u64, when: DateTime<Utc>) {
    let start = eh.slot_to_wallclock(SlotNo(slot), &system_start()).unwrap();
    let end = eh
        .slot_to_wallclock(SlotNo(slot + 1), &system_start())
        .unwrap();
    assert!(
        when >= start,
        "slot {slot}: checked at {when} BEFORE its start {start}"
    );
    assert!(
        when < end,
        "slot {slot}: checked at {when}, after its end {end}"
    );
}

/// Every wake after the first is AT its slot's start (paused time has no timer
/// lateness): the clock sleeps the time left in the slot, not a fixed period.
fn assert_at_start(eh: &EraHistory, checks: &[(u64, DateTime<Utc>)]) {
    for (slot, when) in &checks[1..] {
        let start = eh
            .slot_to_wallclock(SlotNo(*slot), &system_start())
            .unwrap();
        assert!(
            *when - start < chrono::Duration::milliseconds(5),
            "slot {slot}: woke at {when}, {} after its start",
            *when - start
        );
    }
}

/// The defect: a fixed-period ticker that starts just before a boundary and has a
/// late tick reads slot 12 right after slot 10 and never checks slot 11.
/// The slot clock checks 10, 11, 12, ... once each for the same phase and jitter.
#[tokio::test(start_paused = true)]
async fn a_phase_offset_and_jitter_make_the_fixed_period_ticker_skip_a_slot() {
    let eh = shelley_only();
    // Start 0.9 s into slot 10; the second tick's handler is 0.2 s late.
    let origin = at(&system_start(), 10.9);
    let jitter = [0u64, 200, 0, 0, 0, 0, 0, 0];

    let old = old_ticker_checks(&eh, origin, &jitter, 6).await;
    let skipped: Vec<u64> = (old[0]..=*old.last().unwrap())
        .filter(|s| !old.contains(s))
        .collect();
    assert!(
        !skipped.is_empty(),
        "the old ticker skipped a slot (and doubled another): {old:?}"
    );

    let (sc, eh) = clock_for(eh, origin);
    let new = new_clock_checks(sc, origin, &jitter, 8).await;
    let slots: Vec<u64> = new.iter().map(|(s, _)| *s).collect();
    assert_eq!(
        slots,
        (10..18).collect::<Vec<u64>>(),
        "every slot exactly once, none skipped, none doubled"
    );
    assert_at_start(&eh, &new);
    for (slot, when) in new {
        assert_in_slot(&eh, slot, when);
    }
}

/// Every check is at or after the slot's start with a system start that has a
/// sub-second part: the boundary is `start + n s`, `.348` into the wall-clock
/// second, and a wake never lands before it.
#[tokio::test(start_paused = true)]
async fn no_check_runs_before_its_slot_starts() {
    let eh = shelley_only();
    let origin = at(&system_start(), 3.3479);
    let (sc, eh) = clock_for(eh, origin);
    let checks = new_clock_checks(sc, origin, &[0, 1, 37, 999], 40).await;
    assert_eq!(checks.len(), 40);
    assert_at_start(&eh, &checks);
    for (slot, when) in &checks {
        assert_in_slot(&eh, *slot, *when);
    }
    for pair in checks.windows(2) {
        assert!(pair[1].0 > pair[0].0, "slots strictly increase: {pair:?}");
    }
}

/// A slot's boundary and the slot the clock reads at it come from one exact
/// instant: a nanosecond before a boundary is the old slot, the boundary is the
/// new one.
#[test]
fn the_slot_and_the_wake_target_use_one_exact_instant() {
    let eh = shelley_only();
    let sys = system_start();
    let summary = eh.summary_at_tip(None);
    for n in [0u64, 1, 57, 86_400] {
        let boundary = eh.slot_to_wallclock(SlotNo(n + 1), &sys).unwrap();
        let before = boundary - chrono::Duration::nanoseconds(1);
        let (slot, next) = slot_and_next_start(&summary, &sys, before).unwrap();
        assert_eq!(slot, SlotNo(n));
        assert_eq!(next, boundary, "the wake target is the boundary itself");
        let (slot, next) = slot_and_next_start(&summary, &sys, boundary).unwrap();
        assert_eq!(slot, SlotNo(n + 1));
        assert!(next > boundary);
    }
}

/// A stall that wakes late checks the slot the clock is in, once, and never the
/// slots it slept through.
#[tokio::test(start_paused = true)]
async fn a_late_wake_checks_the_current_slot_once_and_never_backfills() {
    let origin = at(&system_start(), 10.5);
    let (mut sc, eh) = clock_for(shelley_only(), origin);
    let clock = mock_clock(origin);
    assert_eq!(bounded_wake(&mut sc).await, Ok(Some(SlotNo(10))));

    tokio::time::advance(Duration::from_secs(188)).await; // the stall
    let slot = bounded_wake(&mut sc).await.unwrap().expect("a slot");
    assert_eq!(slot, SlotNo(198), "the slot the stall landed in");
    assert_in_slot(&eh, slot.0, clock());
    // The slots in between are gone; the next wake is the next slot.
    assert_eq!(bounded_wake(&mut sc).await, Ok(Some(SlotNo(199))));
    assert_in_slot(&eh, 199, clock());
}

/// Across Byron (20 s) into Shelley (1 s) the clock waits out each slot of the era
/// it is in: one check per slot on both sides of the boundary, at or after the
/// slot's start and before its end.
#[tokio::test(start_paused = true)]
async fn one_check_per_slot_across_a_byron_to_shelley_slot_length_change() {
    let eh = byron_then_shelley();
    // Byron slots 0..10 span 0..200 s; Shelley slot 10 starts at 200 s.
    let origin = at(&system_start(), 150.2);
    let (sc, eh) = clock_for(eh, origin);
    let checks = new_clock_checks(sc, origin, &[0, 130, 0, 0], 14).await;
    let slots: Vec<u64> = checks.iter().map(|(s, _)| *s).collect();
    // 7, 8, 9 are Byron (150.2 s, 160 s, 180 s); 10.. are Shelley, a second apart.
    assert_eq!(slots, (7..21).collect::<Vec<u64>>());
    assert_at_start(&eh, &checks);
    for (slot, when) in &checks {
        assert_in_slot(&eh, *slot, *when);
    }
    // The wall-clock gaps: 20 s in Byron, 1 s in Shelley.
    let gap = |a: usize, b: usize| (checks[b].1 - checks[a].1).num_milliseconds();
    assert!(
        (19_000..=20_000).contains(&gap(1, 2)),
        "Byron gap {}",
        gap(1, 2)
    );
    assert!(
        (999..=1_200).contains(&gap(4, 5)),
        "Shelley gap {}",
        gap(4, 5)
    );
}

// ── Clock changes: Haskell's `checkValidClockChange` ─────────────────────────

type StepClock = Arc<std::sync::atomic::AtomicI64>;

/// A wall clock that follows tokio's paused time plus an adjustable step (ms), as
/// when an operator or NTP sets the system clock.
fn steppable_clock(
    origin: DateTime<Utc>,
) -> (Box<dyn Fn() -> DateTime<Utc> + Send + Sync>, StepClock) {
    let step: StepClock = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let base = tokio::time::Instant::now();
    let s = step.clone();
    (
        Box::new(move || {
            origin
                + chrono::Duration::from_std(base.elapsed()).unwrap()
                + chrono::Duration::milliseconds(s.load(std::sync::atomic::Ordering::SeqCst))
        }),
        step,
    )
}

fn step_clock(step: &StepClock, secs: i64) {
    step.fetch_add(secs * 1000, std::sync::atomic::Ordering::SeqCst);
}

/// A `tracing` writer that keeps what was logged.
#[derive(Clone, Default)]
pub(super) struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Capture;
    fn make_writer(&'a self) -> Capture {
        self.clone()
    }
}

impl Capture {
    pub(super) fn lines_with(&self, needle: &str) -> Vec<String> {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .lines()
            .filter(|l| l.contains(needle))
            .map(str::to_owned)
            .collect()
    }
}

/// Tests that hit the clock's rewind warning (captured or not) run one at a time:
/// a callsite first reached on a thread with no subscriber caches "never", and a
/// parallel test's captured subscriber would then miss the line.
pub(super) async fn one_log_test_at_a_time() -> tokio::sync::MutexGuard<'static, ()> {
    static LOG_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LOG_TESTS.lock().await
}

pub(super) fn capture_logs() -> (Capture, tracing::subscriber::DefaultGuard) {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(capture.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .finish();
    crate::test_log::keep_callsites_live();
    (capture, tracing::subscriber::set_default(subscriber))
}

const MOVED_BACK: &str = "moved backwards, but within our tolerance";

fn steppable_forge_clock(origin: DateTime<Utc>) -> (ForgeClock, StepClock) {
    let (clock, step) = steppable_clock(origin);
    (
        ForgeClock::new(
            Arc::new(RwLock::new(shelley_only())),
            Some(system_start()),
            Duration::from_secs(1),
            clock,
            Box::new(|| None),
        ),
        step,
    )
}

/// A rewind within the 20 s tolerance holds the previous slot: no slot is handed
/// out twice or out of order, the forge waits until the clock passes the slot it
/// had reached, and each reading that finds the clock behind is a Warning
/// (`TraceSystemClockMovedBack`).
#[tokio::test(start_paused = true)]
async fn a_small_rewind_holds_the_slot_and_checks_none_twice() {
    let _serial = one_log_test_at_a_time().await;
    let (logs, _guard) = capture_logs();
    let (mut sc, step) = steppable_forge_clock(at(&system_start(), 50.5));
    assert_eq!(bounded_wake(&mut sc).await, Ok(Some(SlotNo(50))));

    step_clock(&step, -10); // the clock is set back ten seconds
    let before = tokio::time::Instant::now();
    let mut got = Vec::new();
    for _ in 0..3 {
        got.push(bounded_wake(&mut sc).await.unwrap().unwrap().0);
    }
    assert_eq!(got, vec![51, 52, 53], "no slot repeated, none out of order");
    assert!(
        before.elapsed() >= Duration::from_secs(10),
        "the forge waited for the clock to pass slot 50 again: {:?}",
        before.elapsed()
    );
    let warned = logs.lines_with(MOVED_BACK);
    assert!(!warned.is_empty(), "the rewind is traced");
    assert!(warned.iter().all(|l| l.contains("WARN")), "{warned:?}");
}

/// The wake of the issue: the previous check was 134 microseconds into slot 50 and
/// the wall clock then loses a millisecond against the monotonic clock the sleep
/// runs on, so the reading after the full sleep is a millisecond BEFORE slot 51.
/// As Haskell does (`checkValidClockChange`, `m >= n` with `n == m`): one Warning,
/// slot 50 is not handed out again, and slot 51 is handed out once, at its start
/// and not before it, after one more millisecond of sleep. The slots after it come
/// one a second with no further Warning.
#[tokio::test(start_paused = true)]
async fn a_wake_just_before_the_boundary_holds_the_slot_and_checks_the_next_once() {
    let _serial = one_log_test_at_a_time().await;
    let (logs, _guard) = capture_logs();
    let eh = shelley_only();
    let origin = at(&system_start(), 50.000_134);
    let (wall, step) = steppable_clock(origin);
    let mut sc = ForgeClock::new(
        Arc::new(RwLock::new(eh.clone())),
        Some(system_start()),
        Duration::from_secs(1),
        wall,
        Box::new(|| None),
    );
    // A second reader of the same stepped wall clock, for the times of the checks.
    let wall_now = {
        let step = step.clone();
        let base = tokio::time::Instant::now();
        move || {
            origin
                + chrono::Duration::from_std(base.elapsed()).unwrap()
                + chrono::Duration::milliseconds(step.load(std::sync::atomic::Ordering::SeqCst))
        }
    };
    assert_eq!(bounded_wake(&mut sc).await, Ok(Some(SlotNo(50))));

    // The wall clock falls one millisecond behind the monotonic clock.
    step.fetch_add(-1, std::sync::atomic::Ordering::SeqCst);
    let slept_from = tokio::time::Instant::now();
    assert_eq!(bounded_wake(&mut sc).await, Ok(Some(SlotNo(51))));
    let checked_at = wall_now();
    assert_in_slot(&eh, 51, checked_at);
    // At its start, as `assert_at_start` has it: tokio's timer rounds a wake up to
    // its millisecond, so "at" is within a few of them, never before.
    assert_at_start(&eh, &[(50, origin), (51, checked_at)]);
    // The time left in slot 50 (1 s less 134 microseconds) and the millisecond the
    // wall clock lost: not a second sleep of a whole slot.
    let slept = slept_from.elapsed();
    let least = Duration::from_micros(1_000_000 - 134 + 1_000);
    assert!(
        slept >= least && slept < least + Duration::from_millis(5),
        "{slept:?}"
    );
    assert_eq!(
        logs.lines_with(MOVED_BACK).len(),
        1,
        "the early reading is traced once: {:?}",
        logs.lines_with(MOVED_BACK)
    );

    let mut got = Vec::new();
    for _ in 0..3 {
        got.push(bounded_wake(&mut sc).await.unwrap().unwrap().0);
        assert_in_slot(&eh, *got.last().unwrap(), wall_now());
    }
    assert_eq!(got, vec![52, 53, 54], "one check per slot, in order");
    assert_eq!(logs.lines_with(MOVED_BACK).len(), 1, "no further Warning");
}

/// A wall clock and a monotonic clock that agree never give a reading in the slot
/// the clock already holds: over many slots, with a processing delay after each
/// check, the rewind Warning is not traced once, and every slot is checked once.
#[tokio::test(start_paused = true)]
async fn clocks_that_agree_never_read_a_slot_twice() {
    let _serial = one_log_test_at_a_time().await;
    let (logs, _guard) = capture_logs();
    let eh = shelley_only();
    let origin = at(&system_start(), 50.000_134);
    let (sc, eh) = clock_for(eh, origin);
    let checks = new_clock_checks(sc, origin, &[0, 1, 37, 999, 0, 250], 300).await;
    let slots: Vec<u64> = checks.iter().map(|(slot, _)| *slot).collect();
    assert_eq!(slots, (50..350).collect::<Vec<u64>>());
    for (slot, when) in &checks {
        assert_in_slot(&eh, *slot, *when);
    }
    assert_eq!(
        logs.lines_with(MOVED_BACK),
        Vec::<String>::new(),
        "no reading fell into a slot the clock already held"
    );
}

/// A rewind beyond the tolerance ends the node with the fatal
/// `SystemClockMovedBack m n`.
#[tokio::test(start_paused = true)]
async fn a_rewind_beyond_the_tolerance_is_fatal() {
    let (mut sc, step) = steppable_forge_clock(at(&system_start(), 50.5));
    assert_eq!(bounded_wake(&mut sc).await, Ok(Some(SlotNo(50))));
    step_clock(&step, -30);
    let fatal = bounded_wake(&mut sc)
        .await
        .expect_err("a 30 s rewind is fatal");
    assert_eq!(fatal.previous, 50);
    assert!(fatal.now < 50);
    assert!(fatal.to_string().starts_with("SystemClockMovedBack 50 "));
}

/// The tolerance and backoff are cardano-node's, and a rewind of exactly the
/// tolerance is still held.
#[tokio::test(start_paused = true)]
async fn the_tolerance_is_twenty_seconds() {
    assert_eq!(
        super::forge_clock::MAX_CLOCK_REWIND,
        Duration::from_secs(20)
    );
    assert_eq!(super::forge_clock::BACKOFF_DELAY, Duration::from_secs(60));
}

/// The boundary of `prevTime diffRelTime newTime <= maxClockRewind`. The first
/// reading is at 50.5 s after the system start and the next is taken at the
/// boundary of slot 51, true time 51.0 s, plus the step; so the distance
/// between the readings is `0.5 s - step`. A step of -20.5 s makes it exactly
/// 20.000 s (held: `<=`), and one millisecond more makes it 20.001 s (fatal).
#[tokio::test(start_paused = true)]
async fn a_rewind_of_exactly_the_tolerance_is_held_and_a_millisecond_more_is_fatal() {
    let _serial = one_log_test_at_a_time().await;
    let (mut sc, step) = steppable_forge_clock(at(&system_start(), 50.5));
    assert_eq!(bounded_wake(&mut sc).await, Ok(Some(SlotNo(50))));
    step.fetch_add(-20_500, std::sync::atomic::Ordering::SeqCst);
    let held = bounded_wake(&mut sc).await;
    assert!(
        matches!(held, Ok(Some(SlotNo(n))) if n > 50),
        "exactly 20.000 s is held: {held:?}"
    );

    let (mut sc, step) = steppable_forge_clock(at(&system_start(), 50.5));
    assert_eq!(bounded_wake(&mut sc).await, Ok(Some(SlotNo(50))));
    step.fetch_add(-20_501, std::sync::atomic::Ordering::SeqCst);
    let fatal = bounded_wake(&mut sc).await;
    assert!(fatal.is_err(), "20.001 s is fatal: {fatal:?}");
}

/// Haskell traces `TraceStartTimeInTheFuture` once, before it waits. The select
/// loop cancels and restarts the wait; the trace must not repeat.
#[tokio::test(start_paused = true)]
async fn the_wait_for_the_system_start_is_traced_once_across_cancellations() {
    let _serial = one_log_test_at_a_time().await;
    let (logs, _guard) = capture_logs();
    let (mut sc, _step) = steppable_forge_clock(at(&system_start(), -5.0));
    for _ in 0..3 {
        let r = tokio::time::timeout(Duration::from_secs(1), sc.next_wake()).await;
        assert!(r.is_err(), "still waiting for the start");
    }
    assert_eq!(bounded_wake(&mut sc).await, Ok(Some(SlotNo(0))));
    assert_eq!(logs.lines_with("until genesis start time").len(), 1);
}

/// A forward excursion is taken as the slot jumping (a larger slot is accepted);
/// the correction that follows is a rewind and is handled as one: held when within
/// the tolerance, fatal beyond it.
#[tokio::test(start_paused = true)]
async fn a_forward_excursion_jumps_and_its_correction_is_a_rewind() {
    let _serial = one_log_test_at_a_time().await;
    let (mut sc, step) = steppable_forge_clock(at(&system_start(), 50.5));
    assert_eq!(bounded_wake(&mut sc).await, Ok(Some(SlotNo(50))));
    step_clock(&step, 10);
    assert_eq!(
        bounded_wake(&mut sc).await,
        Ok(Some(SlotNo(61))),
        "the slot jumped forward; the ones in between are not handed out"
    );
    step_clock(&step, -10); // corrected: a rewind of ten seconds, held
    let next = bounded_wake(&mut sc).await.unwrap().unwrap().0;
    assert!(next >= 62, "held through the correction, then on: {next}");

    let (mut sc, step) = steppable_forge_clock(at(&system_start(), 50.5));
    assert_eq!(bounded_wake(&mut sc).await, Ok(Some(SlotNo(50))));
    step_clock(&step, 40);
    assert_eq!(bounded_wake(&mut sc).await, Ok(Some(SlotNo(91))));
    step_clock(&step, -40); // corrected beyond the tolerance: fatal
    assert!(bounded_wake(&mut sc).await.is_err());
}

/// Before the system start the clock waits for it, then reports its first slot, and that it has
/// waited for it: the forger makes no block in a slot in which the clock finds itself.
#[tokio::test(start_paused = true)]
async fn the_clock_waits_for_the_system_start() {
    let _serial = one_log_test_at_a_time().await;
    let (mut sc, _step) = steppable_forge_clock(at(&system_start(), -5.0));
    let before = tokio::time::Instant::now();
    assert_eq!(bounded_wake(&mut sc).await, Ok(Some(SlotNo(0))));
    assert!(before.elapsed() >= Duration::from_secs(5));
    assert!(sc.slot_began().is_some());

    let (mut sc, _step) = steppable_forge_clock(at(&system_start(), 0.5));
    assert_eq!(bounded_wake(&mut sc).await, Ok(Some(SlotNo(0))));
    assert_eq!(sc.slot_began(), None);
}

/// What the run loop does with the slot clock: the clock is its own task
/// (`spawn_slot_clock`) and the loop's `biased` select has the slot arm and a
/// block arm. A block costs 1 ms of apply here and the queue is never empty (a
/// long, continuously fed sync burst). Returns every slot check as
/// `(slot, time of the check)`, and the fatal rewind if one arrived with the
/// time it was acted on and whether blocks were still queued then.
struct Burst {
    checks: Vec<(u64, DateTime<Utc>)>,
    fatal: Option<(
        super::forge_clock::SystemClockMovedBack,
        tokio::time::Instant,
        bool,
    )>,
}

async fn burst_beside_the_slot_clock(
    slot_arm_first: bool,
    seconds: u64,
    clock: Box<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    sc: ForgeClock,
    on_tick: impl Fn(tokio::time::Instant),
) -> Burst {
    let mut slot_clock = spawn_slot_clock(sc);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    for _ in 0..200_000 {
        tx.send(()).unwrap();
    }
    let mut out = Burst {
        checks: Vec::new(),
        fatal: None,
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
    while tokio::time::Instant::now() < deadline {
        on_tick(tokio::time::Instant::now());
        // The slot arm of the run loop, as a macro-free closure over both orders.
        macro_rules! slot_arm {
            () => {{
                let signal = slot_clock.slot_rx.borrow_and_update().clone();
                match signal {
                    SlotSignal::Slot(s, _) => out.checks.push((s.0, clock())),
                    SlotSignal::Fatal(f) => {
                        out.fatal = Some((f, tokio::time::Instant::now(), !rx.is_empty()));
                        break;
                    }
                    _ => {}
                }
            }};
        }
        if slot_arm_first {
            tokio::select! {
                biased;
                Ok(()) = slot_clock.slot_rx.changed() => slot_arm!(),
                Some(()) = rx.recv() => tokio::time::sleep(Duration::from_millis(1)).await,
            }
        } else {
            tokio::select! {
                biased;
                Some(()) = rx.recv() => tokio::time::sleep(Duration::from_millis(1)).await,
                Ok(()) = slot_clock.slot_rx.changed() => slot_arm!(),
            }
        }
    }
    out
}

/// With the clock as its own task and its arm ahead of the block arm (the run
/// loop's shape) every slot of a saturated burst is checked exactly once, at most
/// one block body (1 ms here) after its start.
#[tokio::test(start_paused = true)]
async fn a_never_empty_block_queue_does_not_delay_a_slots_check() {
    let origin = at(&system_start(), 10.9);
    let (sc, eh) = clock_for(shelley_only(), origin);
    let burst = burst_beside_the_slot_clock(true, 8, mock_clock(origin), sc, |_| {}).await;
    let slots: Vec<u64> = burst.checks.iter().map(|(s, _)| *s).collect();
    // 8 s from 0.9 s into slot 10 reaches 0.9 s into slot 18.
    assert_eq!(slots, (10..19).collect::<Vec<u64>>(), "{slots:?}");
    for (slot, when) in &burst.checks {
        assert_in_slot(&eh, *slot, *when);
        if *slot > 10 {
            let start = eh
                .slot_to_wallclock(SlotNo(*slot), &system_start())
                .unwrap();
            assert!(
                *when - start <= chrono::Duration::milliseconds(2),
                "slot {slot} checked {} after its start",
                *when - start
            );
        }
    }
}

/// A rewind beyond the tolerance in the middle of the burst is fatal and acted on
/// within one slot of the reading that finds it (the clock reads at each slot
/// boundary, as Haskell's does), while blocks are still queued.
#[tokio::test(start_paused = true)]
async fn a_rewind_beyond_the_tolerance_during_a_burst_is_fatal_promptly() {
    let origin = at(&system_start(), 100.9);
    let (clock, step) = steppable_clock(origin);
    let sc = ForgeClock::new(
        Arc::new(RwLock::new(shelley_only())),
        Some(system_start()),
        Duration::from_secs(1),
        clock,
        Box::new(|| None),
    );
    let started = tokio::time::Instant::now();
    let stepped_at = std::cell::Cell::new(None::<tokio::time::Instant>);
    let burst = burst_beside_the_slot_clock(true, 30, mock_clock(origin), sc, |now| {
        if stepped_at.get().is_none() && now - started >= Duration::from_secs(3) {
            step_clock(&step, -30);
            stepped_at.set(Some(now));
        }
    })
    .await;
    let stepped = stepped_at.get().expect("the rewind was applied");
    let (fatal, acted, queued) = burst
        .fatal
        .expect("a 30 s rewind during the burst is fatal");
    assert!(fatal.now < fatal.previous, "{fatal}");
    assert!(
        queued,
        "the burst was still running when the fatal was acted on"
    );
    assert!(
        acted - stepped <= Duration::from_millis(1_005),
        "acted on {:?} after the rewind (one slot plus one block body allowed)",
        acted - stepped
    );
}

/// The control, and the defect: with the slot arm AFTER the block arm in a
/// `biased` select it is never polled while the queue has a block, so the loop
/// acts on no slot at all.
#[tokio::test(start_paused = true)]
async fn the_slot_arm_after_a_never_empty_block_arm_is_starved() {
    let origin = at(&system_start(), 10.9);
    let (sc, _eh) = clock_for(shelley_only(), origin);
    let burst = burst_beside_the_slot_clock(false, 8, mock_clock(origin), sc, |_| {}).await;
    assert!(burst.checks.is_empty(), "starved: {:?}", burst.checks);
}

// ── The clock's slot is the ledger summary's: a horizon from the ledger tip ────
//
// cardano-node's `getCurrentSlot'` (`BlockchainTime/WallClock/HardFork.hs`
// L157-176) answers from `hardForkSummary` of the CURRENT ledger, whose open era
// ends at the safe-zone horizon counted from the ledger tip. A wall clock at or
// past it has no slot: `TraceCurrentSlotUnknown` (Warning), a 60 s backoff, and
// the forge watcher is parked (`knownSlotWatcher`, `BlockchainTime/API.hs`
// L52-77).

const TOO_FAR: &str = "Too far from the chain tip to determine the current slot number";

/// k = 40, f = 1/2: a safe zone of `ceil(3k/f)` = 240 slots, 100-slot epochs of
/// one second, Shelley from the system start.
fn bounded() -> EraHistory {
    let p = EraParams {
        epoch_size: 100,
        slot_length_ms: 1000,
        safe_zone: 240,
        genesis_window: 240,
    };
    EraHistory::from_genesis(p.clone(), p, 0)
}

type TipVar = Arc<std::sync::atomic::AtomicU64>;

/// A clock over `bounded()` whose ledger tip is the returned variable (0 = Origin).
fn clock_with_tip(origin: DateTime<Utc>, tip: u64) -> (ForgeClock, TipVar) {
    let var: TipVar = Arc::new(std::sync::atomic::AtomicU64::new(tip));
    let v = var.clone();
    let sc = ForgeClock::new(
        Arc::new(RwLock::new(bounded())),
        Some(system_start()),
        Duration::from_secs(1),
        mock_clock(origin),
        Box::new(move || match v.load(std::sync::atomic::Ordering::SeqCst) {
            0 => None,
            s => Some(SlotNo(s)),
        }),
    );
    (sc, var)
}

/// A tip more than the safe zone behind now gives slot unknown: no slot is handed
/// to the forge, the reading is repeated every 60 s (the backoff), and each one
/// traces the Warning. Once the ledger tip catches up the slot is known at the
/// next reading, which is a backoff after the last.
#[tokio::test(start_paused = true)]
async fn a_tip_beyond_the_safe_zone_gives_unknown_a_sixty_second_backoff_and_the_trace() {
    let _serial = one_log_test_at_a_time().await;
    let (logs, _guard) = capture_logs();
    let started = tokio::time::Instant::now();
    // Tip at slot 10: the horizon is 300 s; now is 1000.5 s.
    let (mut sc, tip) = clock_with_tip(at(&system_start(), 1000.5), 10);

    let waited = tokio::time::timeout(Duration::from_secs(130), sc.next_wake()).await;
    assert!(waited.is_err(), "no slot is handed out while it is unknown");
    let warned = logs.lines_with(TOO_FAR);
    assert_eq!(
        warned.len(),
        3,
        "one trace per reading, at 0 s, 60 s and 120 s: {warned:?}"
    );
    assert!(warned.iter().all(|l| l.contains("WARN")), "{warned:?}");
    assert!(
        warned[0].contains("for the time 2022-10-25 00:16:40.848 UTC"),
        "the trace carries the time: {}",
        warned[0]
    );

    // The tip catches up; the next reading (180 s) finds the slot.
    tip.store(1000, std::sync::atomic::Ordering::SeqCst);
    let slot = bounded_wake(&mut sc).await.unwrap().expect("a slot");
    assert_eq!(slot, SlotNo(1180), "1000.5 s + 180 s");
    assert_eq!(
        started.elapsed(),
        Duration::from_secs(180),
        "the first reading after the tip moved is one backoff after the last"
    );
}

/// Within the safe zone the slot is computed, at once, with no trace.
#[tokio::test(start_paused = true)]
async fn within_the_safe_zone_the_slot_is_computed_without_a_trace() {
    let _serial = one_log_test_at_a_time().await;
    let (logs, _guard) = capture_logs();
    let started = tokio::time::Instant::now();
    // Tip 1000: the horizon is 1300 s; now is 1200.5 s.
    let (mut sc, _tip) = clock_with_tip(at(&system_start(), 1200.5), 1000);
    assert_eq!(bounded_wake(&mut sc).await, Ok(Some(SlotNo(1200))));
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(bounded_wake(&mut sc).await, Ok(Some(SlotNo(1201))));
    assert_eq!(started.elapsed(), Duration::from_millis(500));
    assert!(logs.lines_with(TOO_FAR).is_empty());
}

/// The last slot before the horizon is known, and the clock then waits only the
/// time left in it (`timeLeft`, the third `wallclockToSlot` component), not a
/// conversion of the next slot, which lies past the horizon. At the horizon the
/// slot is unknown.
#[tokio::test(start_paused = true)]
async fn the_last_slot_before_the_horizon_is_known_and_the_horizon_is_not() {
    let _serial = one_log_test_at_a_time().await;
    let (logs, _guard) = capture_logs();
    let started = tokio::time::Instant::now();
    // Tip 1000: the horizon is exactly 1300 s.
    let (mut sc, _tip) = clock_with_tip(at(&system_start(), 1299.5), 1000);
    assert_eq!(bounded_wake(&mut sc).await, Ok(Some(SlotNo(1299))));
    assert!(logs.lines_with(TOO_FAR).is_empty());

    let past = tokio::time::timeout(Duration::from_secs(30), sc.next_wake()).await;
    assert!(past.is_err(), "slot 1300 is past the horizon: unknown");
    assert_eq!(logs.lines_with(TOO_FAR).len(), 1);
    assert_eq!(
        started.elapsed(),
        Duration::from_secs(30),
        "the timeout, not a slot"
    );
}

/// `runWithCachedSummary` (`History/Caching.hs` L22-58): the summary is cached and
/// recomputed only when a query fails with `PastHorizon`. A rollback does not
/// shorten the horizon the clock already holds; it takes effect when the cached
/// summary stops answering.
#[tokio::test(start_paused = true)]
async fn the_cached_summary_answers_until_it_fails_and_then_follows_the_tip() {
    let _serial = one_log_test_at_a_time().await;
    let (logs, _guard) = capture_logs();
    // Tip 1000: horizon 1300 s.
    let (mut sc, tip) = clock_with_tip(at(&system_start(), 1297.5), 1000);
    assert_eq!(bounded_wake(&mut sc).await, Ok(Some(SlotNo(1297))));

    // A rollback to slot 500 (horizon 800 s) does not touch the cached summary.
    // (Bounded waits: a clock that lost the cache would park in "unknown" forever.)
    tip.store(500, std::sync::atomic::Ordering::SeqCst);
    let w = tokio::time::timeout(Duration::from_secs(5), sc.next_wake()).await;
    assert_eq!(w.expect("a slot"), Ok(Some(SlotNo(1298))));
    let w = tokio::time::timeout(Duration::from_secs(5), sc.next_wake()).await;
    assert_eq!(w.expect("a slot"), Ok(Some(SlotNo(1299))));
    assert!(logs.lines_with(TOO_FAR).is_empty());

    // At 1300 s the cached summary fails, is recomputed from the rolled-back tip,
    // and fails again: unknown.
    let past = tokio::time::timeout(Duration::from_secs(5), sc.next_wake()).await;
    assert!(past.is_err());
    assert_eq!(logs.lines_with(TOO_FAR).len(), 1);
}

/// The "at tip" judgement reads the same bounded summary: within the safe zone of
/// the ledger tip the wall clock has a slot; at or past the horizon it has none.
#[test]
fn the_at_tip_judgement_uses_the_bounded_summary() {
    use super::{wall_clock_slot_at, WallClockSlot};
    let eh = bounded();
    let sys = system_start();
    let tip = Some(SlotNo(1000)); // horizon: 1300 s
    assert_eq!(
        wall_clock_slot_at(&eh, &sys, at(&sys, 1299.5), tip),
        WallClockSlot::At(1299)
    );
    assert_eq!(
        wall_clock_slot_at(&eh, &sys, at(&sys, 1300.0), tip),
        WallClockSlot::PastHorizon
    );
    // The same wall clock is known against a tip that has caught up.
    assert_eq!(
        wall_clock_slot_at(&eh, &sys, at(&sys, 1300.0), Some(SlotNo(1100))),
        WallClockSlot::At(1300)
    );
}

/// Each slot comes with the time it began, so that whoever gets to it late can say how late.
/// The slot the clock starts in has none: nobody was late for it.
#[tokio::test(start_paused = true)]
async fn the_clock_says_when_a_slot_began() {
    let origin = at(&system_start(), 100.9);
    let (clock, _) = clock_for(shelley_only(), origin);
    let mut clock = spawn_slot_clock(clock);
    clock.slot_rx.changed().await.unwrap();
    let first = match clock.slot_rx.borrow_and_update().clone() {
        SlotSignal::Slot(slot, None) => slot.0,
        other => panic!("{other:?}"),
    };

    clock.slot_rx.changed().await.unwrap();
    let late = |signal: SlotSignal, slot: u64| match signal {
        SlotSignal::Slot(s, Some(began)) if s.0 == slot => began.elapsed().as_millis(),
        other => panic!("{other:?}, not slot {slot}"),
    };
    let on_time = late(clock.slot_rx.borrow_and_update().clone(), first + 1);
    assert!(on_time <= 5, "{on_time}");

    // The reader is busy for 3.4 slots.
    tokio::time::sleep(Duration::from_millis(3400)).await;
    let busy = late(clock.slot_rx.borrow_and_update().clone(), first + 4);
    assert!((395..=410).contains(&busy), "{busy}");
}
