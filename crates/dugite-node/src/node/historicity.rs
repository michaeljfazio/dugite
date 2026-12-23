//! A peer that rolls back an old header, or says it has no more while its chain ends
//! at one, is not caught up, and we do not sync from it: ouroboros-consensus 5.5.0.0
//! `MiniProtocol/ChainSync/Client/HistoricityCheck.hs`. Genesis mode only, and not
//! once we are caught up; the caller knows both.

use std::net::SocketAddr;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use dugite_primitives::block::Point;
use dugite_primitives::time::SlotNo;

use super::header_shadow::{HeaderShadow, SlotTimes};

/// `HistoricityException`: how old the header is, more than the cutoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Historical {
    pub slot: SlotNo,
    pub age: Duration,
}

/// The check of one session.
pub(crate) struct Check {
    pub shadow: Arc<HeaderShadow>,
    /// `None` outside Genesis mode (`noCheck`).
    pub cutoff_secs: Option<u64>,
    pub peer: SocketAddr,
}

impl Check {
    /// `Err` ends the session: the message `what` was about the old header `judged`.
    pub async fn judge(&self, judged: &Point, what: &str) -> anyhow::Result<()> {
        let (Some(cutoff), Some(times)) = (self.cutoff_secs, self.shadow.slot_times()) else {
            return Ok(());
        };
        let cutoff = i64::try_from(cutoff)
            .ok()
            .and_then(Duration::try_seconds)
            .unwrap_or(Duration::MAX);
        judge(times, cutoff, judged, Utc::now())
            .await
            .map_err(|old| {
                anyhow::anyhow!(
                    "ChainSync: {} sent historical {what} (judged slot {}, age {}s > cutoff \
                     {}s); disconnecting",
                    self.peer,
                    old.slot.0,
                    old.age.num_seconds(),
                    cutoff.num_seconds()
                )
            })
    }
}

/// `judgeRollback` (L203-223): the age of the header at `judged` when the message
/// arrived. Origin counts as slot 0 (`HeaderStateWithTime`).
///
/// The slot's time is that of its own era, so a Byron slot counts 20 s. One with a time
/// that no clock can show is not old: a peer can roll back to any slot it likes.
pub(crate) async fn judge(
    times: &SlotTimes,
    cutoff: Duration,
    judged: &Point,
    now: DateTime<Utc>,
) -> Result<(), Historical> {
    let slot = judged.slot().unwrap_or(SlotNo(0));
    let time = times
        .era_history
        .read()
        .await
        .slot_to_wallclock(slot, &times.system_start);
    match time.map(|time| now - time) {
        Ok(age) if age > cutoff => Err(Historical { slot, age }),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_consensus::{EraHistory, EraParams};
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::time::SystemStart;

    /// Byron with 20 s slots for one epoch of 100, then 1 s slots.
    fn times() -> SlotTimes {
        let params = |slot_length_ms, epoch_size| EraParams {
            epoch_size,
            slot_length_ms,
            safe_zone: 40,
            genesis_window: 40,
        };
        SlotTimes {
            era_history: Arc::new(tokio::sync::RwLock::new(EraHistory::from_genesis(
                params(20_000, 100),
                params(1_000, 100),
                1,
            ))),
            system_start: SystemStart {
                utc_time: DateTime::from_timestamp(1_000_000, 0).unwrap(),
            },
        }
    }

    #[tokio::test]
    async fn a_slot_whose_time_is_out_of_range_is_not_old() {
        for slot in [10_000_000_000_000, 1 << 63, u64::MAX] {
            let judged = Point::Specific(SlotNo(slot), Hash32::from_bytes([1; 32]));
            let verdict = judge(&times(), Duration::zero(), &judged, Utc::now()).await;
            assert_eq!(verdict, Ok(()), "slot {slot}");
        }
    }

    #[tokio::test]
    async fn a_header_older_than_the_cutoff_is_historical() {
        let times = times();
        let cutoff = Duration::seconds(3_600);
        let start = times.system_start.utc_time;
        for (slot, secs) in [
            (None, 0),
            (Some(0), 0),
            (Some(1), 20),
            (Some(99), 1_980),
            (Some(100), 2_000),
            (Some(101), 2_001),
        ] {
            let judged = slot.map_or(Point::Origin, |s: u64| {
                Point::Specific(SlotNo(s), Hash32::from_bytes([1; 32]))
            });
            let edge = start + Duration::seconds(secs) + cutoff;
            assert_eq!(
                judge(&times, cutoff, &judged, edge).await,
                Ok(()),
                "{slot:?}"
            );
            // `historicityCutoff < actualRollbackAge`, not in whole seconds.
            let past = edge + Duration::milliseconds(1);
            assert_eq!(
                judge(&times, cutoff, &judged, past).await,
                Err(Historical {
                    slot: SlotNo(slot.unwrap_or(0)),
                    age: cutoff + Duration::milliseconds(1),
                }),
                "{slot:?}"
            );
        }
    }
}
