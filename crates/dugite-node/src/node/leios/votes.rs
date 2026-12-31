//! The votes on endorser blocks: which ones a peer may send (`checkLeiosVotes`,
//! ouroboros-consensus 12.0.1 `MiniProtocol/LeiosNotify/Client/State.hs`), and which ones we pass
//! on (`addVote`, `Leios/VoteState.hs`). We make no certificates: that is for block producers.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use dugite_crypto::leios::{verify_vote, Seat};
use dugite_ledger::state::LeiosSeat;
use dugite_primitives::leios::{EndorserBlockLimits, LeiosVote};
use dugite_primitives::time::SlotNo;
use parking_lot::Mutex;

use super::fetching::blocking;
use super::LeiosNet;
use crate::node::early_header::MAX_CLOCK_SKEW;

/// `voteLateGrace`: how long a vote may be on its way after it stopped being passed on.
const LATE_GRACE: TimeDelta = TimeDelta::seconds(60);

/// `leiosVoteWindow`: from when to when votes on an endorser block are passed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Window {
    from: DateTime<Utc>,
    until: DateTime<Utc>,
}

impl Window {
    pub(super) fn of(onset: DateTime<Utc>, limits: &EndorserBlockLimits) -> Self {
        let ms = |ms: u64| TimeDelta::milliseconds(ms.try_into().unwrap_or(i64::MAX / 8));
        let from = onset + ms(limits.announcement_period_ms) * 3;
        let until = from + ms(limits.vote_period_ms) + ms(limits.diffusion_period_ms);
        Self { from, until }
    }

    /// Whether an honest peer can have sent a vote that arrived at `at`.
    pub(super) fn admits(&self, at: DateTime<Utc>) -> Result<(), String> {
        if at < self.from - MAX_CLOCK_SKEW {
            let early = (self.from - at).num_milliseconds();
            return Err(format!("{early} ms before it can be cast"));
        }
        if at > self.until + LATE_GRACE {
            let late = (at - self.until).num_milliseconds();
            return Err(format!("{late} ms after it stopped being passed on"));
        }
        Ok(())
    }
}

/// The seats whose vote we have passed on, by slot, and until when.
#[derive(Default)]
pub(super) struct Votes(Mutex<BTreeMap<SlotNo, PassedOn>>);

type PassedOn = (DateTime<Utc>, HashSet<u16>);

impl Votes {
    fn has(&self, slot: SlotNo, seat: u16) -> bool {
        let slots = self.0.lock();
        slots
            .get(&slot)
            .is_some_and(|(_, seats)| seats.contains(&seat))
    }

    /// `false`: another peer was faster.
    fn record(&self, slot: SlotNo, seat: u16, until: DateTime<Utc>) -> bool {
        let mut slots = self.0.lock();
        let (_, seats) = slots.entry(slot).or_insert((until, HashSet::new()));
        seats.insert(seat)
    }

    pub(super) fn prune(&self, now: DateTime<Utc>) {
        self.0.lock().retain(|_, (until, _)| *until >= now);
    }
}

/// A vote that an honest peer can have sent, but for its signature.
pub(super) struct Admitted {
    pub vote: LeiosVote,
    pub slot: SlotNo,
    pub window: Window,
    pub committee: Arc<Vec<LeiosSeat>>,
}

impl LeiosNet {
    /// Passes a vote on if it is new and valid. The error is what is wrong with it, and that is
    /// the peer's fault.
    pub(super) async fn add_vote(self: &Arc<Self>, admitted: Admitted) -> Result<(), String> {
        let Admitted {
            vote,
            slot,
            window,
            committee,
        } = admitted;
        let received = Utc::now();
        let early = (window.from - received).to_std();
        tokio::time::sleep(early.unwrap_or(Duration::ZERO)).await;
        let seat = vote.seat;
        if received > window.until
            || !self.has_passed_on(slot, vote.announcing_block)
            || self.votes.has(slot, seat)
        {
            return Ok(());
        }
        let vote = blocking(move || {
            let seats: Vec<Seat<'_>> = committee
                .iter()
                .map(|seat| Seat {
                    stake: seat.stake.0,
                    public_key: seat.public_key.as_deref(),
                })
                .collect();
            verify_vote(&seats, &vote).map(|()| vote)
        });
        let vote = vote.await.map_err(|e| e.to_string())?;
        if self.votes.record(slot, seat, window.until) {
            self.log.vote(vote, window.until);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: EndorserBlockLimits = EndorserBlockLimits {
        max_references_size: 1,
        max_transactions_size: 1,
        max_transaction_size: 1,
        announcement_period_ms: 1_000,
        vote_period_ms: 4_000,
        diffusion_period_ms: 7_000,
    };

    /// Cast from 3 s after the slot begins, passed on until 14 s after it.
    #[test]
    fn a_vote_has_its_time() {
        let onset = DateTime::<Utc>::UNIX_EPOCH;
        let window = Window::of(onset, &LIMITS);
        let admits = |ms| window.admits(onset + TimeDelta::milliseconds(ms)).is_ok();
        assert!(!admits(999), "more than the clock skew early");
        assert!(admits(1_000));
        assert!(admits(14_000));
        assert!(admits(74_000));
        assert!(!admits(74_001));
    }

    #[test]
    fn a_seat_votes_once_in_a_slot() {
        let votes = Votes::default();
        let until = DateTime::<Utc>::UNIX_EPOCH;
        assert!(votes.record(SlotNo(5), 1, until));
        assert!(!votes.record(SlotNo(5), 1, until));
        assert!(votes.record(SlotNo(5), 2, until));
        assert!(votes.record(SlotNo(6), 1, until));
        assert!(votes.has(SlotNo(5), 2));
        votes.prune(until);
        assert!(votes.has(SlotNo(5), 2));
        votes.prune(until + TimeDelta::milliseconds(1));
        assert!(!votes.has(SlotNo(5), 2));
    }
}
