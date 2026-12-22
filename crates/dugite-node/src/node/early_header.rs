//! A header that arrives before its slot begins: ouroboros-consensus 5.5.0.0
//! `MiniProtocol/ChainSync/Client/InFutureCheck.hs`, `realHeaderInFutureCheck`.
//!
//! The slot's time comes from the era summary of our ledger where the peer's chain
//! leaves ours. A slot past that summary's horizon has none yet: the caller waits
//! for our chain, whatever the clock says.

use std::future::Future;

use chrono::{DateTime, Duration, Utc};
use dugite_consensus::era_history::Summary;
use dugite_consensus::PastHorizonError;
use dugite_primitives::time::{SlotNo, SystemStart};
use tokio_util::sync::CancellationToken;

/// `defaultClockSkew`: a header may be this much early, and no more.
pub(crate) const MAX_CLOCK_SKEW: Duration = Duration::seconds(2);

/// When a header's slot begins, against the time the header arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Arrival {
    /// Not more than [`MAX_CLOCK_SKEW`] early: it is used from `onset` on.
    Tolerated { onset: DateTime<Utc> },
    /// `FarFutureHeaderException`: the peer is at fault, or our clock is slow.
    TooEarly { by: Duration },
}

/// `judgeHeaderArrival`, and the verdict of `handleHeaderArrival`. `Err` when the
/// slot is past the horizon of `summary`.
pub(crate) fn judge_arrival(
    summary: &Summary,
    system_start: &SystemStart,
    slot: SlotNo,
    arrived: DateTime<Utc>,
) -> Result<Arrival, PastHorizonError> {
    let onset = summary.slot_to_wallclock(slot, system_start)?;
    let by = onset - arrived;
    Ok(if by > MAX_CLOCK_SKEW {
        Arrival::TooEarly { by }
    } else {
        Arrival::Tolerated { onset }
    })
}

/// How a wait for a slot ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub(crate) enum Waited {
    Ready,
    /// The client was asked to stop.
    Cancelled,
    /// The connection closed.
    Closed,
}

/// Wait until `onset`, as `handleHeaderArrival` does: one delay, by the clock as
/// it is now and not as it was when the header arrived.
pub(crate) async fn wait_for_onset(
    onset: DateTime<Utc>,
    now: DateTime<Utc>,
    cancel: &CancellationToken,
    closed: impl Future<Output = ()>,
) -> Waited {
    let Ok(left) = (onset - now).to_std() else {
        return Waited::Ready;
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Waited::Cancelled,
        _ = closed => Waited::Closed,
        _ = tokio::time::sleep(left) => Waited::Ready,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_consensus::era_history::{EraHistory, EraParams};
    use std::future::pending;

    /// Two Byron epochs of 100 slots of 20 s, then slots of 1 s: slot 200 begins
    /// after 4,000 s. The start has a fraction of a second.
    fn chain() -> (EraHistory, SystemStart) {
        let era = |slot_length_ms, safe_zone| EraParams {
            epoch_size: 100,
            slot_length_ms,
            safe_zone,
            genesis_window: safe_zone,
        };
        let utc_time = DateTime::parse_from_rfc3339("2026-01-01T00:00:00.250Z")
            .unwrap()
            .with_timezone(&Utc);
        (
            EraHistory::from_genesis(era(20_000, 20), era(1_000, 30), 2),
            SystemStart { utc_time },
        )
    }

    fn judge(tip: u64, slot: u64, arrived_ms: i64) -> Result<Arrival, PastHorizonError> {
        let (history, start) = chain();
        judge_arrival(
            &history.summary_at_tip(Some(SlotNo(tip))),
            &start,
            SlotNo(slot),
            start.utc_time + Duration::milliseconds(arrived_ms),
        )
    }

    /// `tooEarly = skew < negate age`: two seconds are tolerated, a millisecond
    /// more is not. A Byron slot counts 20 s, and one after the end of Byron begins
    /// 4,000 s + 1 s per slot after the start.
    #[test]
    fn two_seconds_early_is_tolerated_and_no_more() {
        let start = chain().1.utc_time;
        for (tip, slot, onset_ms) in [
            (10, 11, 220_000),
            (199, 199, 3_980_000),
            (199, 200, 4_000_000),
            (199, 215, 4_015_000),
            (300, 301, 4_101_000),
        ] {
            let onset = start + Duration::milliseconds(onset_ms);
            for early in [-3_600_000, 0, 1, 1_999, 2_000] {
                assert_eq!(
                    judge(tip, slot, onset_ms - early),
                    Ok(Arrival::Tolerated { onset }),
                    "slot {slot}, {early} ms early"
                );
            }
            for early in [2_001, 3_600_000] {
                let by = Duration::milliseconds(early);
                assert_eq!(
                    judge(tip, slot, onset_ms - early),
                    Ok(Arrival::TooEarly { by }),
                    "slot {slot}, {early} ms early"
                );
            }
        }
    }

    /// From tip 300 the safe zone ends at 301 + 30 = 331, rounded up to the epoch
    /// boundary 400. A header of slot 399 that is far too early is the peer's
    /// fault; one of slot 400 has no time, and waits.
    #[test]
    fn a_slot_past_the_horizon_is_not_judged() {
        assert!(matches!(judge(300, 399, 0), Ok(Arrival::TooEarly { .. })));
        for slot in [400, u64::MAX] {
            assert!(judge(300, slot, 0).is_err(), "slot {slot}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_wait_ends_when_the_slot_begins() {
        let now = Utc::now();
        for (early_ms, waited_ms) in [(1_500, 1_500), (0, 0), (-10_000, 0)] {
            let before = tokio::time::Instant::now();
            let onset = now + Duration::milliseconds(early_ms);
            let end = wait_for_onset(onset, now, &CancellationToken::new(), pending()).await;
            assert_eq!(end, Waited::Ready);
            assert_eq!(
                before.elapsed().as_millis(),
                waited_ms,
                "{early_ms} ms early"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_wait_ends_at_a_cancel_or_a_closed_connection() {
        let now = Utc::now();
        let onset = now + MAX_CLOCK_SKEW;
        let before = tokio::time::Instant::now();
        let half = std::time::Duration::from_millis(500);

        let cancel = CancellationToken::new();
        let (end, ()) = tokio::join!(wait_for_onset(onset, now, &cancel, pending()), async {
            tokio::time::sleep(half).await;
            cancel.cancel();
        });
        assert_eq!((end, before.elapsed()), (Waited::Cancelled, half));

        let closed = tokio::time::sleep(half);
        let end = wait_for_onset(onset, now, &CancellationToken::new(), closed).await;
        assert_eq!((end, before.elapsed()), (Waited::Closed, 2 * half));
    }
}
