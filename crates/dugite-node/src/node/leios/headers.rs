//! What headers that passed say of endorser blocks. A header that certifies names the endorser
//! block that its predecessor announces, so one that comes without its predecessor, after a
//! rollback or in a jump, needs this.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use dugite_primitives::hash::Hash32;
use dugite_primitives::leios::{EndorserBlockLimits, LeiosPoint};
use dugite_primitives::time::SlotNo;

use parking_lot::Mutex;

use super::{Announced, Election, ANNOUNCEMENTS_PER_ELECTION};

/// The endorser block that a header claims to be certified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Claim {
    pub(super) election: Election,
    pub(super) hash: Hash32,
    pub(super) size: u32,
    /// By the view that the header was judged by: an endorser block is certified in the epoch of
    /// its announcement only.
    pub(super) limits: Option<EndorserBlockLimits>,
}

impl Claim {
    pub(super) fn point(&self) -> LeiosPoint {
        LeiosPoint {
            slot: self.election.slot,
            hash: self.hash,
        }
    }
}

struct Said {
    by: Election,
    announces: Option<Arc<Announced>>,
    claims: Option<Claim>,
    /// How many peers have this header on the chain that they follow.
    held: usize,
}

/// cardano-node looks into the headers of the peer's own chain. Here those of all peers are kept
/// once each.
#[derive(Default)]
pub(super) struct Headers {
    said: HashMap<Hash32, Said>,
    /// The first ones of each election stay when no peer has them any more, as a jump can still
    /// name them. A pool can sign any number of headers for a slot that it has won, so only two do.
    first: HashMap<Election, Vec<Hash32>>,
}

impl Headers {
    fn add(
        &mut self,
        by: Election,
        header: Hash32,
        announces: Option<Arc<Announced>>,
        claims: Option<Claim>,
    ) {
        let said = self.said.entry(header).or_insert(Said {
            by,
            announces,
            claims: None,
            held: 0,
        });
        said.claims = said.claims.or(claims);
        said.held += 1;
        let first = self.first.entry(by).or_default();
        if first.len() < ANNOUNCEMENTS_PER_ELECTION && !first.contains(&header) {
            first.push(header);
        }
    }

    fn let_go(&mut self, header: &Hash32) {
        let Some(said) = self.said.get_mut(header) else {
            return;
        };
        said.held -= 1;
        let first = self.first.get(&said.by);
        if said.held == 0 && !first.is_some_and(|first| first.contains(header)) {
            self.said.remove(header);
        }
    }

    /// The outer `None`: this header is not known here.
    pub(super) fn announced_by(&self, header: &Hash32) -> Option<Option<Arc<Announced>>> {
        Some(self.said.get(header)?.announces.clone())
    }

    pub(super) fn claimed_by(&self, header: &Hash32) -> Option<Claim> {
        self.said.get(header)?.claims
    }

    /// No header from before `oldest` may be added after this.
    pub(super) fn prune(&mut self, oldest: SlotNo) {
        self.said.retain(|_, said| said.by.slot >= oldest);
        self.first.retain(|by, _| by.slot >= oldest);
    }
}

/// The headers that a peer has sent and not rolled back, from our last final block on. They stay
/// in [`Headers`] as long as this.
pub(super) struct Chain {
    headers: Arc<Mutex<Headers>>,
    of: VecDeque<(SlotNo, Hash32)>,
}

impl Chain {
    pub(super) fn new(headers: Arc<Mutex<Headers>>) -> Self {
        let of = VecDeque::new();
        Self { headers, of }
    }

    /// `header` has come, after `prev`. What was after that is rolled back. `oldest` is the slot of
    /// our last final block.
    pub(super) fn push(
        &mut self,
        (prev, oldest): (Hash32, SlotNo),
        by: Election,
        header: Hash32,
        announces: Option<Arc<Announced>>,
        claims: Option<Claim>,
    ) {
        let mut headers = self.headers.lock();
        while let Some((_, last)) = self.of.pop_back_if(|(_, last)| *last != prev) {
            headers.let_go(&last);
        }
        while let Some((_, old)) = self.of.pop_front_if(|(slot, _)| *slot < oldest) {
            headers.let_go(&old);
        }
        if by.slot >= oldest {
            headers.add(by, header, announces, claims);
            self.of.push_back((by.slot, header));
        }
    }
}

impl Drop for Chain {
    fn drop(&mut self) {
        let mut headers = self.headers.lock();
        self.of
            .iter()
            .for_each(|(_, header)| headers.let_go(header));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::hash::Hash28;

    fn hash(n: u8) -> Hash32 {
        Hash32::from_bytes([n; 32])
    }

    fn known(headers: &Arc<Mutex<Headers>>, of: &[u8]) -> Vec<u8> {
        let known = headers.lock();
        let of = of.iter().copied();
        of.filter(|n| known.announced_by(&hash(*n)).is_some())
            .collect()
    }

    /// One pool signs five headers for each slot.
    #[test]
    fn a_header_stays_while_a_peer_has_it_on_its_chain() {
        let headers = Arc::new(Mutex::new(Headers::default()));
        let push = |chain: &mut Chain, prev, slot, header, oldest| {
            let (slot, pool) = (SlotNo(slot), Hash28::ZERO);
            let (after, by) = ((hash(prev), SlotNo(oldest)), Election { slot, pool });
            chain.push(after, by, hash(header), None, None);
        };
        let mut chains = [(); 5].map(|()| Chain::new(Arc::clone(&headers)));
        for (n, chain) in (10..).zip(&mut chains) {
            push(chain, 0, 1, n, 0);
        }
        let [_, second, third, fourth, fifth] = &mut chains;
        let all = [10, 11, 12, 13, 14, 20, 21, 30];
        assert_eq!(known(&headers, &all), [10, 11, 12, 13, 14]);
        push(third, 12, 2, 20, 0);
        push(fourth, 12, 2, 20, 0);
        assert_eq!(known(&headers, &all), [10, 11, 12, 14, 20], "13 is off");
        push(third, 12, 2, 21, 0);
        push(third, 21, 3, 30, 0);
        push(fifth, 14, 1, 13, 0);
        assert_eq!(known(&headers, &all), all);
        // The last final block is at slot 2.
        headers.lock().prune(SlotNo(2));
        push(third, 30, 1, 10, 2);
        push(second, 11, 2, 22, 2);
        let all = [10, 11, 12, 13, 14, 20, 21, 22, 30];
        assert_eq!(known(&headers, &all), [20, 21, 22, 30]);
        drop(chains);
        assert_eq!(known(&headers, &all), [20, 21, 30], "the first two of each");
        headers.lock().prune(SlotNo(9));
        let headers = headers.lock();
        assert!(headers.said.is_empty() && headers.first.is_empty());
    }
}
