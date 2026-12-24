//! When the node-to-node server accepts the next connection.
//!
//! As ouroboros-network 2.1.1.0 (`Server/RateLimiting.hs`): before each accept, the
//! number of inbound connections is compared with `AcceptedConnectionsLimit`. From
//! the soft limit on, the accept is delayed. At the hard limit there is none until a
//! connection has ended; new peers wait in the listen queue.
//!
//! Which connections count does not depend on who opened them (`isInboundConn`,
//! `ConnectionManager/Core.hs` L257-269). One counts while the peer runs a
//! mini-protocol on it (`InboundState`, `DuplexState`), and while our governor does not
//! have it (`UnnegotiatedState Inbound`, `InboundIdleState`). One that only we use does
//! not (`OutboundUniState`, `OutboundDupState`), nor one that our governor has given up
//! after the peer had been idle (`OutboundIdleState`), nor one that is being closed
//! (`TerminatingState`).
//!
//! Not as there yet: if a connection that starts to count exceeds the limit,
//! connections are pruned there.
//!
//! dugite only: one address can hold no more than `MaxInboundPerIp` of the places.
//! cardano-node has no such limit, and there one address can take them all.

use std::collections::hash_map::{Entry, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dugite_network::accept::{limit_key, LogLimit};
use parking_lot::Mutex;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::config::AcceptedConnectionsLimit;

/// The connections that count as inbound.
#[derive(Clone, Debug)]
pub struct InboundConnections(Arc<Counts>);

#[derive(Debug)]
struct Counts {
    all: watch::Sender<usize>,
    /// By [`limit_key`]. No entry is 0, so there are no more than connections.
    by_holder: Mutex<HashMap<IpAddr, usize>>,
}

/// The place of one connection. It is free while the connection does not count, and
/// once this is dropped.
#[derive(Debug)]
pub struct InboundSlot {
    inbound: InboundConnections,
    holder: IpAddr,
    counts: bool,
}

/// What an operator does whose peers do not come with their own addresses.
pub const MANY_PEERS_BEHIND_ONE_ADDRESS: &str = "If many peers reach this node through one \
     address (NAT, a proxy, a load balancer), set MaxInboundPerIp and PerIpRateLimitN2n to 0";

/// The connections that a limit per address refuses. The remote party decides how
/// many there are, so they are counted, and one a minute is logged.
#[derive(Default)]
pub struct Refusals(LogLimit);

impl Refusals {
    /// The connection of `peer` is refused by the limit with the config key `limit`.
    /// `refused` counts them.
    pub fn note(&mut self, peer: SocketAddr, limit: &'static str, refused: &AtomicU64) {
        refused.fetch_add(1, Ordering::Relaxed);
        if let Some(left_out) = self.0.due() {
            warn!(
                %peer,
                limit,
                left_out,
                "Too many inbound connections from one address: refused one. {}",
                MANY_PEERS_BEHIND_ONE_ADDRESS
            );
        }
    }
}

/// `RateLimitDelay`.
#[derive(Debug, PartialEq)]
enum Decision {
    Accept,
    Delay(Duration),
    /// Wait until there are fewer than the hard limit.
    Wait,
}

/// `getRateLimitDecision` (L78-107).
fn decide(connections: usize, limit: &AcceptedConnectionsLimit) -> Decision {
    let (hard, soft) = (limit.hard_limit as usize, limit.soft_limit as usize);
    if connections < soft.min(hard) {
        Decision::Accept
    } else if connections >= hard {
        Decision::Wait
    } else {
        let share = (connections - soft) as f64 / (hard - soft).max(1) as f64;
        Decision::Delay(max_delay(limit).mul_f64(share))
    }
}

fn max_delay(limit: &AcceptedConnectionsLimit) -> Duration {
    // Only to keep a senseless number in the config from a panic.
    const YEAR: f64 = 365.0 * 86_400.0;
    Duration::from_secs_f64(limit.delay.clamp(0.0, YEAR))
}

impl Default for InboundConnections {
    fn default() -> Self {
        Self(Arc::new(Counts {
            all: watch::Sender::new(0),
            by_holder: Mutex::default(),
        }))
    }
}

impl InboundConnections {
    /// Count a connection from `ip` that has just been accepted.
    pub fn slot(&self, ip: IpAddr) -> InboundSlot {
        let mut slot = self.free_slot(ip);
        slot.set_counts(true);
        slot
    }

    /// For a connection to `ip` that we have opened.
    pub fn free_slot(&self, ip: IpAddr) -> InboundSlot {
        InboundSlot {
            inbound: self.clone(),
            holder: limit_key(ip),
            counts: false,
        }
    }

    /// How many connections `ip` holds.
    pub fn held_by(&self, ip: IpAddr) -> usize {
        let by_holder = self.0.by_holder.lock();
        by_holder.get(&limit_key(ip)).copied().unwrap_or(0)
    }

    /// How many all addresses hold together. The same as [`Self::count`], unless places
    /// are lost.
    pub fn held_by_all(&self) -> usize {
        self.0.by_holder.lock().values().sum()
    }

    /// How many count now.
    pub fn count(&self) -> usize {
        *self.0.all.borrow()
    }

    /// Returns when the next connection may be accepted (`runConnectionRateLimits`,
    /// L113-150).
    pub async fn before_accept(&self, limit: &AcceptedConnectionsLimit) {
        let mut count = self.0.all.subscribe();
        let connections = *count.borrow_and_update();
        match decide(connections, limit) {
            Decision::Accept => {}
            Decision::Delay(delay) => {
                debug!(
                    connections,
                    delay_ms = delay.as_millis() as u64,
                    "N2N server: over the soft limit, delaying the next accept"
                );
                tokio::time::sleep(delay).await;
            }
            Decision::Wait => {
                warn!(
                    connections,
                    limit = limit.hard_limit,
                    "N2N server: at the limit of inbound connections, accepting none until one ends"
                );
                let start = Instant::now();
                // Fails only without a sender, and `self` is one.
                let _ = count.wait_for(|n| *n < limit.hard_limit as usize).await;
                // At least the full delay, so that a last place that is freed at once
                // each time is not given away in a tight loop.
                tokio::time::sleep(max_delay(limit).saturating_sub(start.elapsed())).await;
                let connections = *count.borrow();
                info!(
                    connections,
                    "N2N server: accepting inbound connections again"
                );
            }
        }
    }
}

impl InboundSlot {
    /// Whether the connection counts from now on.
    pub fn set_counts(&mut self, counts: bool) {
        if self.counts == counts {
            return;
        }
        self.counts = counts;
        let places = &self.inbound.0;
        if counts {
            *places.by_holder.lock().entry(self.holder).or_default() += 1;
            places.all.send_modify(|n| *n += 1);
            return;
        }
        if let Entry::Occupied(mut held) = places.by_holder.lock().entry(self.holder) {
            *held.get_mut() -= 1;
            if *held.get() == 0 {
                held.remove();
            }
        }
        places.all.send_modify(|n| *n -= 1);
    }
}

impl Drop for InboundSlot {
    fn drop(&mut self) {
        self.set_counts(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: AcceptedConnectionsLimit = AcceptedConnectionsLimit {
        hard_limit: 512,
        soft_limit: 384,
        delay: 5.0,
    };

    #[test]
    fn the_decision_is_that_of_cardano_node() {
        assert_eq!(decide(383, &LIMIT), Decision::Accept);
        assert_eq!(decide(384, &LIMIT), Decision::Delay(Duration::ZERO));
        assert_eq!(
            decide(448, &LIMIT),
            Decision::Delay(Duration::from_millis(2500))
        );
        let Decision::Delay(last) = decide(511, &LIMIT) else {
            panic!("511 is under the hard limit");
        };
        assert!((last.as_secs_f64() - 5.0 * 127.0 / 128.0).abs() < 1e-6);
        assert_eq!(decide(512, &LIMIT), Decision::Wait);
        assert_eq!(decide(600, &LIMIT), Decision::Wait);
        // The two limits may be the same.
        let same = AcceptedConnectionsLimit {
            soft_limit: 512,
            ..LIMIT
        };
        assert_eq!(decide(511, &same), Decision::Accept);
        assert_eq!(decide(512, &same), Decision::Wait);
        for delay in [-1.0, f64::MAX] {
            decide(448, &AcceptedConnectionsLimit { delay, ..LIMIT });
        }
    }

    const PEER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1));

    /// Each address holds its own, and gives back what it holds.
    #[test]
    fn places_are_counted_by_address() {
        let inbound = InboundConnections::default();
        let ip = |ip: &str| ip.parse::<IpAddr>().unwrap();
        let mut slots = vec![inbound.slot(PEER), inbound.slot(PEER)];
        let other = inbound.slot(ip("192.0.2.2"));
        assert_eq!(inbound.held_by(PEER), 2);
        assert_eq!(
            inbound.held_by(ip("::ffff:192.0.2.1")),
            2,
            "the same address"
        );
        assert_eq!(inbound.held_by(ip("192.0.2.2")), 1);
        assert_eq!((inbound.held_by_all(), inbound.count()), (3, 3));
        assert_eq!(inbound.held_by(ip("::ffff:192.0.2.3")), 0);
        slots.pop();
        assert_eq!(inbound.held_by(PEER), 1);
        drop((slots, other));
        assert_eq!(inbound.held_by(PEER), 0);
        assert!(
            inbound.0.by_holder.lock().is_empty(),
            "nothing is left behind"
        );
        assert_eq!(inbound.count(), 0);
    }

    /// A host with an IPv6 /64 has 2^64 addresses.
    #[test]
    fn an_ipv6_network_of_64_bits_is_one_holder() {
        let inbound = InboundConnections::default();
        let ip = |ip: &str| ip.parse::<IpAddr>().unwrap();
        let _slots = ["2001:db8:1:2::1", "2001:db8:1:2:ffff::9"].map(|a| inbound.slot(ip(a)));
        assert_eq!(inbound.held_by(ip("2001:db8:1:2:3:4:5:6")), 2);
        assert_eq!(inbound.held_by(ip("2001:db8:1:3::1")), 0);
    }

    /// How long the next accept waits, with nothing else happening.
    async fn waits(inbound: &InboundConnections, limit: &AcceptedConnectionsLimit) -> Duration {
        let start = Instant::now();
        inbound.before_accept(limit).await;
        start.elapsed()
    }

    #[tokio::test(start_paused = true)]
    async fn open_connections_delay_the_next_accept() {
        let inbound = InboundConnections::default();
        let mut slots: Vec<_> = (0..383).map(|_| inbound.slot(PEER)).collect();
        assert_eq!(waits(&inbound, &LIMIT).await, Duration::ZERO);
        slots.extend((383..448).map(|_| inbound.slot(PEER)));
        let waited = waits(&inbound, &LIMIT).await;
        assert!(
            waited >= Duration::from_millis(2500) && waited < Duration::from_millis(2510),
            "{waited:?}"
        );
        slots.truncate(100);
        assert_eq!(waits(&inbound, &LIMIT).await, Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn at_the_hard_limit_the_accept_waits_for_an_end_and_at_least_the_delay() {
        let inbound = InboundConnections::default();
        for (ends_after, expected) in [(60, 60), (1, 5)] {
            let mut slots: Vec<_> = (0..512).map(|_| inbound.slot(PEER)).collect();
            let waiting = tokio::spawn({
                let inbound = inbound.clone();
                async move { waits(&inbound, &LIMIT).await }
            });
            tokio::time::sleep(Duration::from_secs(ends_after)).await;
            assert!(!waiting.is_finished(), "nothing has ended");
            slots.pop();
            let waited = waiting.await.unwrap();
            assert_eq!(waited.as_secs(), expected, "ended after {ends_after} s");
        }
    }
}
