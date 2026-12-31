//! What happens to the chain, in order, for the streams of the RPC server.
//!
//! The host publishes, a stream subscribes. There is ONE channel: with one for the blocks and
//! another for the roll backs a stream cannot tell which came first, and it could apply a block
//! of the new chain before it undoes those of the old one.
//!
//! A stream that lags by more than the capacity gets `RecvError::Lagged` and must end with
//! `Status::resource_exhausted`: what it missed can be a roll back.
//!
//! When the host's half is gone, because the node stops or cannot read its chain, a stream gets
//! `RecvError::Closed`, a new one at once, and must end with [`feed_has_ended`]. Without that it
//! would look like one of a chain on which nothing happens.

use tokio::sync::broadcast;
use tonic::Status;

use crate::context::TipInfo;

/// How many events a stream can be behind.
pub const DEFAULT_TIP_EVENTS_CAP: usize = 1024;

/// The chain rolled back to this point; slot 0 and a hash of zeros is the origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TipRollback {
    pub slot: u64,
    pub hash: [u8; 32],
}

#[derive(Clone, Debug)]
pub enum TipEvent {
    Apply(TipInfo),
    Rollback(TipRollback),
}

/// Cheap to clone. Made by the host and passed to
/// [`RpcServer::start`](crate::server::RpcServer::start).
#[derive(Clone, Debug)]
pub struct TipFeed {
    /// The publishers keep the channel open, and only they.
    events: broadcast::WeakSender<TipEvent>,
}

impl TipFeed {
    pub fn new() -> (Self, TipPublisher) {
        Self::with_capacity(DEFAULT_TIP_EVENTS_CAP)
    }

    pub fn with_capacity(events: usize) -> (Self, TipPublisher) {
        let (events, _) = broadcast::channel(events);
        let feed = Self {
            events: events.downgrade(),
        };
        (feed, TipPublisher { events })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<TipEvent> {
        match self.events.upgrade() {
            Some(events) => events.subscribe(),
            // Closed, as its sender is dropped here.
            None => broadcast::channel(1).1,
        }
    }
}

/// How a stream ends when there is nothing more to come.
pub(crate) fn feed_has_ended() -> Status {
    Status::unavailable("the node does not follow its chain any more; reconnect and resync")
}

/// The host's half of a [`TipFeed`]. That nobody listens is not an error.
#[derive(Clone, Debug)]
pub struct TipPublisher {
    events: broadcast::Sender<TipEvent>,
}

impl TipPublisher {
    pub fn announce_apply(&self, ev: TipInfo) {
        let _ = self.events.send(TipEvent::Apply(ev));
    }

    pub fn announce_rollback(&self, ev: TipRollback) {
        let _ = self.events.send(TipEvent::Rollback(ev));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::Era;

    fn block(slot: u64) -> TipInfo {
        TipInfo {
            slot,
            hash: [slot as u8; 32],
            block_number: slot,
            era: Era::Conway,
        }
    }

    #[tokio::test]
    async fn a_subscriber_gets_the_events_in_the_order_they_happened() {
        let (feed, host) = TipFeed::new();
        let mut events = feed.subscribe();
        host.announce_apply(block(100));
        let to = TipRollback {
            slot: 90,
            hash: [2; 32],
        };
        host.announce_rollback(to.clone());
        host.announce_apply(block(95));

        let mut seen = Vec::new();
        for _ in 0..3 {
            seen.push(match events.recv().await.unwrap() {
                TipEvent::Apply(tip) => ("apply", tip.slot),
                TipEvent::Rollback(ev) => {
                    assert_eq!(ev, to);
                    ("rollback", ev.slot)
                }
            });
        }
        assert_eq!(seen, [("apply", 100), ("rollback", 90), ("apply", 95)]);
    }

    #[tokio::test]
    async fn no_subscribers_is_not_an_error() {
        let (_feed, host) = TipFeed::with_capacity(4);
        for slot in 0..10 {
            host.announce_apply(block(slot));
        }
    }

    #[tokio::test]
    async fn without_the_host_a_subscription_is_closed() {
        let (feed, host) = TipFeed::new();
        let mut events = feed.subscribe();
        host.clone().announce_apply(block(1));
        drop(host);
        assert!(events.recv().await.is_ok());
        for mut events in [events, feed.subscribe()] {
            let next = events.try_recv();
            assert!(matches!(next, Err(broadcast::error::TryRecvError::Closed)));
        }
    }
}
