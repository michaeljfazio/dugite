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
//! A connection that starts to count may be one too many: the server decides on new ones
//! only. Others are then closed to make room, or that one itself (`mkPruneAction`,
//! `Core.hs` L720-777, and `prunePolicy`, `Diffusion/Policies.hs` L284-306): first those
//! that only the peer uses, by chance, and last those that our governor has. So at the
//! limit, a peer that we have dialled and that stops and starts to use us costs another
//! peer its connection each time the place it left was taken meanwhile. As there, no
//! connection is safe from this, local roots included. A new connection closes none.
//!
//! When our governor gives a connection up and others are closed for it, it stays what it
//! was for the count, `OutboundDupState` (L1903-1935). There nobody closes it then, though
//! nobody uses it; here it ends after the idle timeout like the others.
//!
//! dugite only: one address can hold no more than `MaxInboundPerIp` of the places.
//! cardano-node has no such limit, and there one address can take them all.

use std::collections::hash_map::{Entry, HashMap};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dugite_network::accept::{limit_key, LogLimit};
use parking_lot::Mutex;
use rand::Rng;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::config::AcceptedConnectionsLimit;

/// The connections that count as inbound.
#[derive(Clone)]
pub struct InboundConnections(Arc<Shared>);

struct Shared {
    /// `AcceptedConnectionsLimit.hardLimit`.
    hard_limit: usize,
    all: watch::Sender<usize>,
    places: Mutex<Places>,
}

#[derive(Default)]
struct Places {
    /// By the number of the [`InboundSlot`].
    taken: BTreeMap<u64, Place>,
    /// By [`limit_key`]. No entry is 0, so there are no more than connections.
    by_holder: HashMap<IpAddr, usize>,
    next: u64,
    prunes: LogLimit,
}

struct Place {
    peer: SocketAddr,
    /// The topology names the peer.
    local_root: bool,
    holder: IpAddr,
    /// `isUpstream`: our governor has the connection too (`DuplexState`).
    upstream: bool,
    /// Tells the connection to close.
    pruned: CancellationToken,
}

/// Whether a connection counts, and as what.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Counts {
    No,
    /// Our governor does not have it.
    Inbound,
    /// Both sides use it.
    Duplex,
}

/// The place of one connection. It is free while the connection does not count, once
/// the connection was chosen to be closed, and once this is dropped.
pub struct InboundSlot {
    inbound: InboundConnections,
    number: u64,
    peer: SocketAddr,
    local_root: bool,
    pruned: CancellationToken,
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

impl Places {
    /// The place `number` is free.
    fn free(&mut self, number: u64) -> Option<Place> {
        let place = self.taken.remove(&number)?;
        if let Entry::Occupied(mut held) = self.by_holder.entry(place.holder) {
            *held.get_mut() -= 1;
            if *held.get() == 0 {
                held.remove();
            }
        }
        Some(place)
    }

    /// `prunePolicy`: the `n` places whose connections are closed.
    fn to_prune(&self, n: usize, rng: &mut impl Rng) -> Vec<u64> {
        let mut order: Vec<(bool, u64, u64)> = self
            .taken
            .iter()
            .map(|(number, place)| (place.upstream, rng.random(), *number))
            .collect();
        order.sort_unstable();
        order.truncate(n);
        order.into_iter().map(|(_, _, number)| number).collect()
    }
}

impl Default for InboundConnections {
    /// Without a limit.
    fn default() -> Self {
        Self::new(usize::MAX)
    }
}

impl InboundConnections {
    /// No more than `hard_limit` count.
    pub fn new(hard_limit: usize) -> Self {
        Self(Arc::new(Shared {
            hard_limit,
            all: watch::Sender::new(0),
            places: Mutex::default(),
        }))
    }

    /// Count a connection from `peer` that has just been accepted. At the limit there is
    /// no place: others may have come to count since the server decided to accept
    /// (`includeInboundConnection`, `ConnectionManager/Core.hs` L796-803).
    pub fn slot(&self, peer: SocketAddr, local_root: bool) -> Option<InboundSlot> {
        let slot = self.free_slot(peer, local_root);
        let mut places = self.0.places.lock();
        if places.taken.len() >= self.0.hard_limit {
            // `slot` is dropped after the lock is given up.
            drop(places);
            return None;
        }
        slot.take(&mut places, false);
        drop(places);
        Some(slot)
    }

    /// For a connection to `peer` that we have opened.
    pub fn free_slot(&self, peer: SocketAddr, local_root: bool) -> InboundSlot {
        let mut places = self.0.places.lock();
        places.next += 1;
        InboundSlot {
            inbound: self.clone(),
            number: places.next,
            peer,
            local_root,
            pruned: CancellationToken::new(),
        }
    }

    /// How many connections `ip` holds.
    pub fn held_by(&self, ip: IpAddr) -> usize {
        let places = self.0.places.lock();
        places.by_holder.get(&limit_key(ip)).copied().unwrap_or(0)
    }

    /// How many all addresses hold together. The same as [`Self::count`], unless places
    /// are lost.
    pub fn held_by_all(&self) -> usize {
        self.0.places.lock().by_holder.values().sum()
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
    /// Take the place, which was free.
    fn take(&self, places: &mut Places, upstream: bool) {
        let holder = limit_key(self.peer.ip());
        let place = Place {
            peer: self.peer,
            local_root: self.local_root,
            holder,
            upstream,
            pruned: self.pruned.clone(),
        };
        places.taken.insert(self.number, place);
        *places.by_holder.entry(holder).or_default() += 1;
        self.inbound.0.all.send_replace(places.taken.len());
    }

    /// Whether the connection counts from now on. If it did not before and there are too
    /// many now, some are closed: whether that was so.
    pub fn set_counts(&mut self, counts: Counts) -> bool {
        let shared = &self.inbound.0;
        let mut places = shared.places.lock();
        // Under the lock: one that was chosen gets no place again.
        if self.pruned.is_cancelled() {
            return false;
        }
        if counts == Counts::No {
            if places.free(self.number).is_some() {
                shared.all.send_replace(places.taken.len());
            }
            return false;
        }
        let upstream = counts == Counts::Duplex;
        if let Some(place) = places.taken.get_mut(&self.number) {
            place.upstream = upstream;
            return false;
        }
        self.take(&mut places, upstream);
        let too_many = places.taken.len().saturating_sub(shared.hard_limit);
        if too_many == 0 {
            return false;
        }
        // One, as the count was within the limit before.
        for number in places.to_prune(too_many, &mut rand::rng()) {
            let Some(place) = places.free(number) else {
                continue;
            };
            place.pruned.cancel();
            let closed = place.peer;
            // A peer decides how often this is, but only a peer that we have dialled.
            if place.local_root {
                warn!(
                    %closed,
                    limit = shared.hard_limit,
                    "At the limit of inbound connections: closed the connection of a local \
                     root to make room for another"
                );
            } else if let Some(left_out) = places.prunes.due() {
                info!(
                    %closed,
                    limit = shared.hard_limit,
                    left_out,
                    "At the limit of inbound connections: closed one to make room for another"
                );
            }
        }
        shared.all.send_replace(places.taken.len());
        true
    }

    /// Cancelled when this connection was chosen to be closed.
    pub fn pruned(&self) -> CancellationToken {
        self.pruned.clone()
    }
}

impl Drop for InboundSlot {
    fn drop(&mut self) {
        self.set_counts(Counts::No);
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
        let mut slots = vec![slot(&inbound, PEER), slot(&inbound, PEER)];
        let other = slot(&inbound, ip("192.0.2.2"));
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
            inbound.0.places.lock().by_holder.is_empty(),
            "nothing is left behind"
        );
        assert_eq!(inbound.count(), 0);
    }

    /// A host with an IPv6 /64 has 2^64 addresses.
    #[test]
    fn an_ipv6_network_of_64_bits_is_one_holder() {
        let inbound = InboundConnections::default();
        let ip = |ip: &str| ip.parse::<IpAddr>().unwrap();
        let _slots = ["2001:db8:1:2::1", "2001:db8:1:2:ffff::9"].map(|a| slot(&inbound, ip(a)));
        assert_eq!(inbound.held_by(ip("2001:db8:1:2:3:4:5:6")), 2);
        assert_eq!(inbound.held_by(ip("2001:db8:1:3::1")), 0);
    }

    fn slot(inbound: &InboundConnections, ip: IpAddr) -> InboundSlot {
        inbound.slot((ip, 3001).into(), false).expect("a place")
    }

    fn free_slot(inbound: &InboundConnections, ip: IpAddr) -> InboundSlot {
        inbound.free_slot((ip, 3001).into(), false)
    }

    fn chosen(slots: &[InboundSlot]) -> Vec<usize> {
        let chosen = |n: &usize| slots[*n].pruned.is_cancelled();
        (0..slots.len()).filter(chosen).collect()
    }

    /// `prunePolicy`: those that only the peer uses go first and by chance, those that
    /// we use too only when there are no others.
    #[test]
    fn connections_that_we_use_too_are_closed_last() {
        use rand::SeedableRng;
        let inbound = InboundConnections::default();
        let mut slots: Vec<_> = (0..8).map(|_| slot(&inbound, PEER)).collect();
        for upstream in [1, 4, 6] {
            slots[upstream].set_counts(Counts::Duplex);
        }
        let places = inbound.0.places.lock();
        let mut first = std::collections::BTreeSet::new();
        for seed in 0..100 {
            let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
            let order: Vec<_> = places
                .to_prune(8, &mut rng)
                .iter()
                .map(|number| slots.iter().position(|s| s.number == *number).unwrap())
                .collect();
            assert!(
                order[..5].iter().all(|n| ![1, 4, 6].contains(n)),
                "{order:?}"
            );
            assert_eq!(order.len(), 8);
            first.insert(order[0]);
        }
        assert_eq!(first.into_iter().collect::<Vec<_>>(), [0, 2, 3, 5, 7]);
        drop(places);
        drop(slots);
        assert_eq!(inbound.count(), 0);
    }

    #[test]
    fn one_that_starts_to_count_over_the_limit_makes_room() {
        let inbound = InboundConnections::new(3);
        let mut slots: Vec<_> = (0..3).map(|_| slot(&inbound, PEER)).collect();
        slots.push(free_slot(&inbound, PEER));
        assert_eq!(chosen(&slots), [0; 0]);

        slots[3].set_counts(Counts::Duplex);
        let closed = chosen(&slots);
        assert!(closed.len() == 1 && closed[0] < 3, "{closed:?}");
        assert_eq!((inbound.count(), inbound.held_by_all()), (3, 3));
        // The one that was chosen has lost its place for good, and gives none back.
        slots[closed[0]].set_counts(Counts::Duplex);
        assert_eq!((inbound.count(), inbound.held_by_all()), (3, 3));
        drop(slots.remove(closed[0]));
        assert_eq!((inbound.count(), inbound.held_by_all()), (3, 3));
        // One that counts already closes none, whatever it counts as.
        slots[2].set_counts(Counts::Inbound);
        slots[2].set_counts(Counts::Duplex);
        assert_eq!(chosen(&slots), [0; 0]);
    }

    /// `pruneSelf`: with only connections that we use too, chance decides.
    #[test]
    fn the_one_that_starts_to_count_can_be_closed_itself() {
        for attempt in 0.. {
            assert!(attempt < 1000, "never closed");
            let inbound = InboundConnections::new(1);
            let mut slots = [free_slot(&inbound, PEER), free_slot(&inbound, PEER)];
            slots[0].set_counts(Counts::Duplex);
            slots[1].set_counts(Counts::Duplex);
            assert_eq!(chosen(&slots).len(), 1);
            assert_eq!(inbound.count(), 1);
            if chosen(&slots) == [1] {
                break;
            }
        }
    }

    /// The check and the place are one step: many at once get no more than there are.
    #[test]
    fn a_new_connection_closes_none_and_gets_no_place_at_the_limit() {
        let inbound = InboundConnections::new(10);
        let slots: Vec<_> = std::thread::scope(|scope| {
            let accept = || inbound.slot((PEER, 3001).into(), false);
            let threads: Vec<_> = (0..40).map(|_| scope.spawn(accept)).collect();
            threads
                .into_iter()
                .filter_map(|t| t.join().unwrap())
                .collect()
        });
        assert_eq!((slots.len(), inbound.count()), (10, 10));
        assert_eq!(chosen(&slots), [0; 0]);
        drop(slots);
        assert_eq!((inbound.count(), inbound.held_by_all()), (0, 0));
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
        let mut slots: Vec<_> = (0..383).map(|_| slot(&inbound, PEER)).collect();
        assert_eq!(waits(&inbound, &LIMIT).await, Duration::ZERO);
        slots.extend((383..448).map(|_| slot(&inbound, PEER)));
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
            let mut slots: Vec<_> = (0..512).map(|_| slot(&inbound, PEER)).collect();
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
