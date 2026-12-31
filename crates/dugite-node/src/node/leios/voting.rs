//! The votes of this node on endorser blocks, with the BLS keys of its credentials
//! (`Leios/Voting.hs`, ouroboros-consensus 12.0.1).
//!
//! The node votes for an endorser block when the time to vote begins, 3 * L_hdr after the start of
//! the slot in which it is announced, if then
//!
//! - it has all of the endorser block, and got the last of it while it was running;
//! - the tip of its chain announces it;
//! - the announcement was accepted within L_hdr of the start of the slot, and no other one of the
//!   same pool in the same slot;
//! - one of its keys has a seat in the committee;
//! - the transactions are valid on the ledger state of the tip;
//! - the time to vote, L_vote, is not over.
//!
//! So a node that is syncing does not vote: the time is over for what its tip announces. After a
//! switch to another fork it votes for what the new tip announces, unless it has voted in that
//! slot or a later one, or begun to judge an endorser block of a later one.
//!
//! That is remembered while the node runs and not longer, as in cardano-node. After a restart the
//! node does not vote for an endorser block that was complete before, and nothing else keeps it
//! from a second vote in one slot. Two nodes with the same key both vote. The other nodes count
//! the first vote of a seat in a slot that reaches them.
//!
//! The transactions are judged off the run loop on a copy of the ledger state, for which the
//! ledger is locked for microseconds. That begins as soon as the endorser block is complete and
//! announced by the tip, and stops when the tip moves or the time to vote ends.
//!
//! The tip is that of the visible chain, as `getCurrentChain`'s is of a validated one: in a fork
//! switch the ledger passes blocks that never become it.
//! Nor does the voter wait for a block that is being applied to look at it.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, TimeDelta, Utc};
use dugite_ledger::eras::endorser_block::{BeforeVote, EndorserBlockSource, NotValid};
use dugite_primitives::hash::Hash32;
use dugite_primitives::leios::{LeiosPoint, LeiosVote};
use dugite_primitives::time::SlotNo;
use dugite_storage::EndorserBlocks;
use parking_lot::Mutex;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::fetching::blocking;
use super::votes::{AddedVote, Admitted, Window};
use super::LeiosNet;
use crate::forge::BlockProducerCredentials;
use crate::node::endorser_blocks::Stored;
use crate::node::forging_control::ForgingControl;
use crate::node::header_shadow::Committee;
use crate::node::visible_chain::{OurTip, TipLedgers};

/// `NotVotedReason`: why the node does not vote for an endorser block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::node) enum NotVoted {
    NoLedgerView,
    NotOnCommittee,
    NotAccepted,
    AnnouncedLate(TimeDelta),
    TipDoesNotAnnounce,
    NotStored,
    Invalid(String),
    Equivocated,
    TooLate,
    NotAdded(AddedVote),
    /// The node votes in no slot before this one any more.
    Superseded(SlotNo),
}

impl std::fmt::Display for NotVoted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoLedgerView => f.write_str("our last final block is too old to tell who votes"),
            Self::NotOnCommittee => f.write_str("none of our keys has a seat"),
            Self::NotAccepted => f.write_str("its announcement was not accepted"),
            Self::AnnouncedLate(age) => {
                let ms = age.num_milliseconds();
                write!(f, "it was announced {ms} ms after its slot began")
            }
            Self::TipDoesNotAnnounce => f.write_str("the tip of our chain does not announce it"),
            Self::NotStored => f.write_str("it is not stored any more"),
            Self::Invalid(why) => write!(f, "it is not valid: {why}"),
            Self::Equivocated => f.write_str("its pool announced two in this slot"),
            Self::TooLate => f.write_str("we were not ready before the time to vote ended"),
            Self::NotAdded(why) => write!(f, "our own vote was not taken: {why:?}"),
            Self::Superseded(slot) => write!(f, "we vote in no slot before {}", slot.0),
        }
    }
}

/// An endorser block, and the header that announces it.
type Announcing = (LeiosPoint, Hash32);

/// `VoteRound`: an endorser block that became complete, until the time to vote ends.
struct Round {
    committee: Committee,
    window: Window,
    /// When the time to vote ends. The votes are passed on for longer.
    closes: DateTime<Utc>,
    credentials: Arc<BlockProducerCredentials>,
    /// The positions of the keys that have a seat, and the seats.
    seats: Vec<(usize, u16)>,
    /// Whether it is decided if we vote.
    concluded: bool,
}

type Judging = Pin<Box<dyn Future<Output = Result<(), NotVoted>> + Send>>;

/// What the tip announces, being judged. Dropping it stops that.
struct Current {
    announcing: Announcing,
    /// Never locked: the lock makes a [`Voter`] one that threads may share.
    ready: Mutex<Judging>,
}

pub(crate) struct Voter {
    net: Arc<LeiosNet>,
    ledgers: watch::Receiver<TipLedgers>,
    tip: watch::Receiver<OurTip>,
    forging: Arc<ForgingControl>,
    rounds: BTreeMap<LeiosPoint, Round>,
    /// We vote in no slot before this one.
    floor: SlotNo,
    current: Option<Current>,
}

fn until(time: DateTime<Utc>) -> impl Future<Output = ()> {
    tokio::time::sleep((time - Utc::now()).to_std().unwrap_or_default())
}

fn not_voted(point: LeiosPoint, why: &NotVoted) {
    match why {
        NotVoted::Invalid(_) | NotVoted::NotAdded(_) => {
            warn!(endorser_block = %point, "No vote for an endorser block: {why}");
        }
        _ => debug!(endorser_block = %point, "No vote for an endorser block: {why}"),
    }
}

impl Voter {
    pub(crate) fn new(
        net: Arc<LeiosNet>,
        ledgers: watch::Receiver<TipLedgers>,
        tip: watch::Receiver<OurTip>,
        forging: Arc<ForgingControl>,
    ) -> Self {
        Self {
            net,
            ledgers,
            tip,
            forging,
            rounds: BTreeMap::new(),
            floor: SlotNo(0),
            current: None,
        }
    }

    /// Never ends. A panic of the ledger on an endorser block is one here, and stops the node, as
    /// in cardano-node.
    pub(crate) async fn run(mut self) {
        let store = Arc::clone(&self.net.store);
        let mut completed = store.completions();
        let mut tip_moved = self.tip.clone();
        let mut complete: BTreeSet<_> = store.complete_points(SlotNo(0)).into_iter().collect();
        loop {
            let closes = self.rounds.values().map(|round| round.closes).min();
            let closes = async {
                match closes {
                    Some(at) => until(at).await,
                    None => std::future::pending().await,
                }
            };
            let ready = async {
                match &mut self.current {
                    Some(current) => current.ready.get_mut().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                ready = ready => self.conclude(ready).await,
                () = closes => self.end_rounds(),
                Ok(()) = completed.changed() => {
                    let from = self.net.last_final();
                    complete.retain(|point| point.slot >= from);
                    for point in store.complete_points(from) {
                        if complete.insert(point) {
                            self.begin_round(point).await;
                        }
                    }
                }
                Ok(()) = tip_moved.changed() => {}
            }
            self.follow_the_tip();
        }
    }

    async fn keys(&self) -> Option<Arc<BlockProducerCredentials>> {
        let credentials = self.forging.credentials().await?;
        (!credentials.voting_keys.is_empty()).then_some(credentials)
    }

    /// `newVoteRound`.
    async fn begin_round(&mut self, point: LeiosPoint) {
        let Some(credentials) = self.keys().await else {
            return;
        };
        let committee = self.net.shadow.endorser_block_committee(point.slot);
        let onset = self.net.onset_of(point.slot).await;
        let (Some(committee), Some(onset)) = (committee, onset) else {
            return not_voted(point, &NotVoted::NoLedgerView);
        };
        let seat_of = |key: &[u8; 192]| {
            let mut keys = committee
                .seats
                .iter()
                .map(|seat| seat.public_key.as_deref());
            keys.position(|of_seat| of_seat == Some(&key[..]))
        };
        let keys = credentials.voting_keys.iter().enumerate();
        let seats = keys.filter_map(|(i, key)| {
            let seat = seat_of(key.public_key())?;
            Some((i, u16::try_from(seat).ok()?))
        });
        let seats: Vec<_> = seats.collect();
        if seats.is_empty() {
            return not_voted(point, &NotVoted::NotOnCommittee);
        }
        let window = Window::of(onset, &committee.limits);
        let period = committee.limits.vote_period_ms;
        let period = TimeDelta::milliseconds(period.try_into().unwrap_or(i64::MAX / 8));
        let round = Round {
            closes: window.from + period,
            window,
            committee,
            credentials,
            seats,
            concluded: false,
        };
        self.rounds.insert(point, round);
    }

    /// What the tip of our chain announces.
    fn announced_by_tip(&self) -> Option<Announcing> {
        self.tip.borrow().announces
    }

    /// `currentRoundChanged`.
    fn follow_the_tip(&mut self) {
        if self.rounds.is_empty() {
            self.current = None;
            return;
        }
        let wanted = self.announced_by_tip().filter(|(point, _)| {
            let round = self.rounds.get(point);
            point.slot >= self.floor && round.is_some_and(|round| !round.concluded)
        });
        if wanted == self.current.as_ref().map(|current| current.announcing) {
            return;
        }
        self.current = wanted.map(|announcing| {
            let (point, _) = announcing;
            self.floor = self.floor.max(point.slot);
            let (net, ledgers) = (Arc::clone(&self.net), self.ledgers.clone());
            let round = &self.rounds[&point];
            let latest = round.committee.limits.announcement_period_ms;
            let ready = make_ready(net, ledgers, announcing, latest, round.window.from);
            Current {
                announcing,
                ready: Mutex::new(Box::pin(ready)),
            }
        });
    }

    /// `windowEnded`.
    fn end_rounds(&mut self) {
        let now = Utc::now();
        let over = |round: &Round| round.closes <= now;
        let ended = self.rounds.iter().filter(|(_, round)| over(round));
        let undecided = ended.filter(|(_, round)| !round.concluded);
        let undecided: Vec<_> = undecided.map(|(point, _)| *point).collect();
        self.rounds.retain(|_, round| !over(round));
        if undecided.is_empty() {
            return;
        }
        let tip = self.announced_by_tip();
        for point in undecided {
            let why = match tip {
                _ if point.slot < self.floor => NotVoted::Superseded(self.floor),
                Some((announced, header)) if announced == point => {
                    match self.net.accepted_after(point.slot, header) {
                        Some(_) => NotVoted::TooLate,
                        None => NotVoted::NotAccepted,
                    }
                }
                _ => NotVoted::TipDoesNotAnnounce,
            };
            not_voted(point, &why);
        }
    }

    /// The time to vote has come, or it is known before that we do not vote.
    async fn conclude(&mut self, ready: Result<(), NotVoted>) {
        let Some(Current { announcing, .. }) = self.current.take() else {
            return;
        };
        let (point, header) = announcing;
        if ready.is_ok() && self.announced_by_tip() != Some(announcing) {
            return;
        }
        let Some(round) = self.rounds.get_mut(&point) else {
            return;
        };
        if ready.is_ok() && round.closes <= Utc::now() {
            // The end of the round says why.
            return;
        }
        round.concluded = true;
        if let Err(why) = ready {
            return not_voted(point, &why);
        }
        // No other vote in this slot, nor in an earlier one.
        self.floor = self.floor.max(SlotNo(point.slot.0 + 1));
        for &(key, seat) in &round.seats {
            let vote = LeiosVote {
                announcing_block: header,
                seat,
                signature: round.credentials.voting_keys[key].sign(header.as_ref()),
            };
            info!(endorser_block = %point, seat, "Voted for an endorser block");
            let added = self.net.add_vote(Admitted {
                vote,
                slot: point.slot,
                window: round.window,
                committee: round.committee.clone(),
            });
            match added.await {
                AddedVote::Added => {}
                why => not_voted(point, &NotVoted::NotAdded(why)),
            }
        }
    }
}

/// `attemptToVote`: judge what the tip announces, and wait until the time to vote begins.
pub(in crate::node) async fn make_ready(
    net: Arc<LeiosNet>,
    mut ledgers: watch::Receiver<TipLedgers>,
    announcing: Announcing,
    latest_ms: u64,
    from: DateTime<Utc>,
) -> Result<(), NotVoted> {
    let (point, header) = announcing;
    let age = net.is_accepted(point.slot, header).await;
    if age > TimeDelta::milliseconds(latest_ms.try_into().unwrap_or(i64::MAX / 8)) {
        return Err(NotVoted::AnnouncedLate(age));
    }
    if net.is_equivocated(point.slot, header) {
        return Err(NotVoted::Equivocated);
    }

    let began = Instant::now();
    let stored = Stored(Arc::clone(&net.store));
    let endorser_block = blocking(move || stored.endorser_block(point)).await;
    let endorser_block = endorser_block.map_err(NotVoted::Invalid)?;
    let endorser_block = endorser_block.ok_or(NotVoted::NotStored)?;
    let transactions = endorser_block.transactions.len();
    let horizon = match net.shadow.slot_times() {
        Some(times) => {
            // Not the later horizon that blocks are held to: that one is made so that no valid
            // block is refused.
            let history = times.era_history.read().await;
            history.safe_zone_horizon_slot(point.slot)
        }
        None => None,
    };
    // Of the tip that peers see (`withReadOnlyForkerAtPoint` at the announcing block), wherever
    // the ledger is meanwhile. If it is not there yet, our tip has moved on, and the voter drops
    // this, or the copy is about to be made.
    let is_announcing = |ledgers: &TipLedgers| {
        let newest = ledgers.newest.as_ref();
        newest.is_some_and(|at| OurTip::of(&at.state).announces == Some(announcing))
    };
    let newest = match ledgers.wait_for(is_announcing).await {
        Ok(ledgers) => ledgers.newest.clone(),
        Err(_) => None,
    };
    let Some(newest) = newest else {
        return std::future::pending().await;
    };
    let state = BeforeVote(newest.state.clone_for_mempool());
    drop(newest);
    let stop = CancellationToken::new();
    let _stops_when_dropped = stop.clone().drop_guard();
    let judged = blocking(move || {
        let is_over = || stop.is_cancelled();
        state.validate(&endorser_block, horizon, &is_over)
    });
    match judged.await {
        Ok(()) => {}
        Err(NotValid::Stopped) => return std::future::pending().await,
        Err(NotValid::Invalid(why)) => return Err(NotVoted::Invalid(why)),
    }
    let ms = began.elapsed().as_millis() as u64;
    debug!(endorser_block = %point, transactions, ms, "The endorser block of our tip is valid");

    until(from).await;
    if net.is_equivocated(point.slot, header) {
        return Err(NotVoted::Equivocated);
    }
    Ok(())
}
