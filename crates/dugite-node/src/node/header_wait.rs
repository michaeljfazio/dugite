//! What a header waits for before it is judged: ouroboros-consensus 5.5.0.0
//! `checkTime` (`MiniProtocol/ChainSync/Client.hs` L1712-1882).
//!
//! First the time of its slot, then the ledger view of its slot. Both come from our
//! own chain where the peer's leaves it, so every change of our chain starts the
//! question again. The caller pauses the Limit on Patience meanwhile. No lock is
//! held over a wait.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use dugite_ledger::state::header_state::HeaderTip;
use dugite_primitives::era::Era;
use dugite_primitives::time::SlotNo;
use dugite_storage::SharedChainDb;
use tokio::sync::RwLock;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::connection_lifecycle::CandidateChainState;
use super::early_header::{judge_arrival, wait_for_onset, Arrival, Waited};
use super::header_check::Wait;
use super::header_shadow::{PeerShadow, Standing, Unplaced};
use super::plausible_candidate::view_of_pending;

/// How long our own chain may stand still while a header waits for something that
/// only we can supply. Haskell has no such wait.
pub(crate) const OWN_CHAIN_STALL: Duration = Duration::from_secs(300);

/// A header that still waits is reported this often.
const REPORT_EVERY: Duration = Duration::from_secs(60);

/// How long a wait goes on.
#[derive(Clone, Copy)]
enum Limit {
    /// As long as it takes, as in Haskell.
    Never,
    /// Until our own chain has stood still for [`OWN_CHAIN_STALL`].
    Still,
    /// Until [`OWN_CHAIN_STALL`] after this, whatever our chain does.
    Since(Instant),
}

/// How the wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub(crate) enum Gate {
    /// The header can be judged. `due` is the era its slot is in, `None` while our
    /// own chain is empty.
    Ready {
        due: Option<Era>,
    },
    /// `InFutureHeaderExceedsClockSkew`: more than the tolerated skew early.
    TooEarly {
        by: chrono::Duration,
    },
    /// `CandidateTooSparse`: the peer's chain is not better than ours, and has
    /// nothing for a whole forecast range.
    TooSparse,
    /// What only we can supply did not come in [`OWN_CHAIN_STALL`].
    Stalled,
    Cancelled,
    Closed,
}

/// Where the headers of the two tips are, for chains of equal length.
pub(crate) struct Tips {
    pub chain_db: Arc<SharedChainDb>,
    pub candidates: Arc<RwLock<HashMap<SocketAddr, CandidateChainState>>>,
}

impl Tips {
    /// Whether we would switch from the block `ours` to `peer`'s header `theirs`.
    /// `None` when one of them is not at hand.
    async fn prefers(&self, ours: HeaderTip, peer: SocketAddr, theirs: HeaderTip) -> Option<bool> {
        let pending = self.candidates.read().await.get(&peer).and_then(|c| {
            view_of_pending(
                &c.pending_headers,
                theirs.hash.as_bytes(),
                theirs.block_no.0,
            )
        });
        let db = self.chain_db.read().await;
        let theirs = pending.or_else(|| db.read_volatile_view(&theirs.hash))?;
        Some(db.read_volatile_view(&ours.hash)?.prefers(&theirs))
    }
}

/// `checkPreferTheirsOverOurs` (`Client.hs` L1840-1857): `shouldSwitch $
/// preferAnchoredCandidate ourFrag theirFrag`, which compares the two tips by
/// `preferCandidate` (`Util/AnchoredFragment.hs` L197-203).
///
/// A tie that cannot be decided counts as better: the header waits, and nobody is
/// blamed for what we do not have.
async fn better_than_ours(standing: &Standing, peer: SocketAddr, tips: Option<&Tips>) -> bool {
    let (theirs, ours) = match (standing.theirs, standing.ours) {
        (Some(theirs), Some(ours)) => (theirs, ours),
        (theirs, _) => return theirs.is_some(),
    };
    match theirs.block_no.cmp(&ours.block_no) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal if theirs.hash == ours.hash => false,
        Ordering::Equal => match tips {
            Some(tips) => tips.prefers(ours, peer, theirs).await.unwrap_or(true),
            None => true,
        },
    }
}

/// `checkTime` for a header at `slot` that arrived at `arrived`, the next one on
/// `peer`'s chain. `now` reads the clock. Without `tips` every tie is undecided.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn wait_for_header(
    peer: &mut PeerShadow,
    addr: SocketAddr,
    slot: SlotNo,
    arrived: DateTime<Utc>,
    now: impl Fn() -> DateTime<Utc>,
    tips: Option<&Tips>,
    cancel: &CancellationToken,
    closed: impl Future<Output = ()>,
) -> Gate {
    tokio::pin!(closed);
    let mut changes = peer.changes();
    let started = Instant::now();
    let mut moved = started;
    let mut report = started + REPORT_EVERY;
    let mut has_begun = false;
    let mut no_state_since = None;
    loop {
        // Before the chain is read: a change after that wakes the wait below.
        changes.borrow_and_update();
        let (why, limit) = match peer.standing(slot) {
            // Our ledger is on its way there.
            Err(Unplaced::NoState) if peer.is_ahead_of_our_ledger() => {
                ("our ledger is behind the peer's last header", Limit::Still)
            }
            // Our chain has moved away from there, or never was there: more blocks of it
            // are no reason to go on waiting.
            Err(Unplaced::NoState) => (
                "we do not have the header state at the peer's last header",
                Limit::Since(*no_state_since.get_or_insert_with(Instant::now)),
            ),
            Err(Unplaced::NoOwnChain) => ("our ledger has no state yet", Limit::Still),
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
                    // The horizon of the times is at or past the forecast range, so this is
                    // about our own era history.
                    Ok(_) => ("our era history has no time for the slot", Limit::Still),
                    Err(Wait::ForecastRange) => {
                        if !better_than_ours(&standing, addr, tips).await {
                            return Gate::TooSparse;
                        }
                        ("the slot is past the forecast range", Limit::Never)
                    }
                    Err(Wait::BeyondIntersection) => ("the slot is two epochs on", Limit::Still),
                    Err(Wait::UnknownVotes(tip)) => {
                        if peer.shadow().count_votes(tip).await {
                            continue;
                        }
                        (
                            "the blocks after the voting deadline cannot be counted",
                            Limit::Still,
                        )
                    }
                    Err(Wait::NoView) => ("there is no view for the slot's epoch", Limit::Still),
                }
            }
        };
        debug!(%addr, slot = slot.0, why, "ChainSync: a header waits for our own chain");
        loop {
            let end = match limit {
                Limit::Never => None,
                Limit::Still => Some(moved + OWN_CHAIN_STALL),
                Limit::Since(first) => Some(first + OWN_CHAIN_STALL),
            };
            let wake = end.map_or(report, |end| report.min(end));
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
            if end.is_some_and(|end| at >= end) {
                warn!(
                    %addr,
                    slot = slot.0,
                    why,
                    waited_secs = started.elapsed().as_secs(),
                    own_chain_unchanged_secs = moved.elapsed().as_secs(),
                    "ChainSync: a header waited too long for our own chain; ending the \
                     session, the peer is not at fault"
                );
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

    /// Without the headers a tie is undecided, and counts as better.
    #[tokio::test]
    async fn only_a_longer_chain_or_a_tie_can_be_better() {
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
            let standing = Standing {
                intersection: None,
                era: Ok(None),
                ours,
                theirs,
            };
            let peer = "127.0.0.1:1".parse().unwrap();
            assert_eq!(
                better_than_ours(&standing, peer, None).await,
                expected,
                "{theirs:?} {ours:?}"
            );
        }
    }
}
