//! How many connections each address has opened in the last minute.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::time::Duration;

use tokio::time::Instant;

use crate::accept::limit_key;

/// A connection counts for this long.
const WINDOW: Duration = Duration::from_secs(60);

/// How many addresses are remembered. Strangers decide how many there are, so with
/// more than this in a minute the one that was let in the longest ago is forgotten.
/// It then starts with nothing counted. Refusing the new one would let whoever has
/// this many addresses keep all others out.
const MAX_ADDRESSES: usize = 4096;

/// How many connections one address may open within a minute.
pub struct NewConnectionLimit {
    /// 0 is no limit.
    limit: usize,
    window: Window,
}

impl NewConnectionLimit {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            window: Window::default(),
        }
    }

    /// Whether a connection from `ip` is within the limit. It is then counted.
    pub fn admits(&mut self, ip: IpAddr) -> bool {
        self.window.admit(ip, self.limit)
    }
}

/// The connections of each address, by its [`limit_key`].
#[derive(Default)]
struct Window {
    addresses: HashMap<IpAddr, Recent>,
    /// The addresses by their [`Recent::number`]: the last connection of the first
    /// one is the oldest.
    by_age: BTreeMap<u64, IpAddr>,
    next: u64,
}

struct Recent {
    /// When its connections were let in, in this order. Never empty, and no more
    /// than the limit.
    at: Vec<Instant>,
    /// Of the last of them.
    number: u64,
}

impl Window {
    /// Count a connection from `ip`, unless `limit` are counted already. 0 is no limit,
    /// and nothing is counted.
    fn admit(&mut self, ip: IpAddr, limit: usize) -> bool {
        if limit == 0 {
            return true;
        }
        let now = Instant::now();
        let is_past = |at: &Instant| now.duration_since(*at) >= WINDOW;
        while let Some(first) = self.by_age.first_entry() {
            let last = self.addresses.get(first.get()).and_then(|a| a.at.last());
            if last.is_some_and(|at| !is_past(at)) {
                break;
            }
            self.addresses.remove(&first.remove());
        }

        let ip = limit_key(ip);
        let number = self.next;
        let recent = self.addresses.entry(ip).or_insert_with(|| Recent {
            at: Vec::new(),
            number,
        });
        recent.at.retain(|at| !is_past(at));
        // Only with connections in it, so the entry is not a new one.
        if recent.at.len() >= limit {
            return false;
        }
        recent.at.push(now);
        self.by_age.remove(&recent.number);
        recent.number = number;
        self.by_age.insert(number, ip);
        self.next += 1;

        if self.addresses.len() > MAX_ADDRESSES {
            if let Some((_, oldest)) = self.by_age.pop_first() {
                self.addresses.remove(&oldest);
            }
        }
        true
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        assert_eq!(self.addresses.len(), self.by_age.len());
        self.addresses.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn ip(n: usize) -> IpAddr {
        Ipv4Addr::from_bits(0x0a00_0000 + n as u32).into()
    }

    #[test]
    fn the_limit_is_per_address_and_0_is_none() {
        let mut two = NewConnectionLimit::new(2);
        assert!(two.admits(ip(1)) && two.admits(ip(1)));
        assert!(!two.admits(ip(1)));
        assert!(two.admits(ip(2)), "another address");

        let mut none = NewConnectionLimit::new(0);
        assert!((0..100).all(|_| none.admits(ip(1))));
        assert_eq!(none.window.len(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_place_is_free_again_after_the_window() {
        let mut window = Window::default();
        assert!(window.admit(ip(1), 2));
        tokio::time::advance(WINDOW / 2).await;
        assert!(window.admit(ip(1), 2));
        assert!(!window.admit(ip(1), 2));
        tokio::time::advance(WINDOW / 2).await;
        assert!(window.admit(ip(1), 2), "the first one is past");
        assert!(!window.admit(ip(1), 2), "the second one is not");
    }

    #[tokio::test(start_paused = true)]
    async fn an_address_is_forgotten_after_the_window() {
        let mut window = Window::default();
        for n in 0..1000 {
            assert!(window.admit(ip(n), 5));
        }
        tokio::time::advance(WINDOW / 2).await;
        assert!(window.admit(ip(0), 5));
        assert_eq!(window.len(), 1000);
        tokio::time::advance(WINDOW / 2).await;
        assert!(window.admit(ip(1000), 5));
        assert_eq!(window.len(), 2, "the one that came back, and the new one");
    }

    #[tokio::test(start_paused = true)]
    async fn a_flood_of_addresses_within_the_window_is_bounded() {
        let mut window = Window::default();
        for n in 0..3 * MAX_ADDRESSES {
            assert!(window.admit(ip(n), 1), "a new address is let in");
            assert!(window.len() <= MAX_ADDRESSES);
        }
        assert!(!window.admit(ip(3 * MAX_ADDRESSES - 1), 1), "remembered");
        assert!(!window.admit(ip(2 * MAX_ADDRESSES), 1), "the oldest left");
        assert!(window.admit(ip(0), 1), "forgotten");
    }

    #[tokio::test(start_paused = true)]
    async fn an_ipv6_network_of_64_bits_is_one_address() {
        let mut window = Window::default();
        for host in 0..5 {
            assert!(window.admit(format!("2001:db8:1:2::{host}").parse().unwrap(), 5));
        }
        assert!(!window.admit("2001:db8:1:2:ffff::1".parse().unwrap(), 5));
        assert!(window.admit("2001:db8:1:3::1".parse().unwrap(), 5));
        assert_eq!(window.len(), 2);
    }
}
