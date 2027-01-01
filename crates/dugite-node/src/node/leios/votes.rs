//! The votes on endorser blocks: which ones a peer may send (`checkLeiosVotes`,
//! ouroboros-consensus 12.0.1 `MiniProtocol/LeiosNotify/Client/State.hs`), and which ones we pass
//! on (`addVote`, `Leios/VoteState.hs`). Enough votes for one endorser block make its certificate,
//! on a relay too, as with cardano-node.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use dugite_crypto::leios::{aggregate_certificate, is_quorum, verify_vote, Seat};
use dugite_primitives::block::LeiosCert;
use dugite_primitives::hash::Hash32;
use dugite_primitives::leios::{EndorserBlockLimits, LeiosVote};
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::Rational;
use parking_lot::Mutex;
use tracing::{debug, warn};

use super::fetching::blocking;
use super::LeiosNet;
use crate::node::early_header::MAX_CLOCK_SKEW;
use crate::node::header_shadow::Committee;

/// `voteLateGrace`: how long a vote may be on its way after it stopped being passed on.
const LATE_GRACE: TimeDelta = TimeDelta::seconds(60);

/// `leiosVoteWindow`: from when to when votes on an endorser block are passed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::node) struct Window {
    pub(super) from: DateTime<Utc>,
    until: DateTime<Utc>,
}

impl Window {
    pub(in crate::node) fn of(onset: DateTime<Utc>, limits: &EndorserBlockLimits) -> Self {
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

/// `VoteState`: the votes that we have passed on, and the certificates that they make.
#[derive(Default)]
pub(in crate::node) struct Votes {
    votes: Mutex<PassedOn>,
    certificates: Mutex<Certificates>,
}

#[derive(Default)]
struct PassedOn {
    /// The votes whose time was over then are forgotten.
    pruned_at: DateTime<Utc>,
    by_slot: BTreeMap<SlotNo, Tally>,
}

/// The votes of an election slot, one of each seat. They can be for different blocks.
struct Tally {
    until: DateTime<Utc>,
    votes: BTreeMap<u16, LeiosVote>,
    total_stake: u64,
    quorum: Rational,
    stake_for: HashMap<Hash32, u128>,
}

/// By the hash of the header that announces. They are kept until our last final block is past
/// it, for whichever block of ours comes to certify it.
#[derive(Default)]
struct Certificates {
    pruned_at: Option<SlotNo>,
    by_header: HashMap<Hash32, (SlotNo, LeiosCert)>,
}

impl Votes {
    fn has(&self, slot: SlotNo, seat: u16) -> bool {
        let votes = self.votes.lock();
        let tally = votes.by_slot.get(&slot);
        tally.is_some_and(|tally| tally.votes.contains_key(&seat))
    }

    /// `recordVote`. `None`: another peer was faster, or the vote is too late. Else, if the votes
    /// for its block reach the quorum, their signatures.
    fn record(
        &self,
        vote: &LeiosVote,
        slot: SlotNo,
        until: DateTime<Utc>,
        committee: &Committee,
    ) -> Option<Option<BTreeMap<u16, [u8; 48]>>> {
        let seat = committee.seats.get(usize::from(vote.seat))?;
        let mut votes = self.votes.lock();
        if until < votes.pruned_at {
            return None;
        }
        let tally = votes.by_slot.entry(slot).or_insert_with(|| Tally {
            until,
            votes: BTreeMap::new(),
            total_stake: seat.total_active_stake.0,
            quorum: committee.quorum.clone(),
            stake_for: HashMap::new(),
        });
        if tally.votes.contains_key(&vote.seat) {
            return None;
        }
        tally.votes.insert(vote.seat, vote.clone());
        let stake = tally.stake_for.entry(vote.announcing_block).or_default();
        *stake += u128::from(seat.stake.0);
        if !is_quorum(*stake, tally.total_stake, &tally.quorum) {
            return Some(None);
        }
        let votes = tally.votes.values();
        let same = votes.filter(|other| other.announcing_block == vote.announcing_block);
        Some(Some(same.map(|vote| (vote.seat, vote.signature)).collect()))
    }

    /// `getCertificate`: of what the block with this header announces.
    pub(in crate::node) fn certificate(&self, header: &Hash32) -> Option<LeiosCert> {
        let certificates = self.certificates.lock();
        certificates.by_header.get(header).map(|(_, c)| c.clone())
    }

    /// `false`: there is one, or our last final block is past its slot.
    pub(in crate::node) fn keep(
        &self,
        header: Hash32,
        slot: SlotNo,
        certificate: LeiosCert,
    ) -> bool {
        let mut certificates = self.certificates.lock();
        let new =
            certificates.pruned_at <= Some(slot) && !certificates.by_header.contains_key(&header);
        if new {
            certificates.by_header.insert(header, (slot, certificate));
        }
        new
    }

    /// `pruneVotes`.
    pub(super) fn prune_votes(&self, now: DateTime<Utc>) {
        let mut votes = self.votes.lock();
        if now <= votes.pruned_at {
            return;
        }
        votes.pruned_at = now;
        votes.by_slot.retain(|slot, tally| {
            if tally.until >= now {
                return true;
            }
            for (header, stake) in &tally.stake_for {
                if !is_quorum(*stake, tally.total_stake, &tally.quorum) {
                    let total = tally.total_stake;
                    debug!(slot = slot.0, %header, stake, total, "Too few votes for a certificate");
                }
            }
            false
        });
    }

    /// `pruneCertificates`: a certificate is of no use once `last_final` is past what it is for.
    pub(super) fn prune_certificates(&self, last_final: SlotNo) {
        let mut certificates = self.certificates.lock();
        let at = certificates.pruned_at.max(Some(last_final));
        certificates.pruned_at = at;
        certificates
            .by_header
            .retain(|_, (slot, _)| Some(*slot) >= at);
    }
}

/// A vote that an honest peer can have sent, but for its signature.
pub(in crate::node) struct Admitted {
    pub vote: LeiosVote,
    pub slot: SlotNo,
    pub window: Window,
    pub committee: Committee,
}

/// `AddVoteResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::node) enum AddedVote {
    Added,
    TooLate,
    NotAnnounced,
    AlreadyKnown,
    Invalid(String),
}

impl LeiosNet {
    /// Passes a vote on if it is new and valid, and makes the certificate if it is the one that
    /// was missing. That one is invalid is the fault of the peer that sent it.
    pub(in crate::node) async fn add_vote(self: &Arc<Self>, admitted: Admitted) -> AddedVote {
        let Admitted {
            vote,
            slot,
            window,
            committee,
        } = admitted;
        let received = Utc::now();
        let early = (window.from - received).to_std();
        tokio::time::sleep(early.unwrap_or(Duration::ZERO)).await;
        if received > window.until {
            return AddedVote::TooLate;
        }
        if !self.has_passed_on(slot, vote.announcing_block) {
            return AddedVote::NotAnnounced;
        }
        if self.votes.has(slot, vote.seat) {
            return AddedVote::AlreadyKnown;
        }
        let verified = blocking(move || {
            let seats: Vec<Seat<'_>> = committee
                .seats
                .iter()
                .map(|seat| Seat {
                    stake: seat.stake.0,
                    public_key: seat.public_key.as_deref(),
                })
                .collect();
            verify_vote(&seats, &vote).map(|()| (vote, committee))
        })
        .await;
        let (vote, committee) = match verified {
            Ok(verified) => verified,
            Err(e) => return AddedVote::Invalid(e.to_string()),
        };
        let Some(quorum) = self.votes.record(&vote, slot, window.until, &committee) else {
            return AddedVote::AlreadyKnown;
        };
        let header = vote.announcing_block;
        self.log.vote(vote, window.until);
        // Each vote past the quorum tries again if no certificate was made.
        if let Some(signatures) = quorum.filter(|_| self.votes.certificate(&header).is_none()) {
            let seats = committee.seats.len();
            match blocking(move || aggregate_certificate(seats, &signatures)).await {
                Ok(certificate) => {
                    if self.votes.keep(header, slot, certificate) {
                        debug!(slot = slot.0, %header, "Enough votes: certificate made");
                    }
                }
                Err(e) => warn!(slot = slot.0, %header, "No certificate, despite the votes: {e}"),
            }
        }
        AddedVote::Added
    }
}

#[cfg(test)]
mod tests {
    use dugite_crypto::leios::{secret_of_seed, verify_certificate, VotingKey};
    use dugite_ledger::state::LeiosSeat;
    use dugite_primitives::hash::Hash28;
    use dugite_primitives::value::Lovelace;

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

    /// Seats of 40, 30, 20 and 10 of 100, with real keys, and a quorum of three quarters.
    fn committee() -> (Vec<VotingKey>, Committee) {
        let key = |seed| VotingKey::from_secret(&secret_of_seed(&[seed; 32])).unwrap();
        let keys: Vec<_> = (1..=4).map(key).collect();
        let seat = |(i, key): (usize, &VotingKey)| LeiosSeat {
            pool: Hash28::from_bytes([i as u8; 28]),
            stake: Lovelace(40 - 10 * i as u64),
            total_active_stake: Lovelace(100),
            public_key: Some(key.public_key().to_vec()),
        };
        let seats = Arc::new(keys.iter().enumerate().map(seat).collect());
        let quorum = Rational {
            numerator: 3,
            denominator: 4,
        };
        let committee = Committee {
            limits: LIMITS,
            seats,
            quorum,
        };
        (keys, committee)
    }

    const SLOT: SlotNo = SlotNo(5);
    const UNTIL: DateTime<Utc> = DateTime::<Utc>::UNIX_EPOCH;

    /// `recordVote`: a seat counts once in a slot, and each block for itself. The quorum is
    /// reached with exactly its share, and the certificate of those votes passes the check that
    /// a block with it is held to.
    #[test]
    fn enough_votes_for_one_block_make_a_certificate() {
        let (keys, committee) = committee();
        let (block, twin) = (Hash32::from_bytes([1; 32]), Hash32::from_bytes([2; 32]));
        let vote = |seat: u16, block: Hash32| LeiosVote {
            announcing_block: block,
            seat,
            signature: keys[usize::from(seat)].sign(block.as_ref()),
        };
        let votes = Votes::default();
        let record = |seat, block| votes.record(&vote(seat, block), SLOT, UNTIL, &committee);
        assert_eq!(record(1, block), Some(None), "30");
        assert_eq!(record(1, twin), None, "a second vote of the seat");
        assert_eq!(record(0, twin), Some(None), "40 for the other one");
        assert_eq!(record(2, block), Some(None), "50, and 90 for both");
        assert_eq!(record(3, block), Some(None), "60");

        let votes = Votes::default();
        let record = |seat, block| votes.record(&vote(seat, block), SLOT, UNTIL, &committee);
        assert_eq!(record(3, block), Some(None), "10");
        assert_eq!(record(1, block), Some(None), "40");
        assert_eq!(record(2, twin), Some(None), "20 for the other one");
        let signatures = record(0, block).unwrap().expect("80 of 75");
        assert_eq!(signatures.keys().copied().collect::<Vec<_>>(), [0, 1, 3]);

        let certificate = aggregate_certificate(4, &signatures).unwrap();
        assert_eq!(certificate.signers, [0b1101_0000]);
        let seats = committee.seats.iter().map(|seat| Seat {
            stake: seat.stake.0,
            public_key: seat.public_key.as_deref(),
        });
        let seats: Vec<_> = seats.collect();
        let check = |block: Hash32| {
            verify_certificate(&seats, 100, &committee.quorum, block.as_ref(), &certificate)
        };
        assert_eq!(check(block), Ok(()));
        assert!(check(twin).is_err());
    }

    #[test]
    fn exactly_the_quorum_is_enough() {
        let (keys, mut committee) = committee();
        committee.quorum = Rational {
            numerator: 2,
            denominator: 5,
        };
        let block = Hash32::from_bytes([1; 32]);
        let vote = LeiosVote {
            announcing_block: block,
            seat: 0,
            signature: keys[0].sign(block.as_ref()),
        };
        let votes = Votes::default();
        let quorum = votes.record(&vote, SLOT, UNTIL, &committee).unwrap();
        assert!(quorum.is_some(), "40 of 100");
        committee.quorum.numerator = 3;
        let votes = Votes::default();
        let quorum = votes.record(&vote, SLOT, UNTIL, &committee).unwrap();
        assert!(quorum.is_none(), "40 of 100, and 60 are needed");
    }

    /// `pruneVotes`, `pruneCertificates`: what is forgotten does not come back.
    #[test]
    fn votes_and_certificates_are_forgotten_in_time() {
        let (keys, committee) = committee();
        let block = Hash32::from_bytes([1; 32]);
        let vote = |seat: u16| LeiosVote {
            announcing_block: block,
            seat,
            signature: keys[usize::from(seat)].sign(block.as_ref()),
        };
        let votes = Votes::default();
        assert!(votes.record(&vote(0), SLOT, UNTIL, &committee).is_some());
        votes.prune_votes(UNTIL);
        assert!(votes.has(SLOT, 0));
        votes.prune_votes(UNTIL + TimeDelta::milliseconds(1));
        assert!(!votes.has(SLOT, 0));
        assert!(votes.record(&vote(1), SLOT, UNTIL, &committee).is_none());

        let certificate = || LeiosCert {
            signers: vec![0x80],
            signature: vec![1; 48],
        };
        assert!(votes.keep(block, SLOT, certificate()));
        assert!(!votes.keep(block, SLOT, certificate()), "one is enough");
        votes.prune_certificates(SLOT);
        assert_eq!(votes.certificate(&block), Some(certificate()));
        votes.prune_certificates(SlotNo(6));
        votes.prune_certificates(SlotNo(1));
        assert_eq!(votes.certificate(&block), None);
        assert!(!votes.keep(block, SLOT, certificate()));
    }
}
