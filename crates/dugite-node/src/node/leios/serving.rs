//! What we tell our peers of endorser blocks, and what they may fetch of us
//! (`MiniProtocol/LeiosNotify/Server.hs`, `MiniProtocol/LeiosFetch/Server.hs` and the `NotifyLog`
//! of ouroboros-consensus 12.0.1).

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use dugite_network::error::ProtocolError;
use dugite_network::protocol::leios_fetch::server::EndorserBlockSource;
use dugite_network::protocol::leios_fetch::{Bitmap, TRANSACTIONS_BYTE_LIMIT};
use dugite_network::protocol::leios_notify::server::NotificationSource;
use dugite_network::protocol::leios_notify::{Notification, MAX_VOTES_PER_MESSAGE};
use dugite_network::protocol::{leios_fetch, leios_notify};
use dugite_primitives::leios::{LeiosPoint, LeiosVote};
use dugite_storage::EndorserBlocks;
use parking_lot::Mutex;
use tokio::sync::watch;

use super::fetching::blocking;
use super::LeiosNet;

/// `maxAnnouncementAgeSend`: an older announcement is not passed on, and nothing of its endorser
/// block is offered any more.
pub(super) const OLDEST_PASSED_ON: chrono::Duration = chrono::Duration::seconds(300);

#[derive(Debug, Clone)]
enum Entry {
    /// The header as it came.
    Announcement(Arc<[u8]>),
    Body(LeiosPoint, u32),
    Transactions(LeiosPoint),
    Vote(LeiosVote),
}

/// What every peer is told, in this order. A peer that connects is told what is left of it.
pub(in crate::node) struct NotifyLog {
    inner: Mutex<Inner>,
    /// The number of the next entry.
    end: watch::Sender<u64>,
}

#[derive(Default)]
struct Inner {
    /// The number of the entry in front.
    start: u64,
    /// `None`: it has expired behind one that has not.
    entries: VecDeque<Option<(Entry, DateTime<Utc>)>>,
    /// Until when an announcement of each endorser block is in the log. Peers must have the
    /// announcement before an offer.
    announced: BTreeMap<LeiosPoint, DateTime<Utc>>,
}

impl NotifyLog {
    pub(super) fn new() -> Self {
        Self {
            inner: Mutex::default(),
            end: watch::Sender::new(0),
        }
    }

    fn append(&self, inner: &mut Inner, entry: Entry, expires: DateTime<Utc>) {
        inner.entries.push_back(Some((entry, expires)));
        let end = inner.start + inner.entries.len() as u64;
        self.end.send_replace(end);
    }

    pub(in crate::node) fn announcement(
        &self,
        point: LeiosPoint,
        header: &[u8],
        onset: DateTime<Utc>,
    ) {
        let expires = onset + OLDEST_PASSED_ON;
        if expires < Utc::now() {
            return;
        }
        let mut inner = self.inner.lock();
        inner.announced.insert(point, expires);
        self.append(&mut inner, Entry::Announcement(header.into()), expires);
    }

    pub(super) fn body(&self, point: LeiosPoint, size: u32) {
        self.offer(point, Entry::Body(point, size));
    }

    pub(super) fn transactions(&self, point: LeiosPoint) {
        self.offer(point, Entry::Transactions(point));
    }

    pub(super) fn vote(&self, vote: LeiosVote, until: DateTime<Utc>) {
        self.append(&mut self.inner.lock(), Entry::Vote(vote), until);
    }

    fn offer(&self, point: LeiosPoint, offer: Entry) {
        let mut inner = self.inner.lock();
        if let Some(expires) = inner.announced.get(&point).copied() {
            self.append(&mut inner, offer, expires);
        }
    }

    pub(super) fn prune(&self, now: DateTime<Utc>) {
        let mut inner = self.inner.lock();
        inner.announced.retain(|_, expires| *expires >= now);
        for entry in &mut inner.entries {
            entry.take_if(|(_, expires)| *expires < now);
        }
        while let Some(None) = inner.entries.front() {
            inner.entries.pop_front();
            inner.start += 1;
        }
    }

    /// The next notification from entry `next` on, and `next` is moved past it.
    fn take(&self, next: &mut u64) -> Option<Notification> {
        let inner = self.inner.lock();
        *next = inner.start.max(*next);
        let mut votes = Vec::new();
        while let Some(entry) = inner.entries.get((*next - inner.start) as usize) {
            let entry = entry.as_ref().map(|(entry, _)| entry);
            match entry {
                Some(Entry::Vote(vote)) => votes.push(vote.clone()),
                Some(_) if !votes.is_empty() => break,
                _ => {}
            }
            *next += 1;
            match entry {
                Some(Entry::Announcement(header)) => {
                    return Some(Notification::Announcement(header.to_vec()));
                }
                Some(Entry::Body(point, size)) => return Some(Notification::Body(*point, *size)),
                Some(Entry::Transactions(point)) => {
                    return Some(Notification::Transactions(*point))
                }
                Some(Entry::Vote(_)) if votes.len() == MAX_VOTES_PER_MESSAGE => break,
                _ => {}
            }
        }
        (!votes.is_empty()).then_some(Notification::Votes(votes))
    }
}

/// Where one peer is in the log.
pub(in crate::node) struct Reader {
    net: Arc<LeiosNet>,
    next: u64,
}

impl Reader {
    pub(in crate::node) fn new(net: Arc<LeiosNet>) -> Self {
        Self { net, next: 0 }
    }
}

impl NotificationSource for Reader {
    async fn next(&mut self) -> Notification {
        let mut end = self.net.log.end.subscribe();
        loop {
            end.borrow_and_update();
            if let Some(notification) = self.net.log.take(&mut self.next) {
                return notification;
            }
            if end.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }
}

/// The endorser blocks that a peer may fetch.
pub(in crate::node) struct Stored(pub Arc<LeiosNet>);

impl EndorserBlockSource for Stored {
    async fn body(&self, point: LeiosPoint) -> Result<Vec<u8>, String> {
        let net = Arc::clone(&self.0);
        match blocking(move || net.store.body(point)).await {
            Ok(Some(body)) => Ok(body),
            Ok(None) => Err(format!("it asked for {point}, which we do not have")),
            Err(e) => Err(format!("{point} could not be read: {e}")),
        }
    }

    async fn transactions(&self, point: LeiosPoint, asked: Bitmap) -> Result<Vec<Vec<u8>>, String> {
        let net = Arc::clone(&self.0);
        blocking(move || net.read_transactions(point, &asked)).await
    }
}

impl LeiosNet {
    /// A request for too much is refused by the sizes in the body, before a transaction is read.
    fn read_transactions(&self, point: LeiosPoint, asked: &Bitmap) -> Result<Vec<Vec<u8>>, String> {
        let unread = |e: String| format!("{point} could not be read: {e}");
        let missing = || format!("it asked for transactions of {point} that we do not have");
        let body = self.store.body(point).map_err(|e| unread(e.to_string()))?;
        let body = body.ok_or_else(missing)?;
        let references = dugite_serialization::leios::decode_endorser_block(&body);
        let references = references.map_err(|e| unread(e.to_string()))?;
        let indices: Vec<usize> = asked.indices().collect();
        let sizes = indices.iter().map(|&index| references.get(index));
        let sizes = sizes.map(|reference| Some(reference?.size as usize));
        let bytes: usize = sizes.sum::<Option<usize>>().ok_or_else(missing)?;
        if bytes > TRANSACTIONS_BYTE_LIMIT {
            return Err(format!(
                "it asked for transactions of {point} of more than \
                 {TRANSACTIONS_BYTE_LIMIT} bytes together"
            ));
        }
        let read = self.store.transactions(point, &indices);
        read.map_err(|e| unread(e.to_string()))?.ok_or_else(missing)
    }

    /// The LeiosNotify server, until the client quits.
    pub(crate) async fn serve_notify(
        self: Arc<Self>,
        channel: &mut dugite_network::MuxChannel,
    ) -> Result<(), ProtocolError> {
        let mut reader = Reader::new(self);
        leios_notify::server::run(channel, &mut reader).await
    }

    /// The LeiosFetch server, until the client is done.
    pub(crate) async fn serve_fetch(
        self: Arc<Self>,
        channel: &mut dugite_network::MuxChannel,
    ) -> Result<(), ProtocolError> {
        leios_fetch::server::run(channel, &Stored(self)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::time::SlotNo;

    fn point(slot: u64) -> LeiosPoint {
        LeiosPoint {
            slot: SlotNo(slot),
            hash: Hash32::from_bytes([slot as u8; 32]),
        }
    }

    fn vote(seat: u16) -> LeiosVote {
        LeiosVote {
            announcing_block: Hash32::ZERO,
            seat,
            signature: [0; 48],
        }
    }

    fn all(log: &NotifyLog, next: &mut u64) -> Vec<Notification> {
        std::iter::from_fn(|| log.take(next)).collect()
    }

    #[test]
    fn an_offer_follows_its_announcement() {
        let (log, now) = (NotifyLog::new(), Utc::now());
        log.body(point(1), 7);
        log.announcement(point(1), b"header", now);
        log.body(point(1), 7);
        log.body(point(2), 7);
        log.transactions(point(1));
        let old = now - OLDEST_PASSED_ON - chrono::Duration::seconds(1);
        log.announcement(point(3), b"old", old);
        log.body(point(3), 7);
        let mut next = 0;
        let told = [
            Notification::Announcement(b"header".to_vec()),
            Notification::Body(point(1), 7),
            Notification::Transactions(point(1)),
        ];
        assert_eq!(all(&log, &mut next), told);
        assert_eq!(all(&log, &mut next), []);
        assert_eq!(all(&log, &mut 0), told, "each peer is told");
    }

    #[test]
    fn what_has_expired_is_not_told() {
        let (log, now) = (NotifyLog::new(), Utc::now());
        let second = chrono::Duration::seconds(1);
        log.announcement(point(1), b"1", now + second);
        log.announcement(point(2), b"2", now);
        log.announcement(point(3), b"3", now + second);
        log.prune(now + OLDEST_PASSED_ON);
        assert_eq!(all(&log, &mut 0).len(), 3);
        log.prune(now + OLDEST_PASSED_ON + second / 2);
        log.body(point(2), 7);
        let header = |h: &[u8]| Notification::Announcement(h.to_vec());
        assert_eq!(all(&log, &mut 0), [header(b"1"), header(b"3")]);
        let mut next = 1;
        log.prune(now + OLDEST_PASSED_ON + second * 2);
        assert_eq!(all(&log, &mut next), []);
        assert!(log.inner.lock().entries.is_empty());
        log.announcement(point(4), b"4", now + second * 9);
        assert_eq!(all(&log, &mut next), [header(b"4")], "after a gap");
    }

    #[test]
    fn at_most_16_votes_go_together_and_nothing_overtakes() {
        let (log, now) = (NotifyLog::new(), Utc::now());
        for seat in 0..18 {
            log.vote(vote(seat), now);
        }
        log.announcement(point(1), b"1", now);
        log.vote(vote(18), now);
        let votes = |seats: std::ops::Range<u16>| Notification::Votes(seats.map(vote).collect());
        let told = [
            votes(0..16),
            votes(16..18),
            Notification::Announcement(b"1".to_vec()),
            votes(18..19),
        ];
        assert_eq!(all(&log, &mut 0), told);
    }
}
