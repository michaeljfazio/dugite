//! The forge loop's clock: Haskell's hard-fork `BlockchainTime`, and the watcher
//! that runs the forge on it.
//!
//! Source: ouroboros-consensus 5.4.0.1, `BlockchainTime/WallClock/HardFork.hs`
//! (HF) unless stated.
//!
//! - `getCurrentSlot'` (HF L157-176): `now <- systemTimeCurrent`, then
//!   `HF.cachedRunQuery run $ HF.wallclockToSlot now` yields `(slot, _inSlot,
//!   timeLeft)`, the slot of the era the time falls in and the time left in it;
//!   `PastHorizon` yields `CurrentSlotUnknown` with the backoff delay and a
//!   `TraceCurrentSlotUnknown`.
//! - The summary that query runs against is `hardForkSummary cfg ledgerState`
//!   (HF L76-77, L101-102) of the ChainDB's CURRENT ledger (`Node.hs` L553-554),
//!   in which the open era ends at the safe-zone horizon counted from the ledger
//!   tip (`State/Infra.hs` L194-304): a wall clock at or past it has no slot.
//!   [`EraHistory::summary_at_tip`] builds it. `runWithCachedSummary`
//!   (`History/Caching.hs` L22-58) keeps the summary it has and recomputes it
//!   from the ledger only when a query fails with `PastHorizon`, then retries
//!   once; [`ForgeClock`] does the same.
//! - `loop`/`go` (HF L111-119): `threadDelay (nominalDelay delay)` for exactly
//!   that `timeLeft`, `getCurrentSlot'` again, `checkValidClockChange`, write the
//!   slot variable, continue with the NEW time and delay.
//! - `checkValidClockChange` (HF L121-151): a larger slot is taken as it is (a
//!   stalled process misses slots); the same or a smaller slot is a clock that
//!   was set back: within `hfbtMaxClockRewind` it traces
//!   `TraceSystemClockMovedBack prevTime newTime` and KEEPS the previous slot
//!   ("the current slot never decreases, we just wait a bit longer in the same
//!   slot", HF L62-64); beyond it `throwIO (SystemClockMovedBack m n)`.
//! - A wake BEFORE the boundary is that same case, `m >= n` with `n == m` (HF
//!   L142-149: "We could have @n == m@ or @n < m@ only if the user's system clock
//!   was adjusted (say by an NTP process)"). The delay is slept on the monotonic
//!   clock and the slot is read from the wall clock; when the wall clock runs
//!   behind the monotonic one, by a step or by a slew, the reading after a full
//!   `timeLeft` is still in the old slot. Haskell then traces the Warning, keeps
//!   the slot, and sleeps the new, short `timeLeft` (HF L114-119); the slot
//!   variable does not change, so the forging thread does not run. So does this
//!   clock: the old slot is not checked again and the new one is checked once,
//!   at or after its start. The Warning in that case is cardano-node's own.
//!   (HF L104-176 read at 5.5.0.0 as well: the same text.)
//! - `systemTimeWait` (`WallClock/Default.hs` L23-34): before the system start,
//!   `TraceStartTimeInTheFuture` and wait for it.
//! - The forging thread is `knownSlotWatcher` (`BlockchainTime/API.hs` L57-77,
//!   over `Util/STM.hs` L148-152 `blockUntilChanged`): it runs once per CHANGE of
//!   the slot variable to a known slot; a repeat of the same slot, or an unknown
//!   slot, does not run it. `NodeKernel.forkBlockForging` (L545) is that action.
//!
//! cardano-node's values (`Ouroboros/Consensus/Node.hs` L552-563):
//! `hfbtBackoffDelay = pure $ BackoffDelay 60`, `hfbtMaxClockRewind =
//! secondsToNominalDiffTime 20`. The trace events are `Warning` in the trace
//! dispatcher (`tracing/.../Consensus.hs`, `severityFor` for
//! `StartTimeInTheFuture`, `CurrentSlotUnknown`, `SystemClockMovedBack`), with the
//! texts used below.
//!
//! Every instant is exact: the system start keeps its sub-second part, era
//! bounds are picoseconds, and the slot and the time left both come from
//! [`EraHistory`] at one `now`. The slot variable changes only at a reading taken
//! at or after the wake target, and a reading never yields a slot whose start is
//! after the reading, so no check runs before its slot starts.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use dugite_consensus::era_history::{SlotAtTime, Summary};
use dugite_consensus::EraHistory;
use dugite_primitives::time::{SlotNo, SystemStart};
use tokio::sync::RwLock;
use tracing::warn;

/// `hfbtMaxClockRewind` as cardano-node sets it.
pub(crate) const MAX_CLOCK_REWIND: Duration = Duration::from_secs(20);

/// `hfbtBackoffDelay` as cardano-node sets it.
pub(crate) const BACKOFF_DELAY: Duration = Duration::from_secs(60);

/// What the slot clock task has published: Haskell's current-slot variable as
/// the forger sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SlotSignal {
    /// Nothing yet.
    None,
    /// A new known slot (the slot variable changed), and when it began if the clock was
    /// waiting for it (see [`ForgeClock::slot_began`]).
    Slot(SlotNo, Option<tokio::time::Instant>),
    /// No system start is configured: there is no slot to read, one tick per
    /// period, and the reader consults its own clock.
    Tick(u64),
    /// The clock moved back past the tolerance. Fatal, and final: the task ends
    /// after publishing it, so no later value can replace it.
    Fatal(SystemClockMovedBack),
}

/// Why the run loop stopped on the slot clock's account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClockStop {
    /// The clock moved back beyond the tolerance (`SystemClockMovedBack`).
    MovedBack(SystemClockMovedBack),
    /// The clock task ended without publishing a fatal (it panicked). Haskell
    /// runs the clock with `forkLinkedThread` (`HardFork.hs` L82-84), so its
    /// death kills the node; a silent loop with no leadership checks and no
    /// rewind detection would be worse than stopping.
    TaskDied,
}

/// The slot clock as its own task, the shape of Haskell's
/// `hardForkBlockchainTime` (a thread of its own, `forkLinkedThread`, writing the
/// slot variable). The forger waits on the variable (`knownSlotWatcher`,
/// `blockUntilChanged`) and reads its LATEST value: slots it did not get to are
/// not replayed. Nothing in the node's run loop (block apply, mempool sweeps,
/// peer management) can delay the clock, its rewind hold, or its fatal
/// DETECTION. ACTING on a fatal still waits for the run-loop arm body in
/// progress (the same bound as the leadership check; see the forging-task
/// issue). The fatal `SystemClockMovedBack` is published on the same variable
/// (Haskell throws it from the clock thread and the node shuts down).
pub(crate) struct SlotClock {
    pub(crate) slot_rx: tokio::sync::watch::Receiver<SlotSignal>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for SlotClock {
    /// A dropped `JoinHandle` detaches; the clock must stop with its owner.
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Run `clock` as its own task.
pub(crate) fn spawn_slot_clock(mut clock: ForgeClock) -> SlotClock {
    let (slot_tx, slot_rx) = tokio::sync::watch::channel(SlotSignal::None);
    let task = tokio::spawn(async move {
        let mut ticks = 0u64;
        loop {
            let signal = match clock.next_wake().await {
                Ok(Some(slot)) => SlotSignal::Slot(slot, clock.slot_began()),
                Ok(None) => {
                    ticks += 1;
                    SlotSignal::Tick(ticks)
                }
                Err(fatal) => SlotSignal::Fatal(fatal),
            };
            let last = matches!(signal, SlotSignal::Fatal(_));
            if slot_tx.send(signal).is_err() || last {
                return;
            }
        }
    });
    SlotClock { slot_rx, task }
}

impl SlotSignal {
    /// The `next_wake` result this signal stands for, as `Node::on_clock_wake`
    /// takes it.
    pub(crate) fn as_wake(&self) -> Option<Result<Option<SlotNo>, SystemClockMovedBack>> {
        match self {
            SlotSignal::None => None,
            SlotSignal::Slot(s, _) => Some(Ok(Some(*s))),
            SlotSignal::Tick(_) => Some(Ok(None)),
            SlotSignal::Fatal(f) => Some(Err(f.clone())),
        }
    }
}

/// How late the leadership checks begin, and how many slots go by without one. Only measured:
/// no decision reads it.
///
/// Haskell's forging thread waits for nothing but the slot. dugite's check runs on the task
/// that applies blocks, so it is late by whatever that task is doing when the slot begins.
#[derive(Default)]
pub(crate) struct CheckTimes {
    /// The slot the clock published last, and when it began.
    began: Option<(u64, tokio::time::Instant)>,
    /// The slot of the last check, while checks are due.
    last: Option<u64>,
}

/// What [`CheckTimes`] says about one leadership check.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CheckTime {
    /// From the beginning of the slot. `None` when the check was not started by the slot's
    /// beginning: the first one after the start, or one that a SIGHUP asked for.
    pub(crate) delay: Option<Duration>,
    /// The slots between the check before this one and this one.
    pub(crate) missed: u64,
}

impl CheckTimes {
    pub(crate) fn slot_began(&mut self, slot: SlotNo, began: Option<tokio::time::Instant>) {
        self.began = began.map(|began| (slot.0, began));
    }

    /// The node makes no block in this slot whoever leads it (no credentials, a chain too far
    /// behind, an era without blocks of ours). The slots until the next check are not missed,
    /// and a check of this slot after all, when a SIGHUP turns forging on in it, is not late.
    pub(crate) fn not_due(&mut self) {
        self.last = None;
        self.began = None;
    }

    /// The check of `slot` begins now.
    ///
    /// cardano-node counts its `slotsMissed` between two completed checks as well, and not
    /// across a time without forging (cardano-node 11.2.4 `Tracers/ForgingStats.hs`
    /// L179-196). It adds `slot - lastSlot`, which is one more than the slots without a check.
    pub(crate) fn check_begins(&mut self, slot: u64) -> CheckTime {
        let missed = match self.last.replace(slot) {
            Some(last) => slot.saturating_sub(last).saturating_sub(1),
            None => 0,
        };
        let began = self.began.take().filter(|(began, _)| *began == slot);
        CheckTime {
            delay: began.map(|(_, at)| at.elapsed()),
            missed,
        }
    }
}

/// (Test helper.) The slot the summary places `now` in and the instant it ends (the next slot's
/// start), from the era the slot is in. `None` when the summary cannot answer:
/// `now` is before the system start or at or past the horizon.
#[cfg(test)]
pub(crate) fn slot_and_next_start(
    summary: &Summary,
    system_start: &SystemStart,
    now: DateTime<Utc>,
) -> Option<(SlotNo, DateTime<Utc>)> {
    let at = summary.wallclock_to_slot(now, system_start).ok()?;
    Some((at.slot, now + time_left(&at)))
}

/// The time to the next slot: Haskell's third `wallclockToSlot` component. The
/// slot length is a whole number of milliseconds, so this is an exact number of
/// nanoseconds.
fn time_left(at: &SlotAtTime) -> chrono::Duration {
    chrono::Duration::nanoseconds((at.time_left_pico / 1_000) as i64)
}

/// The time spent in the slot: Haskell's second `wallclockToSlot` component.
fn time_in(at: &SlotAtTime) -> Duration {
    Duration::from_nanos((at.time_in_slot_pico / 1_000) as u64)
}

/// The ledger tip the summary is built from: Haskell's `hfbtGetLedgerState`,
/// `ledgerState <$> ChainDB.getCurrentLedger chainDB` (`Node.hs` L553-554).
/// `None` is Origin. Read without any lock the block-apply path holds.
pub(crate) type LedgerTip = Box<dyn Fn() -> Option<SlotNo> + Send + Sync>;

/// The exact wall clock the slot clock reads.
pub(crate) type WallClock = Box<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Haskell's `CurrentSlot`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CurrentSlot {
    Unknown,
    Slot(u64),
}

/// `SystemClockMovedBack m n`: the clock was set back by more than the tolerance
/// and the slot number decreased. Fatal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SystemClockMovedBack {
    pub previous: u64,
    pub now: u64,
}

impl std::fmt::Display for SystemClockMovedBack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SystemClockMovedBack {} {}", self.previous, self.now)
    }
}

impl std::error::Error for SystemClockMovedBack {}

/// The state of Haskell's `loop`: the slot variable, the time of the reading that
/// set it, and when the next reading is due.
struct Running {
    slot_var: CurrentSlot,
    prev_time: DateTime<Utc>,
    /// When the slot of that reading began.
    began: tokio::time::Instant,
    /// The clock waited for that slot: the reading before it had a slot too.
    waited: bool,
    wake_at: tokio::time::Instant,
}

/// Waits for slot boundaries and says which slot to run the leadership check for.
pub(crate) struct ForgeClock {
    era_history: Arc<RwLock<EraHistory>>,
    system_start: Option<SystemStart>,
    /// The exact wall clock. `Utc::now` in the node; a test substitutes its own.
    clock: Box<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    /// The slot of the ledger tip the summary is built from.
    ledger_tip: LedgerTip,
    /// `runWithCachedSummary`'s cached summary: kept until a query fails.
    summary: Option<Summary>,
    max_clock_rewind: Duration,
    /// `hfbtBackoffDelay`.
    backoff: Duration,
    /// The wait when no system start is configured (no slot can be read).
    no_start_period: Duration,
    running: Option<Running>,
    /// The slot the watcher last ran for.
    last_notified: Option<u64>,
    /// The "start time in the future" trace has been emitted.
    start_wait_traced: bool,
}

impl ForgeClock {
    pub(crate) fn new(
        era_history: Arc<RwLock<EraHistory>>,
        system_start: Option<SystemStart>,
        no_start_period: Duration,
        clock: Box<dyn Fn() -> DateTime<Utc> + Send + Sync>,
        ledger_tip: LedgerTip,
    ) -> Self {
        Self {
            era_history,
            system_start,
            clock,
            ledger_tip,
            summary: None,
            max_clock_rewind: MAX_CLOCK_REWIND,
            backoff: BACKOFF_DELAY,
            no_start_period,
            running: None,
            last_notified: None,
            start_wait_traced: false,
        }
    }

    /// `HF.cachedRunQuery run $ HF.wallclockToSlot now` (`History/Caching.hs`
    /// L45-58): the cached summary answers if it can; if not, the summary is
    /// recomputed from the ledger tip as it is now, stored, and asked once more.
    async fn query_summary(
        &mut self,
        now: DateTime<Utc>,
        start: &SystemStart,
    ) -> Result<SlotAtTime, dugite_consensus::PastHorizonError> {
        if let Some(cached) = &self.summary {
            if let Ok(at) = cached.wallclock_to_slot(now, start) {
                return Ok(at);
            }
        }
        let tip = (self.ledger_tip)();
        let fresh = self.era_history.read().await.summary_at_tip(tip);
        let answer = fresh.wallclock_to_slot(now, start);
        self.summary = Some(fresh);
        answer
    }

    /// `getCurrentSlot'`: the slot now, the time of the reading, and the time to
    /// wait for the next one. Then, for the measurement only, when the slot began.
    async fn current_slot(
        &mut self,
        start: &SystemStart,
    ) -> (CurrentSlot, DateTime<Utc>, Duration, tokio::time::Instant) {
        let now = (self.clock)();
        let read_at = tokio::time::Instant::now();
        match self.query_summary(now, start).await {
            Ok(at) => (
                CurrentSlot::Slot(at.slot.0),
                now,
                time_left(&at).to_std().unwrap_or(Duration::ZERO),
                read_at.checked_sub(time_in(&at)).unwrap_or(read_at),
            ),
            Err(_) => {
                // `TraceCurrentSlotUnknown` (Warning), then the backoff delay.
                warn!(
                    time = %now,
                    "Too far from the chain tip to determine the current slot number \
                     for the time {now}"
                );
                (CurrentSlot::Unknown, now, self.backoff, read_at)
            }
        }
    }

    /// `checkValidClockChange`.
    fn check_valid_clock_change(
        &self,
        prev: (CurrentSlot, DateTime<Utc>),
        new: (CurrentSlot, DateTime<Utc>),
    ) -> Result<CurrentSlot, SystemClockMovedBack> {
        match (prev.0, new.0) {
            (CurrentSlot::Slot(m), CurrentSlot::Slot(n)) if m >= n => {
                if prev.1 - new.1 <= chrono::Duration::from_std(self.max_clock_rewind).unwrap() {
                    warn!(
                        previous_time = %prev.1,
                        new_time = %new.1,
                        "The system wall clock time moved backwards, but within our \
                         tolerance threshold. Previous 'current' time: {}. New 'current' \
                         time: {}",
                        prev.1,
                        new.1
                    );
                    Ok(prev.0)
                } else {
                    Err(SystemClockMovedBack {
                        previous: m,
                        now: n,
                    })
                }
            }
            (_, new_slot) => Ok(new_slot),
        }
    }

    /// When the slot that [`Self::next_wake`] just gave began. `None` if the clock did not
    /// wait for it but found itself in it: at the start, or after a time without a known slot.
    pub(crate) fn slot_began(&self) -> Option<tokio::time::Instant> {
        let run = self.running.as_ref()?;
        run.waited.then_some(run.began)
    }

    /// Run Haskell's clock thread and the forge watcher until the watcher has a
    /// slot to run for. The slot is the one the slot variable holds NOW: a process
    /// that stalled gets the slot it landed on once, and the slots it slept
    /// through are never handed out.
    ///
    /// `Ok(None)`: no system start is configured, so there is no slot to read; it
    /// waits one period and the caller reads its own clock.
    /// `Err`: the fatal `SystemClockMovedBack`.
    ///
    /// Cancel-safe: the state changes only at a reading, after the wake target.
    pub(crate) async fn next_wake(&mut self) -> Result<Option<SlotNo>, SystemClockMovedBack> {
        let Some(start) = self.system_start.clone() else {
            tokio::time::sleep(self.no_start_period).await;
            return Ok(None);
        };
        loop {
            match self.running.take() {
                None => {
                    // `systemTimeWait`, then the first `getCurrentSlot'`.
                    let now = (self.clock)();
                    if start.utc_time > now {
                        let to_wait = (start.utc_time - now).to_std().unwrap_or(Duration::ZERO);
                        // Haskell traces this once, before it waits; a cancelled
                        // wait that restarts here must not trace it again.
                        if !self.start_wait_traced {
                            self.start_wait_traced = true;
                            warn!(
                                "Waiting {:?} until genesis start time at {}",
                                to_wait, start.utc_time
                            );
                        }
                        tokio::time::sleep(to_wait).await;
                    }
                    let (slot, time, delay, began) = self.current_slot(&start).await;
                    self.running = Some(Running {
                        slot_var: slot,
                        prev_time: time,
                        began,
                        waited: false,
                        wake_at: tokio::time::Instant::now() + delay,
                    });
                }
                Some(run) => {
                    let wake_at = run.wake_at;
                    // Not yet due: keep the state, so a cancelled wait loses nothing.
                    self.running = Some(run);
                    tokio::time::sleep_until(wake_at).await;
                    let (slot, time, delay, began) = self.current_slot(&start).await;
                    let run = self.running.take().expect("set above");
                    let held =
                        self.check_valid_clock_change((run.slot_var, run.prev_time), (slot, time))?;
                    self.running = Some(Running {
                        slot_var: held,
                        prev_time: time,
                        began,
                        waited: run.slot_var != CurrentSlot::Unknown,
                        wake_at: tokio::time::Instant::now() + delay,
                    });
                }
            }
            // `knownSlotWatcher`: run on a change to a known slot.
            if let Some(Running {
                slot_var: CurrentSlot::Slot(n),
                ..
            }) = self.running
            {
                if self.last_notified != Some(n) {
                    self.last_notified = Some(n);
                    return Ok(Some(SlotNo(n)));
                }
            }
        }
    }
}
