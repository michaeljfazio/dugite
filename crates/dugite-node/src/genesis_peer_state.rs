//! Lossless per-peer ChainSync state for Ouroboros Genesis.
//!
//! The Rust analogue of Haskell's per-peer
//! `StrictTVar m (ChainSyncState blk)` (ouroboros-consensus
//! `MiniProtocol/ChainSync/Client/State.hs`):
//!
//! ```haskell
//! data ChainSyncState blk = ChainSyncState
//!   { csCandidate  :: !(AnchoredFragment (HeaderWithTime blk))
//!   , csIdling     :: !Bool
//!   , csLatestSlot :: !(StrictMaybe (WithOrigin SlotNo))
//!   }
//! ```
//!
//! The GSM's CaughtUp predicate, the GDD's density bounds, and the LoE
//! fragment (`sharedCandidatePrefix`) all read this state. In Haskell those
//! reads are STM — lossless by construction. dugite previously transported
//! the equivalent facts over a lossy `try_send` channel (audit findings
//! gdd-10 / gsm-13 / lop-historicity-04); this module replaces that with
//! shared state written *synchronously* by `chainsync_client_task` at the
//! protocol-message sites, so the governor always reads current truth.
//! `GsmEvent`s remain as wakeup hints only.
//!
//! # Fragment maintenance contract (writer = the peer's ChainSync task)
//!
//! - `set_anchor` once the intersection is negotiated (fragment anchored at
//!   the intersection point, Haskell: candidate anchored at `intersection`).
//! - `append_header` per validated `MsgRollForward` header. `csLatestSlot`
//!   is updated **before** the fragment is extended and even when the header
//!   is *not* appended (Haskell updates `csLatestSlot` ahead of the fragment
//!   so the GDD can see headers past the forecast horizon).
//! - `rollback_to` per `MsgRollBackward` (truncate; Haskell rolls the
//!   candidate fragment back).
//! - `set_idling(true)` on `MsgAwaitReply`; `set_idling(false)` on BOTH
//!   `MsgRollForward` AND `MsgRollBackward` (Haskell calls `idlingStop` in
//!   both receive arms — audit finding lop-historicity-03).
//!
//! While `Syncing` the governor side (GSM actor) prunes fragments behind the
//! advancing immutable tip via `reanchor_to_immutable_tip`; in the other states the
//! ChainSync client drops what is before our last k blocks
//! (`node/current_chain.rs`).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::connection_number::ConnectionNumber;

/// `WithOrigin SlotNo` — a slot that may be the pre-genesis origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[allow(dead_code)] // governor-side readers land with the LoE/GDD rewrite (T2/T3)
pub enum WithOrigin {
    /// Chain origin (before any block).
    Origin,
    /// A real slot.
    At(u64),
}

/// One header on a candidate fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FragEntry {
    pub slot: u64,
    pub hash: [u8; 32],
    pub block_no: u64,
}

/// The anchor of a candidate fragment — the point *before* its first entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FragAnchor {
    /// Anchored at the chain origin.
    Origin,
    /// Anchored at a specific point (slot, hash).
    Point(u64, [u8; 32]),
}

#[allow(dead_code)] // governor-side readers land with the LoE/GDD rewrite (T2/T3)
impl FragAnchor {
    /// Anchor slot as `WithOrigin`.
    pub fn slot(&self) -> WithOrigin {
        match self {
            FragAnchor::Origin => WithOrigin::Origin,
            FragAnchor::Point(slot, _) => WithOrigin::At(*slot),
        }
    }
}

/// An anchored candidate fragment (Haskell `AnchoredFragment`).
///
/// `entries` are hash-linked from `anchor`, each in a later slot than the one before
/// it, except that a Byron main block may share the slot of the EBB before it.
/// Uses `imbl::Vector` so snapshots taken by the governor are O(1).
#[derive(Debug, Clone)]
pub struct CandidateFragment {
    pub anchor: FragAnchor,
    pub entries: imbl::Vector<FragEntry>,
}

/// First index whose entry slot is >= `slot` (entries are slot-ascending).
fn lower_bound(entries: &imbl::Vector<FragEntry>, slot: u64) -> usize {
    let (mut lo, mut hi) = (0usize, entries.len());
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if entries[mid].slot < slot {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

#[allow(dead_code)] // governor-side readers land with the LoE/GDD rewrite (T2/T3)
impl CandidateFragment {
    /// Empty fragment at the given anchor.
    pub fn new(anchor: FragAnchor) -> Self {
        CandidateFragment {
            anchor,
            entries: imbl::Vector::new(),
        }
    }

    /// The head (tip) point of the fragment: last entry, or the anchor.
    pub fn head(&self) -> FragAnchor {
        match self.entries.last() {
            Some(e) => FragAnchor::Point(e.slot, e.hash),
            None => self.anchor,
        }
    }

    /// Head slot as `WithOrigin` (Haskell `AF.headSlot`).
    pub fn head_slot(&self) -> WithOrigin {
        self.head().slot()
    }

    /// Number of headers on the fragment (Haskell `AF.length`).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when the fragment carries no headers.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether `point` is the anchor or one of the entries.
    pub fn contains_point(&self, slot: u64, hash: &[u8; 32]) -> bool {
        if let FragAnchor::Point(a_slot, a_hash) = self.anchor {
            if a_slot == slot && a_hash == *hash {
                return true;
            }
        }
        self.position(slot, hash).is_some()
    }

    /// The index of the entry `(slot, hash)`.
    pub fn position(&self, slot: u64, hash: &[u8; 32]) -> Option<usize> {
        // Entries are slot-sorted: binary search the first entry at `slot`.
        // Same-slot entries cannot occur post-Byron (and Byron EBB/main pairs
        // share a slot only at era boundaries) — scan the narrow window.
        (lower_bound(&self.entries, slot)..self.entries.len())
            .take_while(|i| self.entries[*i].slot == slot)
            .find(|i| self.entries[*i].hash == *hash)
    }

    /// Truncate the fragment so its head becomes `(slot, hash)`.
    ///
    /// Returns `false` when the point is neither the anchor nor on the
    /// fragment (protocol violation — the caller disconnects the peer).
    /// Rolling back to the anchor empties the fragment.
    pub fn rollback_to(&mut self, slot: u64, hash: &[u8; 32]) -> bool {
        if let FragAnchor::Point(a_slot, a_hash) = self.anchor {
            if a_slot == slot && a_hash == *hash {
                self.entries.clear();
                return true;
            }
        }
        if matches!(self.anchor, FragAnchor::Origin) && slot == 0 {
            // Rollback to origin point (slot 0 sentinel with zero hash is the
            // wire encoding of Origin handled by the caller; an explicit
            // origin rollback empties the fragment).
            if hash == &[0u8; 32] {
                self.entries.clear();
                return true;
            }
        }
        let idx = lower_bound(&self.entries, slot);
        for i in idx..self.entries.len() {
            let e = self.entries[i];
            if e.slot != slot {
                break;
            }
            if e.hash == *hash {
                self.entries.truncate(i + 1);
                return true;
            }
        }
        false
    }
}

/// Shared per-peer ChainSync state (Haskell `ChainSyncState` in a TVar).
#[derive(Debug)]
pub struct PeerChainState {
    /// The candidate fragment (`csCandidate`).
    fragment: Mutex<CandidateFragment>,
    /// `csIdling` — peer sent `MsgAwaitReply` and nothing since.
    idling: AtomicBool,
    /// `csLatestSlot` — most recent slot the peer has told us about,
    /// `None` until the peer first speaks (Haskell `SNothing`; GDD Gate 0
    /// excludes such peers entirely).
    latest_slot: Mutex<Option<WithOrigin>>,
    /// The connection whose client keeps this state.
    connection: ConnectionNumber,
}

#[allow(dead_code)] // governor-side readers land with the LoE/GDD rewrite (T2/T3)
impl PeerChainState {
    #[cfg(test)]
    fn new(anchor: FragAnchor) -> Self {
        Self::on(ConnectionNumber::NONE, anchor)
    }

    fn on(connection: ConnectionNumber, anchor: FragAnchor) -> Self {
        PeerChainState {
            connection,
            fragment: Mutex::new(CandidateFragment::new(anchor)),
            idling: AtomicBool::new(false),
            latest_slot: Mutex::new(None),
        }
    }

    /// The connection whose client keeps this state.
    pub fn connection(&self) -> ConnectionNumber {
        self.connection
    }

    /// Start the fragment at an intersection, or at a rollback point before it. Its
    /// slot is the latest one then (`ChainSync/Client.hs` L1156), whatever headers came
    /// before: the governor must not see the slot of a header that is gone next to an
    /// empty fragment ([`Self::for_the_governor`]).
    pub fn set_anchor(&self, anchor: FragAnchor) {
        self.replace_fragment(CandidateFragment::new(anchor));
    }

    /// The fragment, whether the peer is idle, and its latest slot, as one state
    /// (`ChainSyncState`). The flag is read first: every header that came before a
    /// `MsgAwaitReply` is in the fragment then.
    pub fn for_the_governor(&self) -> (CandidateFragment, bool, Option<WithOrigin>) {
        let idling = self.is_idling();
        let latest_slot = self.latest_slot.lock().expect("latest_slot lock");
        let fragment = self.fragment_snapshot();
        (fragment, idling, *latest_slot)
    }

    /// `idlingStop`: the peer sent a header or a rollback (`Client.hs` L1455 and
    /// L1464), before anything else is done with it.
    pub fn on_message_received(&self) {
        self.idling.store(false, Ordering::Release);
    }

    /// A header has arrived (`idlingStop`, `setLatestSlot`, `ChainSync/Client.hs` L1455,
    /// L1503). It joins the fragment only once it has passed its checks
    /// ([`Self::on_roll_forward`]), which can take until our ledger has caught up; the
    /// density rule must know meanwhile how far the peer has gone.
    pub fn on_header_arrival(&self, slot: u64) {
        *self.latest_slot.lock().expect("latest_slot lock") = Some(WithOrigin::At(slot));
        self.idling.store(false, Ordering::Release);
    }

    /// Record a validated RollForward header.
    ///
    /// Updates `csLatestSlot` FIRST (unconditionally), clears idling, then
    /// appends to the fragment when it extends the head (hash-linked check is
    /// the caller's job; out-of-order duplicates are ignored idempotently).
    pub fn on_roll_forward(&self, entry: FragEntry) {
        *self.latest_slot.lock().expect("latest_slot lock") = Some(WithOrigin::At(entry.slot));
        self.idling.store(false, Ordering::Release);
        let mut frag = self.fragment.lock().expect("peer fragment lock");
        // Idempotency: ignore a header we already hold at the head.
        if let Some(last) = frag.entries.last() {
            if last.hash == entry.hash {
                return;
            }
            // Not `<=`: a Byron main block has the slot of the EBB before it. An entry
            // does not say whether it is an EBB, and need not: the ChainSync client,
            // which knows, has refused every other header in the slot of its parent
            // (`PeerHeaderChain::roll_forward`).
            if entry.slot < last.slot {
                // Stale / out-of-order header (the wire task delivers
                // in-order per peer; this only happens after an unprocessed
                // rollback). Drop — the rollback handler resyncs the
                // fragment.
                return;
            }
        }
        frag.entries.push_back(entry);
    }

    /// Record `MsgRollBackward` to `(slot, hash)`.
    ///
    /// Clears idling (Haskell `idlingStop` runs in the rollback arm too) and
    /// truncates the fragment. Also records the rollback target slot as
    /// `csLatestSlot` (the peer "spoke", and its latest claim is the
    /// rollback point — Haskell sets `csLatestSlot` on rollbacks via
    /// `chainSyncStateFor`).
    ///
    /// Returns `false` when the point is not on the fragment/anchor.
    pub fn on_roll_backward(&self, slot: u64, hash: &[u8; 32]) -> bool {
        *self.latest_slot.lock().expect("latest_slot lock") = Some(WithOrigin::At(slot));
        self.idling.store(false, Ordering::Release);
        self.fragment
            .lock()
            .expect("peer fragment lock")
            .rollback_to(slot, hash)
    }

    /// Record `MsgAwaitReply` (`idlingStart`).
    pub fn on_await_reply(&self) {
        self.idling.store(true, Ordering::Release);
    }

    /// Current idling flag.
    pub fn is_idling(&self) -> bool {
        self.idling.load(Ordering::Acquire)
    }

    /// Current `csLatestSlot`.
    pub fn latest_slot(&self) -> Option<WithOrigin> {
        *self.latest_slot.lock().expect("latest_slot lock")
    }

    /// O(1) snapshot of the candidate fragment (imbl clone).
    pub fn fragment_snapshot(&self) -> CandidateFragment {
        self.fragment.lock().expect("peer fragment lock").clone()
    }

    /// Replace the candidate fragment wholesale and update `csLatestSlot`
    /// (Haskell `updateChainSyncState`: a jumper that accepts a jump takes
    /// the dynamo's fragment so the GDD sees it).
    pub fn replace_fragment(&self, fragment: CandidateFragment) {
        let mut latest_slot = self.latest_slot.lock().expect("latest_slot lock");
        *latest_slot = Some(fragment.head_slot());
        *self.fragment.lock().expect("peer fragment lock") = fragment;
    }

    /// Drop fragment entries at or below the immutable tip and re-anchor.
    ///
    /// Mirrors how Haskell candidate fragments are always compared after
    /// `splitAfterPoint frag immutableTip` (`sharedCandidatePrefix`):
    /// - immutable tip on the fragment → drop everything up to and including
    ///   it; anchor becomes the immutable tip; returns `true`.
    /// - immutable tip IS the anchor → no-op; returns `true`.
    /// - fragment does not reach the immutable tip (e.g. its anchor is newer,
    ///   the CSJ-jumper case, or it's on a stale fork below the tip) →
    ///   returns `false`; the caller treats the candidate as empty-at-tip
    ///   for LoE purposes but keeps the state for GDD signals.
    pub fn reanchor_to_immutable_tip(&self, imm_slot: u64, imm_hash: &[u8; 32]) -> bool {
        self.reanchor_to(imm_slot, imm_hash)
    }

    /// Drop the fragment's entries up to the point, which becomes its anchor.
    /// `false`, with nothing changed, when the point is not on the fragment.
    pub fn reanchor_to(&self, slot: u64, hash: &[u8; 32]) -> bool {
        let mut frag = self.fragment.lock().expect("peer fragment lock");
        if let FragAnchor::Point(a_slot, a_hash) = frag.anchor {
            if a_slot == slot && a_hash == *hash {
                return true;
            }
        }
        let Some(i) = frag.position(slot, hash) else {
            return false;
        };
        let kept = frag.entries.skip(i + 1);
        frag.entries = kept;
        frag.anchor = FragAnchor::Point(slot, *hash);
        true
    }
}

/// The state of a peer in the registry for as long as its ChainSync client runs.
///
/// A client whose connection has died ends a little after the connection is removed,
/// and the peer's next client may have started by then. So only the client's own
/// state is removed.
pub struct Registration {
    registry: Arc<PeerStateRegistry>,
    addr: SocketAddr,
    pub state: Arc<PeerChainState>,
}

impl Registration {
    /// With no intersection yet.
    pub fn new(
        registry: &Arc<PeerStateRegistry>,
        addr: SocketAddr,
        connection: ConnectionNumber,
    ) -> Self {
        Self {
            registry: registry.clone(),
            addr,
            state: registry.register_on(connection, addr, FragAnchor::Origin),
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // Dropped as a client unwinds: a second panic would abort the process
        // before the node can stop in order (see `is_poisoned`).
        if let Ok(mut peers) = self.registry.peers.write() {
            remove_state(&mut peers, &self.addr, &self.state);
        }
    }
}

type States = HashMap<SocketAddr, Arc<PeerChainState>>;

/// Remove `state`, but not one that the peer's next client has put in its place.
fn remove_state(peers: &mut States, addr: &SocketAddr, state: &Arc<PeerChainState>) {
    if peers.get(addr).is_some_and(|now| Arc::ptr_eq(now, state)) {
        peers.remove(addr);
    }
}

/// Registry of all connected peers' ChainSync states (Haskell
/// `ChainSyncClientHandleCollection`'s map half).
#[derive(Debug, Default)]
pub struct PeerStateRegistry {
    peers: RwLock<States>,
}

#[allow(dead_code)] // governor-side readers land with the LoE/GDD rewrite (T2/T3)
impl PeerStateRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Register a peer without a connection, as tests do.
    pub fn register(&self, addr: SocketAddr, anchor: FragAnchor) -> Arc<PeerChainState> {
        self.register_on(ConnectionNumber::NONE, addr, anchor)
    }

    /// Register a peer at its negotiated intersection. Replaces any previous
    /// state for the address (reconnect).
    pub fn register_on(
        &self,
        connection: ConnectionNumber,
        addr: SocketAddr,
        anchor: FragAnchor,
    ) -> Arc<PeerChainState> {
        let state = Arc::new(PeerChainState::on(connection, anchor));
        self.peers
            .write()
            .expect("registry lock")
            .insert(addr, state.clone());
        state
    }

    /// Remove a disconnected peer.
    pub fn deregister(&self, addr: &SocketAddr) {
        self.peers.write().expect("registry lock").remove(addr);
    }

    /// Remove this state of a peer, unless the peer has connected again and has
    /// another one.
    pub fn deregister_state(&self, addr: &SocketAddr, state: &Arc<PeerChainState>) {
        remove_state(&mut self.peers.write().expect("registry lock"), addr, state);
    }

    /// Whether a client panicked while it changed the state all clients share.
    /// Every use of it panics from then on, so the node has to stop.
    pub fn is_poisoned(&self) -> bool {
        self.peers.is_poisoned()
    }

    /// A client panics while it changes the shared state. It drops its
    /// registration as it unwinds.
    #[cfg(test)]
    pub(crate) fn poison_for_test(self: &Arc<Self>) {
        let client =
            Registration::new(self, "127.0.0.1:1".parse().unwrap(), ConnectionNumber::NONE);
        let ended = std::thread::spawn(move || {
            let client = client;
            let _peers = client.registry.peers.write();
            panic!("test: a client");
        });
        assert!(ended.join().is_err());
    }

    /// Look up a peer's state.
    pub fn get(&self, addr: &SocketAddr) -> Option<Arc<PeerChainState>> {
        self.peers.read().expect("registry lock").get(addr).cloned()
    }

    /// All peers (states are Arcs — cheap).
    pub fn all(&self) -> Vec<(SocketAddr, Arc<PeerChainState>)> {
        self.peers
            .read()
            .expect("registry lock")
            .iter()
            .map(|(a, s)| (*a, s.clone()))
            .collect()
    }

    /// Number of registered peers.
    pub fn len(&self) -> usize {
        self.peers.read().expect("registry lock").len()
    }

    /// True when no peers are registered.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(b: u8) -> [u8; 32] {
        [b; 32]
    }

    fn e(slot: u64, b: u8) -> FragEntry {
        FragEntry {
            slot,
            hash: h(b),
            block_no: slot, // tests: block_no tracks slot
        }
    }

    fn addr(n: u8) -> SocketAddr {
        format!("10.0.0.{n}:3001").parse().unwrap()
    }

    #[test]
    fn fragment_append_and_head() {
        let st = PeerChainState::new(FragAnchor::Point(100, h(0xaa)));
        assert_eq!(st.latest_slot(), None, "csLatestSlot starts SNothing");
        st.on_roll_forward(e(101, 1));
        st.on_roll_forward(e(105, 2));
        let frag = st.fragment_snapshot();
        assert_eq!(frag.len(), 2);
        assert_eq!(frag.head(), FragAnchor::Point(105, h(2)));
        assert_eq!(st.latest_slot(), Some(WithOrigin::At(105)));
    }

    #[test]
    fn latest_slot_updates_even_when_header_not_appended() {
        // Haskell updates csLatestSlot BEFORE extending the fragment, and it
        // advances even for headers the fragment logic drops.
        let st = PeerChainState::new(FragAnchor::Point(100, h(0xaa)));
        st.on_roll_forward(e(105, 1));
        // A stale header (an earlier slot) is not appended…
        st.on_roll_forward(e(104, 9));
        let frag = st.fragment_snapshot();
        assert_eq!(frag.len(), 1);
        // …but csLatestSlot still reflects the peer's latest claim.
        assert_eq!(st.latest_slot(), Some(WithOrigin::At(104)));
    }

    /// Only the Byron main block after an EBB has the slot of the header before it.
    #[test]
    fn a_main_block_in_the_slot_of_its_ebb_is_kept() {
        let at = |slot, b, block_no| FragEntry {
            slot,
            hash: h(b),
            block_no,
        };
        let (last_main, ebb) = (at(119, 1, 11), at(120, 2, 11));
        for (before, header, taken) in [
            // The main block, whether or not the block before the EBB is known.
            (vec![last_main, ebb], at(120, 3, 12), true),
            (vec![ebb], at(120, 3, 12), true),
            (vec![last_main, ebb], at(121, 3, 12), true),
            // After an epoch without a main block: an EBB on an EBB.
            (vec![at(100, 1, 11), at(120, 2, 12)], at(120, 3, 13), true),
            // Earlier than the EBB.
            (vec![last_main, ebb], at(119, 3, 12), false),
        ] {
            let case = format!("{header:?} after {before:?}");
            let st = PeerChainState::new(FragAnchor::Point(100, h(0xaa)));
            for e in &before {
                st.on_roll_forward(*e);
            }
            assert_eq!(st.fragment_snapshot().len(), before.len(), "{case}");
            st.on_roll_forward(header);
            let len = before.len() + usize::from(taken);
            assert_eq!(st.fragment_snapshot().len(), len, "{case}");
        }
        // Back to the EBB, and to another main block in its slot.
        let st = PeerChainState::new(FragAnchor::Point(100, h(0xaa)));
        for e in [last_main, ebb, at(120, 3, 12)] {
            st.on_roll_forward(e);
        }
        assert!(st.on_roll_backward(120, &h(2)));
        st.on_roll_forward(at(120, 4, 12));
        assert_eq!(st.fragment_snapshot().head(), FragAnchor::Point(120, h(4)));
        assert_eq!(st.fragment_snapshot().len(), 3);
    }

    #[test]
    fn duplicate_head_header_is_idempotent() {
        let st = PeerChainState::new(FragAnchor::Point(100, h(0xaa)));
        st.on_roll_forward(e(101, 1));
        st.on_roll_forward(e(101, 1));
        assert_eq!(st.fragment_snapshot().len(), 1, "no double-count (gsm-06)");
    }

    #[test]
    fn rollback_truncates_fragment() {
        let st = PeerChainState::new(FragAnchor::Point(100, h(0xaa)));
        st.on_roll_forward(e(101, 1));
        st.on_roll_forward(e(102, 2));
        st.on_roll_forward(e(103, 3));
        assert!(st.on_roll_backward(101, &h(1)));
        let frag = st.fragment_snapshot();
        assert_eq!(frag.len(), 1);
        assert_eq!(frag.head(), FragAnchor::Point(101, h(1)));
        // Rollback to the anchor empties the fragment.
        assert!(st.on_roll_backward(100, &h(0xaa)));
        assert!(st.fragment_snapshot().is_empty());
    }

    #[test]
    fn rollback_to_unknown_point_fails() {
        let st = PeerChainState::new(FragAnchor::Point(100, h(0xaa)));
        st.on_roll_forward(e(101, 1));
        assert!(!st.on_roll_backward(101, &h(0x77)), "wrong hash at slot");
        assert!(!st.on_roll_backward(50, &h(0x77)), "below anchor");
    }

    #[test]
    fn idling_set_on_await_cleared_on_both_roll_directions() {
        // lop-historicity-03: Haskell calls idlingStop in recvMsgRollForward
        // AND recvMsgRollBackward.
        let st = PeerChainState::new(FragAnchor::Point(100, h(0xaa)));
        st.on_await_reply();
        assert!(st.is_idling());
        st.on_roll_forward(e(101, 1));
        assert!(!st.is_idling(), "RollForward clears idling");
        st.on_await_reply();
        assert!(st.is_idling());
        st.on_roll_backward(101, &h(1));
        assert!(!st.is_idling(), "RollBackward clears idling too");
    }

    #[test]
    fn reanchor_drops_prefix_when_tip_on_fragment() {
        let st = PeerChainState::new(FragAnchor::Point(100, h(0xaa)));
        st.on_roll_forward(e(101, 1));
        st.on_roll_forward(e(102, 2));
        st.on_roll_forward(e(103, 3));
        assert!(st.reanchor_to_immutable_tip(102, &h(2)));
        let frag = st.fragment_snapshot();
        assert_eq!(frag.anchor, FragAnchor::Point(102, h(2)));
        assert_eq!(frag.len(), 1);
        assert_eq!(frag.head(), FragAnchor::Point(103, h(3)));
        // Idempotent when tip == anchor.
        assert!(st.reanchor_to_immutable_tip(102, &h(2)));
        assert_eq!(st.fragment_snapshot().len(), 1);
    }

    #[test]
    fn reanchor_fails_when_fragment_does_not_reach_tip() {
        // CSJ-jumper / stale-fork case: candidate doesn't contain the
        // immutable tip → caller treats as empty-at-tip for the LoE.
        let st = PeerChainState::new(FragAnchor::Point(100, h(0xaa)));
        st.on_roll_forward(e(101, 1));
        assert!(!st.reanchor_to_immutable_tip(102, &h(0x55)));
        // Fragment untouched.
        assert_eq!(st.fragment_snapshot().len(), 1);
    }

    /// The old client of a peer ends after its new one has started.
    #[test]
    fn a_late_end_leaves_the_state_of_the_next_client() {
        let reg = PeerStateRegistry::new();
        let old = Registration::new(&reg, addr(1), ConnectionNumber::NONE);
        let new = Registration::new(&reg, addr(1), ConnectionNumber::NONE);
        reg.deregister_state(&addr(1), &old.state);
        assert!(Arc::ptr_eq(&reg.get(&addr(1)).unwrap(), &new.state));
        drop(old);
        let kept = reg.get(&addr(1)).expect("the new client's state");
        assert!(Arc::ptr_eq(&kept, &new.state));
        drop(new);
        assert!(reg.get(&addr(1)).is_none());
    }

    #[test]
    fn registry_register_replaces_on_reconnect() {
        let reg = PeerStateRegistry::new();
        let st1 = reg.register(addr(1), FragAnchor::Origin);
        st1.on_roll_forward(e(5, 1));
        let st2 = reg.register(addr(1), FragAnchor::Point(5, h(1)));
        assert_eq!(reg.len(), 1);
        assert!(
            st2.fragment_snapshot().is_empty(),
            "fresh state on reconnect"
        );
        // Old Arc still readable by its holder but detached from the registry.
        assert_eq!(reg.get(&addr(1)).unwrap().fragment_snapshot().len(), 0);
        reg.deregister(&addr(1));
        assert!(reg.is_empty());
    }

    #[test]
    fn contains_point_checks_anchor_and_entries() {
        let st = PeerChainState::new(FragAnchor::Point(100, h(0xaa)));
        st.on_roll_forward(e(101, 1));
        let frag = st.fragment_snapshot();
        assert!(frag.contains_point(100, &h(0xaa)), "anchor");
        assert!(frag.contains_point(101, &h(1)), "entry");
        assert!(!frag.contains_point(101, &h(2)), "same slot wrong hash");
        assert!(!frag.contains_point(102, &h(1)), "absent slot");
    }
}
