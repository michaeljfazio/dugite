//! What a header waits for before it is judged: ouroboros-consensus 5.5.0.0
//! `checkTime` (`MiniProtocol/ChainSync/Client.hs` L1712-1882).
//!
//! First the time of its slot, then the ledger view of its slot. Both come from our
//! own chain where the peer's leaves it, so every change of our chain starts the
//! question again. The caller pauses the Limit on Patience meanwhile. No lock is
//! held over a wait.

use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use chrono::{DateTime, Utc};
use dugite_ledger::state::header_state::HeaderTip;
use dugite_primitives::era::Era;
use dugite_primitives::time::SlotNo;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::early_header::{judge_arrival, wait_for_onset, Arrival, Waited};
use super::header_check::Wait;
use super::header_shadow::{PeerShadow, Standing, Unplaced};

/// How long our own chain may stand still while a header waits for something that
/// only we can supply. Haskell has no such wait.
pub(crate) const OWN_CHAIN_STALL: Duration = Duration::from_secs(300);

/// A header that still waits is reported this often.
const REPORT_EVERY: Duration = Duration::from_secs(60);

/// How the wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub(crate) enum Gate {
    /// The header can be judged. `due` is the era its slot is in, `None` while our
    /// own chain is empty.
    Ready {
        due: Option<Era>,
    },
    /// The header state at the peer's last point is not known, so this cannot tell.
    NoState,
    /// `InFutureHeaderExceedsClockSkew`: more than the tolerated skew early.
    TooEarly {
        by: chrono::Duration,
    },
    /// `CandidateTooSparse`: the peer's chain is not better than ours, and has
    /// nothing for a whole forecast range.
    TooSparse,
    /// Our own chain did not move for [`OWN_CHAIN_STALL`].
    Stalled,
    Cancelled,
    Closed,
}

/// `checkPreferTheirsOverOurs` (`Client.hs` L1840-1857): `shouldSwitch $
/// preferAnchoredCandidate ourFrag theirFrag`, which compares the two tips by
/// `preferCandidate` (`Util/AnchoredFragment.hs` L197-203).
///
/// TODO: ask `SelectView::prefers`, with our tip as `self`, once it is on main, and
/// before the check is enforced. Until then the tie-breaker is missing: at the same
/// block number the answer is yes unless it is the same block, so the header waits
/// until our chain has one block more where cardano-node may end the session.
fn could_be_better(theirs: Option<HeaderTip>, ours: Option<HeaderTip>) -> bool {
    let number = |t: Option<HeaderTip>| t.map(|t| t.block_no);
    number(theirs) > number(ours)
        || (number(theirs) == number(ours) && theirs.map(|t| t.hash) != ours.map(|t| t.hash))
}

/// `checkTime` for a header at `slot` that arrived at `arrived`, the next one on
/// `peer`'s chain. `now` reads the clock.
pub(crate) async fn wait_for_header(
    peer: &mut PeerShadow,
    addr: SocketAddr,
    slot: SlotNo,
    arrived: DateTime<Utc>,
    now: impl Fn() -> DateTime<Utc>,
    cancel: &CancellationToken,
    closed: impl Future<Output = ()>,
) -> Gate {
    tokio::pin!(closed);
    let mut changes = peer.changes();
    let started = Instant::now();
    let mut moved = started;
    let mut report = started + REPORT_EVERY;
    let mut has_begun = false;
    loop {
        // Before the chain is read: a change after that wakes the wait below.
        changes.borrow_and_update();
        // Whether Haskell waits here too, for as long as it takes.
        let (why, patient) = match peer.standing(slot) {
            Err(Unplaced::NoState) => return Gate::NoState,
            Err(Unplaced::NoOwnChain) => ("our ledger has no state yet", false),
            Ok(standing) => {
                let timed = has_begun
                    || match arrival(peer, &standing, slot, arrived).await {
                        Some(Arrival::TooEarly { by }) => return Gate::TooEarly { by },
                        Some(Arrival::Tolerated { onset }) => {
                            match wait_for_onset(onset, now(), cancel, closed.as_mut()).await {
                                Waited::Ready => {}
                                Waited::Cancelled => return Gate::Cancelled,
                                Waited::Closed => return Gate::Closed,
                            }
                            has_begun = true;
                            // Our chain can have moved in that time.
                            continue;
                        }
                        None => false,
                    };
                match standing.era {
                    Ok(due) if timed => return Gate::Ready { due },
                    // The horizon of the times is at or past the forecast range.
                    Ok(_) | Err(Wait::ForecastRange) => {
                        if !could_be_better(standing.theirs, standing.ours) {
                            return Gate::TooSparse;
                        }
                        ("the slot is past the forecast range", true)
                    }
                    Err(Wait::BeyondIntersection) => ("the slot is two epochs on", false),
                    Err(Wait::NoView) => ("there is no view for the slot's epoch", false),
                }
            }
        };
        debug!(%addr, slot = slot.0, why, "ChainSync: a header waits for our own chain");
        loop {
            let end = moved + OWN_CHAIN_STALL;
            let wake = if patient { report } else { report.min(end) };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Gate::Cancelled,
                _ = closed.as_mut() => return Gate::Closed,
                // The sender is part of `peer`, so there is always one.
                _ = changes.changed() => {
                    moved = Instant::now();
                    break;
                }
                _ = tokio::time::sleep_until(wake) => {}
            }
            let at = Instant::now();
            if !patient && at >= end {
                return Gate::Stalled;
            }
            if at >= report {
                report = at + REPORT_EVERY;
                warn!(
                    %addr,
                    slot = slot.0,
                    why,
                    waited_secs = started.elapsed().as_secs(),
                    own_chain_unchanged_secs = moved.elapsed().as_secs(),
                    "ChainSync: a header still waits for our own chain"
                );
            }
        }
    }
}

/// The header's slot against the time it arrived. `None` while the slot has no time.
async fn arrival(
    peer: &PeerShadow,
    standing: &Standing,
    slot: SlotNo,
    arrived: DateTime<Utc>,
) -> Option<Arrival> {
    let Some(times) = peer.shadow().slot_times() else {
        return Some(Arrival::Tolerated { onset: arrived });
    };
    let summary = times
        .era_history
        .read()
        .await
        .summary_at_tip(standing.intersection);
    judge_arrival(&summary, &times.system_start, slot, arrived).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::time::BlockNo;

    #[test]
    fn only_a_longer_chain_or_a_tie_can_be_better() {
        let tip = |number: u64, hash: u8| {
            Some(HeaderTip {
                slot: SlotNo(7),
                hash: Hash32::from_bytes([hash; 32]),
                block_no: BlockNo(number),
            })
        };
        for (theirs, ours, expected) in [
            (tip(5, 1), tip(4, 2), true),
            (tip(5, 1), tip(5, 2), true),
            (tip(5, 1), tip(5, 1), false),
            (tip(4, 1), tip(5, 2), false),
            (tip(0, 1), None, true),
            (None, tip(0, 1), false),
            (None, None, false),
        ] {
            assert_eq!(
                could_be_better(theirs, ours),
                expected,
                "{theirs:?} {ours:?}"
            );
        }
    }
}
