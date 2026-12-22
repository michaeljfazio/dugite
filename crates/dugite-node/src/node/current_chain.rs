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

use super::plausible_candidate::meeting;
use crate::genesis_peer_state::{CandidateFragment, PeerChainState};
use crate::gsm::{GenesisSyncState, GsmSnapshot};
use dugite_primitives::hash::Hash32;
use dugite_storage::ChainDB;
use std::sync::Arc;
use tokio::sync::{watch, RwLock};

pub(super) struct CurrentChainCheck {
    chain_db: Arc<RwLock<ChainDB>>,
    peer: Arc<PeerChainState>,
    gsm: watch::Receiver<GsmSnapshot>,
    k: u64,
    /// Our tip when the two chains last met. The outer `None`: not asked yet.
    met_at: Option<Option<Hash32>>,
}

impl CurrentChainCheck {
    pub(super) fn new(
        chain_db: Arc<RwLock<ChainDB>>,
        peer: Arc<PeerChainState>,
        gsm: watch::Receiver<GsmSnapshot>,
        k: u64,
    ) -> Self {
        Self {
            chain_db,
            peer,
            gsm,
            k,
            met_at: None,
        }
    }

    /// The candidate starts at a new intersection.
    pub(super) fn start_again(&mut self) {
        self.met_at = None;
    }

    /// Whether the peer's candidate meets our current chain in its last k blocks or
    /// in the block before them.
    pub(super) async fn intersects(&mut self) -> bool {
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
    /// Not while the node is `Syncing`: the density rule reads our immutable tip
    /// first and the candidates later (`Governor::run`, `evaluate_gdd`). Anchored at
    /// a newer immutable tip in between, a candidate would look empty to it, and an
    /// honest peer could lose the comparison. In that state the governor itself
    /// anchors the candidates at the immutable tip that it has read.
    fn trim(&self, candidate: &CandidateFragment, shared: usize, depth: usize) {
        if self.gsm.borrow().state == GenesisSyncState::Syncing {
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
    /// ledger has a new tip. Holds nothing across a wait, so it can be dropped.
    pub(super) async fn no_longer_intersects(&mut self, mut changes: watch::Receiver<u64>) {
        loop {
            changes.borrow_and_update();
            if !self.intersects().await {
                return;
            }
            if changes.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }
}
