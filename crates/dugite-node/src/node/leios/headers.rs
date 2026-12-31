//! What headers that passed say of endorser blocks. A header that certifies names the endorser
//! block that its predecessor announces, so one that comes without its predecessor, after a
//! rollback or in a jump, needs this.

use std::collections::HashMap;
use std::sync::Arc;

use dugite_primitives::hash::Hash32;
use dugite_primitives::leios::{EndorserBlockLimits, LeiosPoint};
use dugite_primitives::time::SlotNo;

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

#[derive(Default)]
struct Said {
    announces: Option<Arc<Announced>>,
    claims: Option<Claim>,
}

#[derive(Default)]
pub(super) struct Headers {
    said: HashMap<Hash32, Said>,
    /// A pool can sign any number of headers for a slot that it has won. Only two are remembered.
    of: HashMap<Election, Vec<Hash32>>,
}

impl Headers {
    pub(super) fn add(
        &mut self,
        by: Election,
        header: Hash32,
        announces: Option<Arc<Announced>>,
        claims: Option<Claim>,
    ) {
        let headers = self.of.entry(by).or_default();
        if headers.len() < ANNOUNCEMENTS_PER_ELECTION && !headers.contains(&header) {
            headers.push(header);
            self.said.insert(header, Said { announces, claims });
        }
    }

    /// The outer `None`: this header is not known here.
    pub(super) fn announced_by(&self, header: &Hash32) -> Option<Option<Arc<Announced>>> {
        Some(self.said.get(header)?.announces.clone())
    }

    pub(super) fn claimed_by(&self, header: &Hash32) -> Option<Claim> {
        self.said.get(header)?.claims
    }

    pub(super) fn prune(&mut self, oldest: SlotNo) {
        let said = &mut self.said;
        self.of.retain(|by, headers| {
            let kept = by.slot >= oldest;
            if !kept {
                headers.iter().for_each(|header| drop(said.remove(header)));
            }
            kept
        });
    }
}
