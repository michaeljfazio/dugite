//! The forge loop's clock: Haskell's hard-fork `BlockchainTime`, and the watcher
//! that runs the forge on it.
//!
//! Source: ouroboros-consensus 5.4.0.1, `BlockchainTime/WallClock/HardFork.hs`
//! (HF) unless stated.
//!
//! - `getCurrentSlot'` (HF L157-175): `now <- systemTimeCurrent`, then
//!   `HF.wallclockToSlot now` yields `(slot, _inSlot, timeLeft)`, the slot of the
//!   era the time falls in and the time left in it; `PastHorizon` yields
//!   `CurrentSlotUnknown` with the backoff delay and a `TraceCurrentSlotUnknown`.
//! - `loop`/`go` (HF L111-119): `threadDelay (nominalDelay delay)` for exactly
//!   that `timeLeft`, `getCurrentSlot'` again, `checkValidClockChange`, write the
//!   slot variable, continue with the NEW time and delay.
//! - `checkValidClockChange` (HF L121-151): a larger slot is taken as it is (a
//!   stalled process misses slots); the same or a smaller slot is a clock that
//!   was set back: within `hfbtMaxClockRewind` it traces
//!   `TraceSystemClockMovedBack prevTime newTime` and KEEPS the previous slot
//!   ("the current slot never decreases, we just wait a bit longer in the same
//!   slot", HF L62-64); beyond it `throwIO (SystemClockMovedBack m n)`.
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
use dugite_consensus::EraHistory;
use dugite_primitives::time::{SlotNo, SystemStart};
use tokio::sync::RwLock;
use tracing::warn;

/// `hfbtMaxClockRewind` as cardano-node sets it.
pub(crate) const MAX_CLOCK_REWIND: Duration = Duration::from_secs(20);

/// `hfbtBackoffDelay` as cardano-node sets it.
pub(crate) const BACKOFF_DELAY: Duration = Duration::from_secs(60);

/// The slot the era history places `now` in and the instant it ends (the next
/// slot's start), from the era the slot is in. `None` when the era history cannot
/// answer: `now` is before the system start or past the horizon.
pub(crate) fn slot_and_next_start(
    eh: &EraHistory,
    system_start: &SystemStart,
    now: DateTime<Utc>,
) -> Option<(SlotNo, DateTime<Utc>)> {
    let slot = eh.wallclock_to_slot(now, system_start).ok()?;
    let next_start = eh
        .slot_to_wallclock(SlotNo(slot.0 + 1), system_start)
        .ok()?;
    Some((slot, next_start))
}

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
    wake_at: tokio::time::Instant,
}

/// Waits for slot boundaries and says which slot to run the leadership check for.
pub(crate) struct ForgeClock {
    era_history: Arc<RwLock<EraHistory>>,
    system_start: Option<SystemStart>,
    /// The exact wall clock. `Utc::now` in the node; a test substitutes its own.
    clock: Box<dyn Fn() -> DateTime<Utc> + Send + Sync>,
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
    ) -> Self {
        Self {
            era_history,
            system_start,
            clock,
            max_clock_rewind: MAX_CLOCK_REWIND,
            backoff: BACKOFF_DELAY,
            no_start_period,
            running: None,
            last_notified: None,
            start_wait_traced: false,
        }
    }

    /// `getCurrentSlot'`: the slot now, the time of the reading, and the time to
    /// wait for the next one.
    async fn current_slot(&self, start: &SystemStart) -> (CurrentSlot, DateTime<Utc>, Duration) {
        let now = (self.clock)();
        let eh = self.era_history.read().await;
        match slot_and_next_start(&eh, start, now) {
            Some((slot, next_start)) => (
                CurrentSlot::Slot(slot.0),
                now,
                (next_start - now).to_std().unwrap_or(Duration::ZERO),
            ),
            None => {
                warn!(
                    time = %now,
                    "Too far from the chain tip to determine the current slot number \
                     for the time {now}"
                );
                (CurrentSlot::Unknown, now, self.backoff)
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
                    let (slot, time, delay) = self.current_slot(&start).await;
                    self.running = Some(Running {
                        slot_var: slot,
                        prev_time: time,
                        wake_at: tokio::time::Instant::now() + delay,
                    });
                }
                Some(run) => {
                    let wake_at = run.wake_at;
                    // Not yet due: keep the state, so a cancelled wait loses nothing.
                    self.running = Some(run);
                    tokio::time::sleep_until(wake_at).await;
                    let (slot, time, delay) = self.current_slot(&start).await;
                    let run = self.running.take().expect("set above");
                    let held =
                        self.check_valid_clock_change((run.slot_var, run.prev_time), (slot, time))?;
                    self.running = Some(Running {
                        slot_var: held,
                        prev_time: time,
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
