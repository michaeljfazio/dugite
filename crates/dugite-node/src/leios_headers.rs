//! What the headers of a peer's chain say of endorser blocks. A header that certifies names the
//! endorser block that its predecessor announces, so one that comes after a rollback, or in a
//! jump of Genesis, needs the headers before it.

use std::sync::Arc;

use dugite_primitives::block::BlockHeader;
use dugite_primitives::hash::{blake2b_224, Hash28, Hash32};
use dugite_primitives::leios::{EndorserBlockLimits, LeiosPoint};
use dugite_primitives::time::SlotNo;

use crate::genesis_peer_state::CandidateFragment;

/// `ElectionId`: a slot and the pool that leads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Election {
    pub slot: SlotNo,
    pub pool: Hash28,
}

/// The endorser block that a header announces.
#[derive(Debug, PartialEq, Eq)]
pub struct Announced {
    /// The hash of the header that announces it.
    pub header: Hash32,
    pub election: Election,
    pub hash: Hash32,
    pub size: u32,
}

impl Announced {
    pub fn by(header: &BlockHeader) -> Option<Self> {
        let announcement = header.leios.as_deref()?.eb_announcement?;
        Some(Self {
            header: header.header_hash,
            election: Election {
                slot: header.slot,
                pool: blake2b_224(&header.issuer_vkey),
            },
            hash: announcement.hash,
            size: announcement.size,
        })
    }

    pub fn point(&self) -> LeiosPoint {
        LeiosPoint {
            slot: self.election.slot,
            hash: self.hash,
        }
    }
}

/// The endorser block that a header claims to be certified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub of: Arc<Announced>,
    /// By the view that the header was judged by: an endorser block is certified in the epoch of
    /// its announcement only.
    pub limits: Option<EndorserBlockLimits>,
}

#[derive(Debug, Clone)]
struct Said {
    slot: SlotNo,
    header: Hash32,
    announces: Option<Arc<Announced>>,
    claims: Option<Arc<Claim>>,
}

/// The headers since the hard fork of the chain that a peer has, and that are not final for us.
/// A jump carries those of the peer that it follows (`jTheirHeaderStateHistory`,
/// ouroboros-consensus 12.0.1 `MiniProtocol/ChainSync/Client/Jumping.hs`). A copy costs nothing.
#[derive(Debug, Clone, Default)]
pub struct Headers(Arc<imbl::Vector<Said>>);

impl Headers {
    /// `header` has come, after `prev`. What was after that is rolled back. `oldest` is the slot
    /// of our last final block.
    pub fn push(
        &mut self,
        (prev, oldest): (Hash32, SlotNo),
        (slot, header): (SlotNo, Hash32),
        announces: Option<Arc<Announced>>,
        claims: Option<Claim>,
    ) {
        let said = Arc::make_mut(&mut self.0);
        while said.last().is_some_and(|last| last.header != prev) {
            said.pop_back();
        }
        while said.front().is_some_and(|first| first.slot < oldest) {
            said.pop_front();
        }
        said.push_back(Said {
            slot,
            header,
            announces,
            claims: claims.map(Arc::new),
        });
    }

    /// The outer `None`: this header is not known here.
    pub fn announced_by(&self, header: &Hash32) -> Option<Option<Arc<Announced>>> {
        let said = self.0.iter().rev().find(|said| said.header == *header)?;
        Some(said.announces.clone())
    }

    /// What the headers of `fragment` claim.
    pub fn claims_of<'a>(
        &'a self,
        fragment: &'a CandidateFragment,
    ) -> impl Iterator<Item = &'a Claim> {
        self.0.iter().filter_map(|said| {
            let claim = said.claims.as_deref()?;
            let at = |entry: &crate::genesis_peer_state::FragEntry| entry.slot;
            let place = fragment.entries.binary_search_by_key(&said.slot.0, at);
            let entry = fragment.entries.get(place.ok()?)?;
            (entry.hash == *said.header.as_bytes()).then_some(claim)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::genesis_peer_state::{FragAnchor, FragEntry};

    fn hash(n: u8) -> Hash32 {
        Hash32::from_bytes([n; 32])
    }

    /// Each header has the slot and the hash `n`, and claims an endorser block of the size `n`.
    fn push(headers: &mut Headers, prev: u8, n: u8, oldest: u64) {
        let (slot, pool) = (SlotNo(0), Hash28::ZERO);
        let of = Announced {
            header: hash(0),
            election: Election { slot, pool },
            hash: hash(0),
            size: n.into(),
        };
        let claim = Claim {
            of: Arc::new(of),
            limits: None,
        };
        headers.push(
            (hash(prev), SlotNo(oldest)),
            (SlotNo(n.into()), hash(n)),
            None,
            Some(claim),
        );
    }

    fn claims(headers: &Headers, fragment: &[(u8, u8)]) -> Vec<u32> {
        let mut jump = CandidateFragment::new(FragAnchor::Origin);
        jump.entries = fragment
            .iter()
            .map(|(slot, n)| FragEntry {
                slot: (*slot).into(),
                hash: [*n; 32],
                block_no: 1,
            })
            .collect();
        headers
            .claims_of(&jump)
            .map(|claim| claim.of.size)
            .collect()
    }

    #[test]
    fn the_headers_are_those_of_the_chain() {
        let mut headers = Headers::default();
        for (prev, n) in [(0, 1), (1, 2), (2, 3), (3, 4)] {
            push(&mut headers, prev, n, 0);
        }
        let all = [(1, 1), (2, 2), (3, 3), (4, 4), (5, 5)];
        assert_eq!(claims(&headers, &all), [1, 2, 3, 4]);
        assert_eq!(
            claims(&headers, &[(2, 2), (3, 9)]),
            [2],
            "another at slot 3"
        );
        let copy = headers.clone();
        push(&mut headers, 2, 5, 0);
        assert_eq!(claims(&headers, &all), [1, 2, 5]);
        assert_eq!(headers.announced_by(&hash(4)), None);
        assert_eq!(headers.announced_by(&hash(2)), Some(None));
        assert_eq!(claims(&copy, &all), [1, 2, 3, 4], "what a jump took");
        push(&mut headers, 5, 6, 5);
        assert_eq!(headers.0.len(), 2, "what is final goes");
        push(&mut headers, 9, 7, 5);
        assert_eq!(headers.0.len(), 1, "it leaves the chain before that");
    }
}
