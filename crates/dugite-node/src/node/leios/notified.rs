//! What a peer notifies us of (`MiniProtocol/LeiosNotify/Client/State.hs` and
//! `Client/Announcements/Validation.hs`, ouroboros-consensus 12.0.1).

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use chrono::Utc;
use dugite_network::error::ProtocolError;
use dugite_network::protocol::leios_notify::client::NotificationHandler;
use dugite_network::protocol::leios_notify::Notification;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::leios::{LeiosPoint, LeiosVote};
use dugite_primitives::time::SlotNo;
use tokio_util::sync::CancellationToken;

use super::votes::{AddedVote, Admitted, Window};
use super::{Announced, LeiosPeer, ANNOUNCEMENTS_PER_ELECTION};
use crate::node::early_header::{judge_arrival, wait_for_onset, Arrival};
use crate::node::header_shadow::Announcement;
use crate::node::wire_header::WireHeader;

/// `maxAnnouncementAgeRecv`.
const OLDEST_ANNOUNCEMENT: chrono::Duration = chrono::Duration::seconds(600);

/// What this peer has said of a slot.
#[derive(Default)]
struct Slot {
    /// The hashes of the headers by which each pool announces, and of what they announce.
    announced: Vec<(Hash28, Hash32, Hash32)>,
    bodies: Vec<Hash32>,
    transactions: Vec<Hash32>,
    /// The headers of these announcements that we could not judge. Haskell notes them and does
    /// nothing with them.
    not_judged: Vec<Hash32>,
    /// The seats whose votes it sent.
    seats: HashSet<u16>,
}

pub(in crate::node) struct Notified {
    peer: Arc<LeiosPeer>,
    slots: BTreeMap<SlotNo, Slot>,
}

fn offence(reason: impl Into<String>) -> ProtocolError {
    ProtocolError::IntegrityViolation {
        protocol: "LeiosNotify",
        reason: reason.into(),
    }
}

impl Notified {
    pub(in crate::node) fn new(peer: Arc<LeiosPeer>) -> Self {
        Self {
            peer,
            slots: BTreeMap::new(),
        }
    }

    /// The peer has announced this, and it is not wrong.
    pub(in crate::node) fn note(
        &mut self,
        (pool, header): (Hash28, Hash32),
        point: LeiosPoint,
        judged: &Announcement,
    ) {
        let slot = self.slots.entry(point.slot).or_default();
        slot.announced.push((pool, header, point.hash));
        if *judged != Announcement::Right {
            slot.not_judged.push(header);
        }
    }

    async fn announcement(&mut self, header: &[u8]) -> Result<(), ProtocolError> {
        let arrived_at = Utc::now();
        let net = Arc::clone(&self.peer.net);
        let arrived = WireHeader::read(header, 0).map_err(|e| ProtocolError::CborDecode {
            protocol: "LeiosNotify",
            reason: format!("the header of an announcement: {e}"),
        })?;
        let announced = arrived.header.as_ref().and_then(Announced::by);
        let announced = announced.ok_or_else(|| offence("a header that announces nothing"))?;
        let point = announced.point();
        let hash = Hash32::from_bytes(arrived.facts.hash);
        let pool = announced.election.pool;
        if let Some(slot) = self.slots.get(&point.slot) {
            let of_pool = slot.announced.iter().filter(|(by, ..)| *by == pool);
            if of_pool.clone().any(|(_, known, _)| *known == hash) {
                return Err(offence("the same announcement again (ErrRepeat)"));
            }
            if of_pool.count() == ANNOUNCEMENTS_PER_ELECTION {
                return Err(offence("a third announcement of one election (ErrThird)"));
            }
        }

        let Some(times) = net.shadow.slot_times() else {
            return Err(offence(
                "no announcement can be judged without the slot times",
            ));
        };
        let summary = times.era_history.read().await;
        let summary = summary.summary_at_tip(net.shadow.oldest_slot());
        let onset = match judge_arrival(&summary, &times.system_start, point.slot, arrived_at) {
            Ok(Arrival::Tolerated { onset }) => onset,
            Ok(Arrival::TooEarly { by }) => {
                let early = by.num_milliseconds();
                return Err(offence(format!(
                    "an announcement {early} ms before its slot (FarFutureHeaderException)"
                )));
            }
            Err(e) => return Err(offence(format!("the slot of an announcement: {e}"))),
        };
        // The client drops this future when it is to stop, or its connection has closed.
        let never = CancellationToken::new();
        let _ready = wait_for_onset(onset, Utc::now(), &never, std::future::pending()).await;
        let age = Utc::now() - onset;
        if age > OLDEST_ANNOUNCEMENT {
            return Err(offence("an announcement older than 600 s (ErrTooOld)"));
        }
        if point.slot < net.last_final() {
            return Err(offence(
                "an announcement before our last final block (SlotBeforeImmutableTip)",
            ));
        }
        let judged =
            net.shadow
                .judge_announcement(&net.consensus, &arrived, &never, std::future::pending());
        let judged = judged.await;
        if let Announcement::Wrong(why) = &judged {
            return Err(offence(format!("an announcement that is not valid: {why}")));
        }
        self.slots.retain(|slot, _| *slot >= net.last_final());
        if judged == Announcement::Right {
            net.announced(&announced, header, onset, age);
        }
        self.note((pool, hash), point, &judged);
        Ok(())
    }

    /// All votes of a message are judged before the first is passed on.
    async fn votes(&mut self, votes: Vec<LeiosVote>) -> Result<(), ProtocolError> {
        let arrived_at = Utc::now();
        let net = Arc::clone(&self.peer.net);
        let mut admitted = Vec::with_capacity(votes.len());
        for vote in votes {
            let (announcing, seat) = (vote.announcing_block, vote.seat);
            let found = self.slots.iter_mut().find(|(_, slot)| {
                let mut announced = slot.announced.iter();
                announced.any(|(_, header, _)| *header == announcing)
            });
            let Some((slot, said)) = found else {
                return Err(offence(format!(
                    "a vote for the block {announcing}, which it has not announced"
                )));
            };
            if !said.seats.insert(seat) {
                return Err(offence(format!(
                    "a second vote of seat {seat} in slot {}",
                    slot.0
                )));
            }
            if *slot < net.last_final() {
                return Err(offence("a vote for a block before our last final block"));
            }
            let view = net.shadow.endorser_block_committee(*slot);
            let (Some(committee), Some(onset)) = (view, net.onset_of(*slot).await) else {
                if said.not_judged.contains(&announcing) {
                    continue;
                }
                return Err(offence("a vote for a slot past the range of our forecast"));
            };
            let window = Window::of(onset, &committee.limits);
            let wrong_time = |why| offence(format!("a vote {why}"));
            window.admits(arrived_at).map_err(wrong_time)?;
            if committee.seats.len() <= usize::from(seat) {
                return Err(offence(format!(
                    "a vote of seat {seat}, which does not exist"
                )));
            }
            admitted.push(Admitted {
                vote,
                slot: *slot,
                window,
                committee,
            });
        }
        for vote in admitted {
            if let AddedVote::Invalid(why) = net.add_vote(vote).await {
                return Err(offence(format!("a vote that is not valid: {why}")));
            }
        }
        Ok(())
    }

    /// What this peer has said of the slot of an offer. It has to have announced what it offers.
    fn offered(&mut self, point: LeiosPoint) -> Result<&mut Slot, ProtocolError> {
        if point.slot < self.peer.net.last_final() {
            return Err(offence(format!(
                "an offer in slot {}, before our last final block",
                point.slot.0
            )));
        }
        let slot = self.slots.get_mut(&point.slot).filter(|slot| {
            let mut announced = slot.announced.iter();
            announced.any(|(_, _, hash)| *hash == point.hash)
        });
        slot.ok_or_else(|| offence(format!("an offer of {point}, which it has not announced")))
    }

    fn body(&mut self, point: LeiosPoint, size: u32) -> Result<(), ProtocolError> {
        let limits = self.peer.net.limits_at(point.slot);
        let slot = self.offered(point)?;
        if slot.bodies.contains(&point.hash) {
            return Err(offence(format!("the body of {point} is offered again")));
        }
        let most = limits.map_or(u64::MAX, |limits| limits.max_references_size);
        if size == 0 || u64::from(size) > most {
            return Err(offence(format!("a body of {size} bytes is offered")));
        }
        slot.bodies.push(point.hash);
        let peer = &self.peer;
        peer.net
            .fetch
            .lock()
            .offer_body(peer.run, point, size, None);
        peer.net.changed.notify_one();
        Ok(())
    }

    fn transactions(&mut self, point: LeiosPoint) -> Result<(), ProtocolError> {
        let slot = self.offered(point)?;
        if slot.transactions.contains(&point.hash) {
            let what = format!("the transactions of {point} are offered again");
            return Err(offence(what));
        }
        slot.transactions.push(point.hash);
        let peer = &self.peer;
        peer.net.fetch.lock().offer_transactions(peer.run, point);
        peer.net.changed.notify_one();
        Ok(())
    }
}

impl NotificationHandler for Notified {
    async fn may_ask(&self) {
        self.peer.net.reaches_the_present().await;
    }

    async fn notified(&mut self, notification: Notification) -> Result<(), ProtocolError> {
        match notification {
            Notification::Announcement(header) => self.announcement(&header).await,
            Notification::Body(point, size) => self.body(point, size),
            Notification::Transactions(point) => self.transactions(point),
            Notification::Votes(votes) => self.votes(votes).await,
        }
    }
}
