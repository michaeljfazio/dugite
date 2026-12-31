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
pub(super) struct NotifyLog {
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

    pub(super) fn announcement(&self, point: LeiosPoint, header: &[u8], onset: DateTime<Utc>) {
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
struct Reader {
    net: Arc<LeiosNet>,
    next: u64,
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
struct Stored(Arc<LeiosNet>);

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
    /// In parts, so that a request for a whole endorser block is refused before all of it is in
    /// memory.
    fn read_transactions(&self, point: LeiosPoint, asked: &Bitmap) -> Result<Vec<Vec<u8>>, String> {
        let indices: Vec<usize> = asked.indices().collect();
        let mut transactions = Vec::with_capacity(indices.len());
        let mut bytes = 0;
        for part in indices.chunks(32) {
            let read = self.store.transactions(point, part);
            let read = read.map_err(|e| format!("{point} could not be read: {e}"))?;
            let read = read.ok_or_else(|| {
                format!("it asked for transactions of {point} that we do not have")
            })?;
            bytes += read.iter().map(Vec::len).sum::<usize>();
            if bytes > TRANSACTIONS_BYTE_LIMIT {
                return Err(format!(
                    "it asked for transactions of {point} of more than \
                     {TRANSACTIONS_BYTE_LIMIT} bytes together"
                ));
            }
            transactions.extend(read);
        }
        Ok(transactions)
    }

    /// The LeiosNotify server, until the client quits.
    pub(crate) async fn serve_notify(
        self: Arc<Self>,
        channel: &mut dugite_network::MuxChannel,
    ) -> Result<(), ProtocolError> {
        let mut reader = Reader { net: self, next: 0 };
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
