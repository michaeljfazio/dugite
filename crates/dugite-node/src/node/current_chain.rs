//! Whether a peer's chain still meets the chain we have now: Haskell's
//! `intersectsWithCurrentChain` (ouroboros-consensus 5.5.0.0
//! `MiniProtocol/ChainSync/Client.hs` L944-993).
//!
//! The ChainSync client asks for each new header, and again while a header waits for
//! our chain (`checkTime`, `readLedgerStateHelper`), but only when our tip has changed
//! since it last asked. The peer's candidate then loses what is before our last k
//! blocks, so it does not grow with the chain. If the two chains part before those
//! blocks we could never switch to the peer's (`NoLongerIntersects`), and the client
//! looks for a new intersection.

use super::connection_lifecycle::{CandidateChainState, PendingHeader};
use super::plausible_candidate::meeting;
use super::sync::comes_after;
use crate::genesis_peer_state::{CandidateFragment, FragAnchor, PeerChainState};
use crate::gsm::{GenesisSyncState, GsmSnapshot};
use dugite_network::codec::Point;
use dugite_primitives::hash::Hash32;
use dugite_storage::SharedChainDb;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, RwLock};
use tracing::warn;

/// When the client looks for lost blocks: every second.
pub(super) fn lost_blocks_ticker() -> tokio::time::Interval {
    const EVERY: Duration = Duration::from_secs(1);
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + EVERY, EVERY);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker
}

/// What BlockFetch has to ask each peer for. A peer's entry is written by its own
/// ChainSync client only.
type Candidates = Arc<RwLock<HashMap<SocketAddr, CandidateChainState>>>;

pub(super) struct CurrentChainCheck {
    addr: SocketAddr,
    candidates: Candidates,
    /// The headers of the peer's candidate whose blocks were stored when we last
    /// looked, or too old for the store to take, by slot. The others are the peer's
    /// `pending_headers`.
    ///
    /// Haskell's candidate holds all of them, and each decision leaves out the blocks
    /// that are stored at that moment (`filterNotAlreadyFetched`, ouroboros-network
    /// 2.1.1.0 `BlockFetch/Decision.hs` L599-616). So a block that is lost is fetched
    /// again. Here its header goes back to the pending ones, see
    /// [`Self::look_for_lost_blocks`].
    stored: BTreeMap<(u64, [u8; 32]), PendingHeader>,
    chain_db: Arc<SharedChainDb>,
    peer: Arc<PeerChainState>,
    gsm: watch::Receiver<GsmSnapshot>,
    k: u64,
    /// Our tip when the two chains last met. The outer `None`: not asked yet.
    met_at: Option<Option<Hash32>>,
    /// See [`Self::intersection_is_gone`].
    gone: bool,
}

impl CurrentChainCheck {
    pub(super) fn new(
        addr: SocketAddr,
        candidates: Candidates,
        chain_db: Arc<SharedChainDb>,
        peer: Arc<PeerChainState>,
        gsm: watch::Receiver<GsmSnapshot>,
        k: u64,
    ) -> Self {
        Self {
            addr,
            candidates,
            stored: BTreeMap::new(),
            chain_db,
            peer,
            gsm,
            k,
            met_at: None,
            gone: false,
        }
    }

    /// The candidate starts at a new intersection.
    pub(super) fn start_again(&mut self) {
        self.met_at = None;
        self.gone = false;
        self.stored.clear();
    }

    /// Our immutable tip has passed the intersection before the peer sent anything.
    /// The two chains no longer meet, whatever our tip, until there is a new one.
    pub(super) fn intersection_is_gone(&mut self) {
        self.gone = true;
    }

    /// The candidate loses its headers after `point`.
    pub(super) fn roll_back(&mut self, point: &Point) {
        self.stored.retain(|_, header| !comes_after(header, point));
    }

    /// Keep the header of a block that is stored.
    pub(super) fn keep(&mut self, header: PendingHeader) {
        self.stored.insert((header.slot, header.hash), header);
    }

    /// Take the headers of the blocks `stored` out of `pending`, and keep them.
    pub(super) fn take_stored(
        &mut self,
        pending: &mut Vec<PendingHeader>,
        stored: &HashSet<[u8; 32]>,
    ) {
        for header in pending.extract_if(.., |h| stored.contains(&h.hash)) {
            self.keep(header);
        }
    }

    /// Have the blocks of the peer's chain fetched again that were stored and are gone.
    /// An ancestor of the candidate can be gone too. The peer did not announce that one
    /// in this session, so the next answer of [`Self::intersects`] is a fresh one.
    pub(super) async fn look_for_lost_blocks(&mut self) {
        self.met_at = None;
        let candidate = self.peer.fragment_snapshot();
        if let FragAnchor::Point(anchor, _) = candidate.anchor {
            self.stored.retain(|(slot, _), _| *slot > anchor);
        }
        let lost: Vec<_> = {
            let db = self.chain_db.read().await;
            // Our own chain is stored, and a block on it has its ancestors on it.
            let lost: Vec<_> = self
                .stored
                .iter()
                .rev()
                .take_while(|(key, _)| !db.is_on_chain(&Hash32::from_bytes(key.1)))
                // One that the store ignores for its age is not wanted any more.
                .filter(|(_, header)| !header.key().is_settled(&db))
                .map(|(key, _)| *key)
                .collect();
            // The store drops old forks. We could not switch to one any more.
            if !lost.is_empty() && !matches!(meeting(&candidate, &db, self.k), Ok(Some(_))) {
                return;
            }
            lost
        };
        let Some((_, first)) = lost.last() else {
            return;
        };
        {
            let mut candidates = self.candidates.write().await;
            let Some(candidate) = candidates.get_mut(&self.addr) else {
                return;
            };
            let pending = &mut candidate.pending_headers;
            pending.extend(lost.iter().filter_map(|key| self.stored.remove(key)));
            pending.sort_by_key(|h| h.slot);
        }
        warn!(
            peer_addr = %self.addr,
            blocks = lost.len(),
            first = %Hash32::from_bytes(*first),
            "ChainSync: blocks of the peer's chain are missing from our store; \
             they are to be fetched again",
        );
    }

    /// Whether the peer's candidate meets our current chain in its last k blocks or
    /// in the block before them.
    pub(super) async fn intersects(&mut self) -> bool {
        if self.gone {
            return false;
        }
        let db = self.chain_db.read().await;
        let tip = db.get_tip_info().map(|(slot, hash, _)| (slot.0, hash));
        let tip_hash = tip.map(|(_, hash)| hash);
        if self.met_at == Some(tip_hash) {
            return true;
        }
        let candidate = self.peer.fragment_snapshot();
        // Mostly the peer's chain goes on from our tip, and then the rest of our
        // chain need not be read.
        let ahead = tip.and_then(|(slot, hash)| candidate.position(slot, hash.as_bytes()));
        let (shared, depth) = match ahead {
            Some(i) => (i + 1, 0),
            None => match meeting(&candidate, &db, self.k) {
                Ok(Some(m)) => (m.shared, m.depth),
                // An ancestor that is not stored is older than our volatile blocks.
                Ok(None) | Err(_) => return false,
            },
        };
        self.trim(&candidate, shared, depth);
        self.met_at = Some(tip_hash);
        true
    }

    /// Anchor the candidate at the block before our last k (`splitAfterPoint
    /// theirFrag (anchor ourFrag')`), if it goes back further. `shared` headers of it
    /// are on our chain, `depth` blocks of ours come after those.
    ///
    /// Not while a Genesis node is `Syncing`: then the governor anchors the candidates at our
    /// immutable tip, which can be thousands of blocks further back, and would have to
    /// put that part back at every run. This only saves work. Where a trim is done, the
    /// governor puts it back from the same state of the ChainDB (`Governor::run`).
    fn trim(&self, candidate: &CandidateFragment, shared: usize, depth: usize) {
        let gsm = *self.gsm.borrow();
        if gsm.genesis_mode && gsm.state == GenesisSyncState::Syncing {
            return;
        }
        let last_k = usize::try_from(self.k).unwrap_or(usize::MAX);
        let kept = last_k.saturating_sub(depth);
        if let Some(anchor) = shared.checked_sub(kept + 1) {
            let anchor = candidate.entries[anchor];
            self.peer.reanchor_to(anchor.slot, &anchor.hash);
        }
    }

    /// Wait until our chain no longer meets the peer's. `changes` fires whenever our
    /// ledger has a new tip. Holds nothing across a wait, so it can be dropped. Our
    /// chain may need a block that is lost, so those are looked for too.
    pub(super) async fn no_longer_intersects(
        &mut self,
        mut changes: watch::Receiver<Option<dugite_primitives::time::SlotNo>>,
    ) {
        // Most headers do not wait: nothing is looked for before the first tick.
        let mut look = lost_blocks_ticker();
        loop {
            changes.borrow_and_update();
            if !self.intersects().await {
                return;
            }
            tokio::select! {
                changed = changes.changed() => {
                    if changed.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
                _ = look.tick() => self.look_for_lost_blocks().await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::genesis_peer_state::PeerStateRegistry;
    use dugite_storage::ChainDB;

    fn header(slot: u64, hash: u8, parent: u8) -> PendingHeader {
        PendingHeader {
            slot,
            hash: [hash; 32],
            header_cbor: Vec::new(),
            body_size: None,
            prev_hash: Some([parent; 32]),
            block_no: None,
            is_ebb: false,
        }
    }

    /// The headers of stored blocks go with those of the candidate, or a peer's would
    /// grow with the chain.
    #[tokio::test]
    async fn headers_from_before_the_candidate_are_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(SharedChainDb::new(ChainDB::open(dir.path()).unwrap()));
        let addr = "192.0.2.17:3001".parse().unwrap();
        let peer = PeerStateRegistry::new().register(addr, FragAnchor::Origin);
        let gsm = watch::channel(GsmSnapshot {
            state: GenesisSyncState::CaughtUp,
            loe_slot: None,
            genesis_mode: true,
        });
        let mut check =
            CurrentChainCheck::new(addr, Candidates::default(), db, peer.clone(), gsm.1, 40);
        for n in 1..=5 {
            check.keep(header(n.into(), n, n - 1));
        }
        peer.set_anchor(FragAnchor::Point(3, [3; 32]));
        check.look_for_lost_blocks().await;
        let kept: Vec<_> = check.stored.keys().map(|(slot, _)| *slot).collect();
        assert_eq!(kept, [4, 5]);
    }

    /// A Byron epoch boundary block and the block after it have one slot.
    #[test]
    fn a_rollback_to_a_boundary_block_drops_the_block_in_its_slot() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(SharedChainDb::new(ChainDB::open(dir.path()).unwrap()));
        let gsm = watch::channel(GsmSnapshot {
            state: GenesisSyncState::CaughtUp,
            loe_slot: None,
            genesis_mode: true,
        });
        // Whichever hash is the lower one.
        for (boundary, main) in [(2, 3), (3, 2)] {
            let addr = "192.0.2.17:3001".parse().unwrap();
            let peer = PeerStateRegistry::new().register(addr, FragAnchor::Origin);
            let mut check = CurrentChainCheck::new(
                addr,
                Candidates::default(),
                db.clone(),
                peer,
                gsm.1.clone(),
                40,
            );
            check.keep(header(19, 1, 0));
            check.keep(header(20, boundary, 1));
            check.keep(header(20, main, boundary));
            check.keep(header(21, 4, main));
            for (to, left) in [(main, 3), (boundary, 2)] {
                check.roll_back(&Point::Specific(20, [to; 32]));
                assert_eq!(check.stored.len(), left);
                assert!(check.stored.contains_key(&(20, [boundary; 32])));
            }
            check.roll_back(&Point::Origin);
            assert!(check.stored.is_empty());
        }
    }
}
