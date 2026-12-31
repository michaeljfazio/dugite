//! Whether a peer's chain is worth fetching.

use super::connection_lifecycle::{CandidateChainState, PendingHeader};
use super::wire_header::WireHeader;
use crate::genesis_peer_state::{CandidateFragment, FragAnchor};
use dugite_consensus::SelectView;
use dugite_primitives::block::Point;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::BlockNo;
use dugite_storage::{ChainDB, SharedChainDb};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Slot and hash of a block.
type BlockPoint = (u64, [u8; 32]);

/// Haskell `plausibleCandidateChain` (ouroboros-consensus 5.5.0.0
/// `MiniProtocol/BlockFetch/ClientInterface.hs`): the peer's `candidate` meets
/// our current chain at most `k` blocks from its tip, and chain selection would
/// prefer it over that chain. That is how long Haskell's current chain fragment is
/// (`getCurrentChain`, `Storage/ChainDB/Impl/Query.hs`: "this function will never
/// return a fragment heavier than @k@"); our volatile chain is longer. BlockFetch
/// asks a peer for nothing else (`filterPlausibleCandidates`, ouroboros-network
/// 2.1.1.0 `BlockFetch/Decision.hs` L405).
///
/// Asked on every decision, as both chains move; `last` keeps the answer for as
/// long as neither did. The headers of a chain that is not plausible now stay
/// queued, so all of its blocks are fetched if it becomes better.
///
/// Haskell's candidate starts as our own chain rolled back to the intersection
/// (`intersectFound`, `MiniProtocol/ChainSync/Client.hs`), so the fork point is
/// always on it. Ours starts at the intersection itself (`candidate.anchor`),
/// which leaves our chain when we switch to another one; [`walk_to_fork`] then
/// finds where the peer's chain leaves the chain we have now.
///
/// `pending` holds the peer's headers whose blocks we have not stored, `last`
/// this peer's last verdict.
pub(super) fn is_plausible(
    candidate: &CandidateFragment,
    pending: &[PendingHeader],
    db: &ChainDB,
    k: u64,
    last: &mut LastVerdict,
) -> bool {
    let Some(head) = candidate.entries.last() else {
        return false;
    };
    // The two ends of either chain: a hash stands for all that is before it.
    let key = Chains {
        anchor: candidate.anchor,
        head: head.hash,
        immutable_tip: db.get_immutable_tip_point(),
        our_tip: db.visible_tip().hash().copied(),
    };
    if let Some((chains, verdict)) = &last.0 {
        let holds = match verdict {
            Ok(_) => true,
            Err(Unknown::Parent(hash)) => db.get_volatile_block_link(hash).is_none(),
            Err(Unknown::Header) => false,
        };
        if holds && *chains == key {
            return verdict.unwrap_or(false);
        }
    }
    let verdict = judge(candidate, pending, db, k);
    last.0 = Some((key, verdict));
    #[cfg(test)]
    {
        last.1 += 1;
    }
    verdict.unwrap_or(false)
}

/// The verdict on a peer's chain, and the chains it is about.
#[derive(Default)]
pub(super) struct LastVerdict(
    Option<(Chains, Result<bool, Unknown>)>,
    /// How often a chain was judged.
    #[cfg(test)]
    usize,
);

#[derive(PartialEq, Eq)]
struct Chains {
    anchor: FragAnchor,
    head: [u8; 32],
    immutable_tip: Option<Point>,
    our_tip: Option<Hash32>,
}

/// Why a chain cannot be judged yet. It is not fetched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Unknown {
    /// This ancestor of the candidate is not stored: the peer's blocks would
    /// connect to nothing.
    Parent(Hash32),
    /// No header of the candidate's last block.
    Header,
}

/// Where a peer's chain leaves ours.
pub(super) struct Meeting {
    /// The last block they share, `None` for Origin.
    pub(super) at: Option<BlockPoint>,
    /// How many headers of the candidate are on our chain.
    pub(super) shared: usize,
    /// How many blocks of ours come after it.
    pub(super) depth: usize,
}

/// The intersection of `candidate` with the last `k` blocks of our chain, or with
/// the block before them (Haskell `AF.intersect` with the current chain, which is no
/// longer than that). `None` when they part before.
pub(super) fn meeting(
    candidate: &CandidateFragment,
    db: &ChainDB,
    k: u64,
) -> Result<Option<Meeting>, Unknown> {
    let on_our_chain = |hash: &[u8; 32]| db.is_visible(&Hash32::from_bytes(*hash));
    let immutable = db.get_immutable_tip_point().and_then(|p| match p {
        Point::Specific(slot, hash) => Some((slot.0, *hash.as_bytes())),
        Point::Origin => None,
    });
    // Our last k blocks, and the block before them (`None` is Origin).
    let mut ours = db.visible_volatile_points();
    let mut oldest = immutable;
    if let Some(older) = ours.len().checked_sub(k as usize).filter(|n| *n > 0) {
        oldest = ours.drain(..older).next_back();
    }

    // The last header that is on our chain: what precedes it is on it too.
    let (mut shared, mut end) = (0, candidate.entries.len());
    while shared < end {
        let mid = shared + (end - shared) / 2;
        if on_our_chain(&candidate.entries[mid].hash) {
            shared = mid + 1;
        } else {
            end = mid;
        }
    }
    let intersection = match (shared.checked_sub(1), candidate.anchor) {
        (Some(i), _) => {
            let e = candidate.entries[i];
            Some((e.slot, e.hash))
        }
        (None, FragAnchor::Origin) => None,
        (None, FragAnchor::Point(slot, hash)) if on_our_chain(&hash) => Some((slot, hash)),
        (None, FragAnchor::Point(slot, hash)) => match fork_point((slot, hash), oldest, &ours, db)?
        {
            Some(point) => point,
            None => return Ok(None),
        },
    };
    let is_intersection = |p: &BlockPoint| intersection.is_some_and(|(_, hash)| hash == p.1);
    let depth = match ours.iter().rposition(is_intersection) {
        Some(i) => ours.len() - 1 - i,
        None if intersection == oldest => ours.len(),
        None => return Ok(None),
    };
    Ok(Some(Meeting {
        at: intersection,
        shared,
        depth,
    }))
}

/// Whether we would switch to `candidate` from the chain we have now. A chain that is
/// wholly on ours is not better.
pub(super) fn judge(
    candidate: &CandidateFragment,
    pending: &[PendingHeader],
    db: &ChainDB,
    k: u64,
) -> Result<bool, Unknown> {
    if candidate.entries.is_empty() {
        return Ok(false);
    }
    match meeting(candidate, db, k)? {
        Some(meeting) => is_better(candidate, &meeting, pending, db),
        None => Ok(false),
    }
}

/// Our current chain and the peers' headers, for the GSM.
pub(super) struct OurChain {
    pub chain_db: Arc<SharedChainDb>,
    pub candidates: Arc<RwLock<HashMap<SocketAddr, CandidateChainState>>>,
    pub k: u64,
}

impl crate::gsm::CandidateOverSelection for OurChain {
    async fn none_is_better(
        &self,
        candidates: impl FnOnce() -> Option<Vec<(SocketAddr, CandidateFragment)>> + Send,
    ) -> bool {
        // Locked in the order of the BlockFetch workers.
        let headers = self.candidates.read().await;
        let db = self.chain_db.read().await;
        candidates().is_some_and(|candidates| {
            candidates.iter().all(|(addr, candidate)| {
                let pending = headers.get(addr).map_or(&[][..], |c| &c.pending_headers);
                is_no_better(candidate, pending, &db, self.k)
            })
        })
    }
}

/// Whether a peer's candidate lets the node be `CaughtUp`: it meets our current chain
/// and is not better (`WhetherCandidateIsBetter False` of Haskell's
/// `candidateOverSelection`, ouroboros-consensus 5.5.0.0 `NodeKernel.hs` L286-302).
/// `CandidateDoesNotIntersect` is another answer, and so is a tie that cannot be judged
/// because the peer's header is not at hand, which Haskell does not have.
///
/// A candidate without headers meets our chain by its anchor.
fn is_no_better(
    candidate: &CandidateFragment,
    pending: &[PendingHeader],
    db: &ChainDB,
    k: u64,
) -> bool {
    match meeting(candidate, db, k) {
        Ok(Some(meeting)) => is_better(candidate, &meeting, pending, db) == Ok(false),
        Ok(None) | Err(_) => false,
    }
}

/// `preferAnchoredCandidate`: whether chain selection would switch to the candidate,
/// which leaves our chain at `meeting`.
fn is_better(
    candidate: &CandidateFragment,
    meeting: &Meeting,
    pending: &[PendingHeader],
    db: &ChainDB,
) -> Result<bool, Unknown> {
    let Some(head) = candidate.entries.last() else {
        return Ok(false);
    };
    if meeting.shared == candidate.entries.len() {
        return Ok(false); // all of it is ours
    }

    let ours = db.visible_tip_info();
    let Some(our_tip) = ours.point.hash() else {
        return Ok(true);
    };
    // A chain that goes on from our tip is better, also where the block number
    // does not say so (a Byron boundary block has the number of its parent).
    if meeting
        .at
        .is_some_and(|(_, hash)| hash == *our_tip.as_bytes())
    {
        return Ok(true);
    }
    Ok(match head.block_no.cmp(&ours.block_number.0) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => {
            // Our tip is a volatile block here: on an immutable one a candidate
            // can only build, see above. No view of it means that it does not
            // decode; then, as in chain selection, only a longer chain is better.
            let Some(ours) = db.read_volatile_view(our_tip) else {
                return Ok(false);
            };
            let theirs = match db.read_volatile_view(&Hash32::from_bytes(head.hash)) {
                Some(stored) => stored,
                None => {
                    view_of_pending(pending, &head.hash, head.block_no).ok_or(Unknown::Header)?
                }
            };
            ours.prefers(&theirs)
        }
    })
}

/// The view of one of a peer's headers whose blocks we have not stored.
pub(super) fn view_of_pending(
    pending: &[PendingHeader],
    hash: &[u8; 32],
    block_no: u64,
) -> Option<SelectView> {
    let header = pending.iter().rev().find(|h| h.hash == *hash)?;
    view_of_wire_header(header, block_no)
}

/// What the chain order reads from a header as ChainSync carries it. The era, and
/// in Byron whether it is a boundary block, are those of its envelope.
fn view_of_wire_header(header: &PendingHeader, block_no: u64) -> Option<SelectView> {
    // Byron's slot is not read, so the length of its epochs does not matter.
    let read = WireHeader::read(&header.header_cbor, 0).ok()?;
    Some(match &read.header {
        None => SelectView::of_byron(BlockNo(block_no), read.facts.byron_ebb),
        Some(decoded) => SelectView::of_header(read.era, decoded, false),
    })
}

/// [`walk_to_fork`] over what the VolatileDB holds.
fn fork_point(
    anchor: BlockPoint,
    oldest: Option<BlockPoint>,
    ours: &[BlockPoint],
    db: &ChainDB,
) -> Result<Option<Option<BlockPoint>>, Unknown> {
    let ours: HashSet<[u8; 32]> = ours.iter().map(|(_, hash)| *hash).collect();
    walk_to_fork(
        anchor,
        oldest,
        |hash| ours.contains(hash),
        |hash| {
            db.get_volatile_block_link(hash)
                .map(|(slot, number, parent)| (slot.0, number.0, parent))
        },
        |hash| *hash == Hash32::ZERO || db.genesis_parents().contains(hash),
    )
}

/// Walk back from `anchor` through the stored blocks to the first one on our
/// chain, `Some(None)` for Origin. `ours` are its last k blocks, `oldest` is the one
/// before them. `None` if the chains part before that, or if a parent link is
/// corrupt. `stored` gives a block's slot, number and parent.
///
/// The walk ends at `oldest` and reads each block once: slots and numbers never
/// rise towards a parent and at least one of them falls (a Byron boundary block
/// has the number of its parent, its child may have its slot), so links that go in
/// a circle end it too.
fn walk_to_fork(
    anchor: BlockPoint,
    oldest: Option<BlockPoint>,
    ours: impl Fn(&[u8; 32]) -> bool,
    stored: impl Fn(&Hash32) -> Option<(u64, u64, Hash32)>,
    genesis: impl Fn(&Hash32) -> bool,
) -> Result<Option<Option<BlockPoint>>, Unknown> {
    let mut hash = Hash32::from_bytes(anchor.1);
    let Some(mut block) = stored(&hash) else {
        return Err(Unknown::Parent(hash));
    };
    loop {
        let (slot, number, parent) = block;
        if ours(hash.as_bytes()) {
            return Ok(Some(Some((slot, *hash.as_bytes()))));
        }
        if oldest.is_some_and(|(end, _)| slot < end) {
            return Ok(None);
        }
        if let Some(end) = oldest.filter(|(_, end)| end == parent.as_bytes()) {
            return Ok(Some(Some(end)));
        }
        if oldest.is_none() && genesis(&parent) {
            return Ok(Some(None));
        }
        let Some(next) = stored(&parent) else {
            return Err(Unknown::Parent(parent));
        };
        if next.0 > slot || next.1 > number || (next.0, next.1) == (slot, number) {
            return Ok(None);
        }
        (hash, block) = (parent, next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::genesis_peer_state::FragEntry;
    use crate::node::fetch_better_chain_tests::{block, Leader, TestBlock, US};
    use crate::node::wire_header_tests::{preprod_main, wrap_byron, MAINNET_LAST_EBB};
    use dugite_primitives::era::Era;
    use dugite_primitives::time::SlotNo;

    /// More than any chain here has.
    const K: u64 = 40;

    /// Block `n` of `chain`.
    fn hash(chain: u8, n: u64) -> Hash32 {
        let mut b = [chain; 32];
        b[24..].copy_from_slice(&n.to_be_bytes());
        Hash32::from_bytes(b)
    }

    /// Blocks 1..=`len`, the first `immutable` of them in the ImmutableDB, block
    /// `n` in slot `n`. No headers are cached.
    fn our_chain(immutable: u64, len: u64) -> (tempfile::TempDir, ChainDB) {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();
        let old: Vec<Hash32> = (1..=immutable).map(|n| hash(0, n)).collect();
        let batch: Vec<_> = (1..)
            .zip(&old)
            .map(|(n, h)| (SlotNo(n), h, BlockNo(n), b"old".as_ref(), false))
            .collect();
        db.put_blocks_batch(&batch).unwrap();
        for n in immutable + 1..=len {
            let prev = if n == 1 { Hash32::ZERO } else { hash(0, n - 1) };
            db.add_block(hash(0, n), SlotNo(n), BlockNo(n), prev, vec![0])
                .unwrap();
            db.shown();
        }
        (dir, db)
    }

    /// Our blocks `anchor`..=`fork`, then blocks of a chain of its own up to `len`.
    fn candidate(anchor: Option<u64>, fork: u64, len: u64) -> CandidateFragment {
        CandidateFragment {
            anchor: anchor.map_or(FragAnchor::Origin, |n| {
                FragAnchor::Point(n, *hash(0, n).as_bytes())
            }),
            entries: (anchor.unwrap_or(0) + 1..=len)
                .map(|n| FragEntry {
                    slot: n,
                    hash: *hash(u8::from(n > fork), n).as_bytes(),
                    block_no: n,
                })
                .collect(),
        }
    }

    #[test]
    fn only_a_longer_chain_is_plausible_without_headers() {
        let (_dir, db) = our_chain(0, 10);
        for (len, want) in [(8, false), (9, false), (10, false), (11, true)] {
            for anchor in [None, Some(3), Some(7)] {
                let c = candidate(anchor, 7, len);
                assert_eq!(
                    is_plausible(&c, &[], &db, K, &mut LastVerdict::default()),
                    want,
                    "{anchor:?} {len}"
                );
            }
        }
    }

    #[test]
    fn a_chain_we_have_is_not_plausible() {
        let (_dir, db) = our_chain(4, 10);
        assert!(!is_plausible(
            &candidate(Some(2), 10, 10),
            &[],
            &db,
            K,
            &mut LastVerdict::default()
        ));
        assert!(!is_plausible(
            &candidate(Some(2), 8, 8),
            &[],
            &db,
            K,
            &mut LastVerdict::default()
        ));
        assert!(!is_plausible(
            &candidate(Some(10), 10, 10),
            &[],
            &db,
            K,
            &mut LastVerdict::default()
        ));
    }

    /// The same candidate, before and after our own chain grew.
    #[test]
    fn the_verdict_follows_our_chain() {
        let (_dir, mut db) = our_chain(0, 10);
        let c = candidate(Some(3), 7, 11);
        assert!(is_plausible(&c, &[], &db, K, &mut LastVerdict::default()));
        db.add_block(hash(0, 11), SlotNo(11), BlockNo(11), hash(0, 10), vec![0])
            .unwrap();
        // Selected, but not validated yet: it may still turn out invalid.
        assert!(is_plausible(&c, &[], &db, K, &mut LastVerdict::default()));
        db.shown();
        assert!(!is_plausible(&c, &[], &db, K, &mut LastVerdict::default()));
    }

    /// `AF.intersect` with our current chain, which starts at the immutable tip.
    #[test]
    fn a_fork_from_before_the_immutable_tip_is_not_plausible() {
        let (_dir, db) = our_chain(6, 10);
        for (anchor, fork, want) in [
            (Some(4), 5, false),
            (Some(5), 5, false),
            (Some(4), 6, true),
            (Some(6), 6, true),
            (Some(8), 8, true),
            (None, 0, false),
            (None, 6, true),
        ] {
            let c = candidate(anchor, fork, 20);
            assert_eq!(
                is_plausible(&c, &[], &db, K, &mut LastVerdict::default()),
                want,
                "{anchor:?} {fork}"
            );
        }
    }

    /// Our chain ends k blocks back, wherever our immutable tip is: a fork that
    /// gives up k blocks is one we could adopt, one that gives up k + 1 is not.
    #[test]
    fn a_fork_gives_up_at_most_k_of_our_blocks() {
        for immutable in [0, 3] {
            for (k, fork, want) in [
                (4, 6, true),
                (4, 5, false),
                (6, 4, true),
                (6, 3, false),
                (7, 3, true),
                (7, 2, false),
            ] {
                let (_dir, mut db) = our_chain(immutable, 10);
                let judged = |c: &CandidateFragment, db: &ChainDB| {
                    is_plausible(c, &[], db, k, &mut LastVerdict::default())
                };
                let at_fork = candidate(Some(fork), fork, 20);
                assert_eq!(judged(&at_fork, &db), want, "{immutable} {k} {fork}");
                // The same fork, from its first block on, which we have.
                db.add_block(
                    hash(1, fork + 1),
                    SlotNo(fork + 1),
                    BlockNo(fork + 1),
                    hash(0, fork),
                    vec![0],
                )
                .unwrap();
                db.shown();
                let mut above = candidate(Some(fork + 1), fork, 20);
                above.anchor = FragAnchor::Point(fork + 1, *hash(1, fork + 1).as_bytes());
                assert_eq!(judged(&above, &db), want, "{immutable} {k} {fork}, above");
            }
        }
        // From Origin.
        let (_dir, db) = our_chain(0, 10);
        for (k, want) in [(9, false), (10, true), (11, true)] {
            let c = candidate(None, 0, 20);
            let got = is_plausible(&c, &[], &db, k, &mut LastVerdict::default());
            assert_eq!(got, want, "{k}");
        }
    }

    /// We left the block where the peer's chain met ours for another one, and
    /// the peer went on from it: the chains part at an ancestor of the anchor.
    #[test]
    fn a_chain_from_a_block_we_left_is_judged_from_its_fork_point() {
        // (immutable blocks, the last shared block, the anchor's height)
        for (immutable, fork, anchor, want) in [
            (0, 9, 10, true),
            (0, 6, 9, true),
            (0, 0, 2, true),
            (6, 9, 10, true),
            (6, 6, 9, true),
            (6, 5, 9, false),
        ] {
            let (_dir, mut db) = our_chain(immutable, 10);
            for n in fork + 1..=anchor {
                let prev = match n - 1 {
                    0 => Hash32::ZERO,
                    p => hash(u8::from(p > fork), p),
                };
                db.add_block(hash(1, n), SlotNo(n), BlockNo(n), prev, vec![0])
                    .unwrap();
                db.shown();
            }
            assert_eq!(db.get_tip_info().unwrap().1, hash(0, 10));
            for (len, longer) in [(11, true), (10, false)] {
                let mut c = candidate(Some(anchor), fork, len);
                c.anchor = FragAnchor::Point(anchor, *hash(1, anchor).as_bytes());
                assert_eq!(
                    is_plausible(&c, &[], &db, K, &mut LastVerdict::default()),
                    want && longer,
                    "{immutable} {fork} {anchor} {len}"
                );
            }
        }
    }

    /// The peer's blocks would connect to nothing.
    #[test]
    fn a_chain_from_a_block_we_do_not_have_is_not_plausible() {
        for immutable in [0, 6] {
            let (_dir, mut db) = our_chain(immutable, 10);
            let mut c = candidate(Some(8), 8, 20);
            c.anchor = FragAnchor::Point(8, [0xee; 32]);
            assert!(!is_plausible(&c, &[], &db, K, &mut LastVerdict::default()));
            // Its parent is missing.
            let (lost, orphan) = (Hash32::from_bytes([0xee; 32]), hash(2, 9));
            db.add_block(orphan, SlotNo(9), BlockNo(9), lost, vec![0])
                .unwrap();
            db.shown();
            c.anchor = FragAnchor::Point(9, *orphan.as_bytes());
            assert!(!is_plausible(&c, &[], &db, K, &mut LastVerdict::default()));
        }
    }

    /// While neither chain moves the verdict stands. A move
    /// of ours, or the block that was missing, gives a new answer.
    #[test]
    fn a_chain_is_judged_once_per_change() {
        let (_dir, mut db) = our_chain(0, 10);
        db.add_block(hash(1, 9), SlotNo(9), BlockNo(9), hash(0, 8), vec![0])
            .unwrap();
        db.shown();
        let mut c = candidate(Some(9), 8, 11);
        c.anchor = FragAnchor::Point(9, *hash(1, 9).as_bytes());
        let mut last = LastVerdict::default();
        for _ in 0..3 {
            assert!(is_plausible(&c, &[], &db, K, &mut last));
            assert_eq!(last.1, 1);
        }
        // Our tip moves.
        db.add_block(hash(0, 11), SlotNo(11), BlockNo(11), hash(0, 10), vec![0])
            .unwrap();
        db.shown();
        for _ in 0..3 {
            assert!(!is_plausible(&c, &[], &db, K, &mut last));
            assert_eq!(last.1, 2);
        }
        // Another anchor, whose parent we do not have yet.
        db.add_block(hash(2, 11), SlotNo(11), BlockNo(11), hash(2, 10), vec![0])
            .unwrap();
        db.shown();
        let mut c = candidate(Some(11), 9, 12);
        c.anchor = FragAnchor::Point(11, *hash(2, 11).as_bytes());
        for _ in 0..3 {
            assert!(!is_plausible(&c, &[], &db, K, &mut last));
            assert_eq!(last.1, 3);
        }
        db.add_block(hash(2, 10), SlotNo(10), BlockNo(10), hash(0, 9), vec![0])
            .unwrap();
        db.shown();
        assert_eq!(db.get_tip_info().unwrap().1, hash(0, 11));
        for _ in 0..3 {
            assert!(is_plausible(&c, &[], &db, K, &mut last));
            assert_eq!(last.1, 4);
        }
    }

    /// Our blocks 1 and 2, in slots 20 and 40, and a peer's block 2 in `slot` with
    /// the lower VRF output, on our block 1.
    fn tie(slot: u64) -> ([TestBlock; 2], TestBlock, CandidateFragment, PendingHeader) {
        let first = block(1, 20, Hash32::ZERO, US);
        let ours = block(2, 40, first.hash(), US);
        let vrf = US.vrf - 1;
        let theirs = block(2, slot, first.hash(), Leader { pool: 9, vrf, ..US });
        let hash = *theirs.hash().as_bytes();
        let mut c = CandidateFragment::new(FragAnchor::Point(20, *first.hash().as_bytes()));
        c.entries.push_back(FragEntry {
            slot,
            hash,
            block_no: 2,
        });
        let header = PendingHeader {
            slot,
            hash,
            header_cbor: theirs.wire_header.clone(),
            body_size: None,
            prev_hash: None,
            block_no: None,
            is_ebb: false,
        };
        ([first, ours], theirs, c, header)
    }

    /// A tie cannot be judged before the peer's header is there. Our own tip's view
    /// is read from its bytes if it was not kept, as after a restart.
    #[test]
    fn a_tie_waits_for_the_header() {
        for kept in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut db = ChainDB::open(dir.path()).unwrap();
            let (ours, _, c, header) = tie(40);
            for b in ours {
                let (hash, prev) = (b.hash(), b.header.prev_hash);
                let (slot, number) = (b.header.slot, b.header.block_number);
                if kept {
                    let view = b.view();
                    db.add_block_with_view(hash, slot, number, prev, b.cbor, view)
                        .unwrap();
                    db.shown();
                } else {
                    db.add_block(hash, slot, number, prev, b.cbor).unwrap();
                    db.shown();
                }
            }
            let mut last = LastVerdict::default();
            assert!(!is_plausible(&c, &[], &db, K, &mut last), "{kept}");
            assert!(is_plausible(&c, &[header], &db, K, &mut last), "{kept}");
        }
    }

    /// Whether the real GSM goes from Syncing to CaughtUp with one idle peer.
    async fn caught_up(
        dir: &std::path::Path,
        db: ChainDB,
        k: u64,
        candidate: CandidateFragment,
        pending: Vec<PendingHeader>,
    ) -> bool {
        use crate::gsm::{GenesisSyncState, GsmConfig, GsmEvent, GsmSnapshot};
        use tokio::sync::{mpsc, watch};
        let addr = "10.1.0.1:3001".parse().unwrap();
        let selection_block_no = db.get_tip_info().unwrap().2 .0;
        let registry = crate::genesis_peer_state::PeerStateRegistry::new();
        let peer = registry.register(addr, candidate.anchor);
        peer.replace_fragment(candidate);
        peer.on_await_reply();
        let headers = CandidateChainState {
            pending_headers: pending,
            ..Default::default()
        };
        let params = dugite_consensus::EraParams {
            epoch_size: 1_000,
            slot_length_ms: 1_000,
            safe_zone: 200,
            genesis_window: 50,
        };
        let history = dugite_consensus::EraHistory::from_genesis(params.clone(), params, 0);
        let chain_db = Arc::new(SharedChainDb::new(db));
        let our_chain = OurChain {
            chain_db: chain_db.clone(),
            candidates: Arc::new(RwLock::new([(addr, headers)].into())),
            k,
        };
        let (events, event_rx) = mpsc::channel(16);
        let (states, state) = watch::channel(GsmSnapshot {
            state: GenesisSyncState::PreSyncing,
            loe_slot: None,
            genesis_mode: true,
        });
        let (action_tx, _actions) = mpsc::channel(16);
        let gsm = tokio::spawn(crate::gsm::run_gsm_actor(
            GsmConfig {
                min_active_blp: 1,
                gdd_rate_limit_ms: 20,
                security_param_k: k,
                marker_path: dir.join("marker"),
                ..Default::default()
            },
            true,
            registry,
            chain_db,
            our_chain,
            Arc::new(RwLock::new(history)),
            Arc::new(arc_swap::ArcSwap::from_pointee(
                dugite_consensus::loe::LoeState::Disabled,
            )),
            Arc::default(),
            Some(1_000_000),
            event_rx,
            states,
            action_tx,
        ));
        for turn in 0..2 {
            let status = GsmEvent::SyncStatus {
                active_blp_count: 1,
                selection_block_no,
                selection_hash: None,
                tip_age_secs: 0,
            };
            events.send(status).await.unwrap();
            // The clock is paused: it moves on when the actor has nothing left to do.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let now = state.borrow().state;
            assert!(turn > 0 || now == GenesisSyncState::Syncing, "{now}");
        }
        gsm.abort();
        let now = state.borrow().state;
        assert_ne!(now, GenesisSyncState::PreSyncing);
        now == GenesisSyncState::CaughtUp
    }

    /// STAGE 2 of `blockUntilCaughtUp` (`Node/GSM.hs` L386-402): each candidate must
    /// meet our chain and not be better than it.
    #[tokio::test(start_paused = true)]
    async fn a_candidate_that_does_not_meet_our_chain_keeps_the_node_in_syncing() {
        let empty = |anchor: FragAnchor| CandidateFragment::new(anchor);
        let point = |chain, n| FragAnchor::Point(n, *hash(chain, n).as_bytes());
        for (what, candidate, want) in [
            ("our chain, all of it", candidate(Some(7), 10, 10), true),
            ("our chain, less of it", candidate(Some(7), 8, 8), true),
            ("a shorter fork", candidate(Some(7), 7, 9), true),
            ("a longer fork", candidate(Some(7), 7, 11), false),
            (
                "a shorter fork from k + 1 back",
                candidate(Some(3), 5, 9),
                false,
            ),
            ("nothing after our block", empty(point(0, 8)), true),
            (
                "nothing after our block k + 1 back",
                empty(point(0, 5)),
                false,
            ),
            ("nothing after an unknown block", empty(point(1, 8)), false),
        ] {
            let (dir, db) = our_chain(0, 10);
            let got = caught_up(dir.path(), db, 4, candidate, vec![]).await;
            assert_eq!(got, want, "{what}");
        }
    }

    /// A chain as long as ours that wins the tie keeps the node in Syncing too, as does
    /// one whose header is not at hand. A Conway header 6 slots from ours does not win.
    #[tokio::test(start_paused = true)]
    async fn a_candidate_that_wins_the_tie_keeps_the_node_in_syncing() {
        for (slot, era, known, want) in [
            (46, 5, true, false),
            (46, 6, true, true),
            (46, 6, false, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut db = ChainDB::open(dir.path()).unwrap();
            let (ours, _, c, mut header) = tie(slot);
            for b in ours {
                let (hash, prev) = (b.hash(), b.header.prev_hash);
                let (slot, number) = (b.header.slot, b.header.block_number);
                db.add_block(hash, slot, number, prev, b.cbor).unwrap();
                db.shown();
            }
            header.header_cbor[1] = era;
            let pending = if known { vec![header] } else { vec![] };
            let got = caught_up(dir.path(), db, K, c, pending).await;
            assert_eq!(got, want, "slot {slot}, era {era}, header known: {known}");
        }
    }

    /// The era of an announced header is the one of its envelope, whatever version
    /// the header states: the same header, 6 slots from our Babbage tip, wins as a
    /// Babbage header and not as a Conway or Dijkstra one.
    #[test]
    fn an_announced_tie_is_judged_by_the_era_of_its_envelope() {
        for (slot, era, want) in [
            (46, 5, true),
            (46, 6, false),
            (46, 7, false),
            (45, 6, true),
            (45, 7, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut db = ChainDB::open(dir.path()).unwrap();
            let (ours, theirs, c, mut header) = tie(slot);
            assert_eq!(theirs.header.protocol_version.major, 8);
            for b in ours {
                let (hash, prev) = (b.hash(), b.header.prev_hash);
                let (slot, number) = (b.header.slot, b.header.block_number);
                db.add_block(hash, slot, number, prev, b.cbor).unwrap();
                db.shown();
            }
            assert_eq!(header.header_cbor[..2], [0x82, 5]);
            if era == 7 {
                // A Dijkstra header has two fields more.
                use dugite_serialization::encode;
                let read = theirs.header.clone();
                let read = encode::into_dijkstra_header(read, false, None);
                let inner = encode::encode_block_header(&read, &theirs.header.kes_signature);
                let mut wire = minicbor::Encoder::new(Vec::new());
                wire.array(2).unwrap().u8(era).unwrap();
                wire.tag(minicbor::data::Tag::new(24)).unwrap();
                wire.bytes(&inner).unwrap();
                header.header_cbor = wire.into_writer();
            } else {
                header.header_cbor[1] = era;
            }
            let got = is_plausible(&c, &[header], &db, K, &mut LastVerdict::default());
            assert_eq!(got, want, "slot {slot}, era {era}");
        }
    }

    /// A Byron boundary block repeats the number of the block before it, and wins
    /// against a main block of that number.
    #[test]
    fn a_byron_boundary_block_wins_a_tie() {
        for (ours_is_ebb, kind, want) in [
            (false, 0, true),
            (false, 1, false),
            (true, 0, false),
            (true, 1, false),
        ] {
            let (_dir, mut db) = our_chain(0, 9);
            let ours = SelectView::of_byron(BlockNo(10), ours_is_ebb);
            db.add_block_with_view(
                hash(0, 10),
                SlotNo(10),
                BlockNo(10),
                hash(0, 9),
                vec![0],
                ours,
            )
            .unwrap();
            db.shown();
            let c = candidate(Some(9), 9, 10);
            // A real header of the kind. Its place in the chain is given beside it.
            let inner = match kind {
                0 => hex::decode(MAINNET_LAST_EBB).unwrap(),
                _ => preprod_main(),
            };
            let header = PendingHeader {
                slot: 10,
                hash: *hash(1, 10).as_bytes(),
                header_cbor: wrap_byron(kind, &inner),
                body_size: None,
                prev_hash: None,
                block_no: None,
                is_ebb: false,
            };
            // One that does not decode is not better either, and would pass for a loss.
            assert!(view_of_wire_header(&header, 10).is_some(), "kind {kind}");
            let got = is_plausible(&c, &[header], &db, K, &mut LastVerdict::default());
            assert_eq!(
                got, want,
                "ours a boundary block: {ours_is_ebb}, kind {kind}"
            );
        }
    }

    /// Parent links that go in a circle, or to a later block, end the walk.
    #[test]
    fn corrupt_parent_links_end_the_walk() {
        let h = |n: u8| Hash32::from_bytes([n; 32]);
        let walk = |links: &[(u64, u64, u8)]| {
            let reads = std::cell::Cell::new(0);
            let fork = walk_to_fork(
                (links[0].0, [0; 32]),
                None,
                |_| false,
                |hash| {
                    reads.set(reads.get() + 1);
                    assert!(reads.get() <= links.len() + 1, "a block is read twice");
                    let (slot, number, parent) = *links.get(hash.as_bytes()[0] as usize)?;
                    Some((slot, number, h(parent)))
                },
                |parent| *parent == h(0xff),
            );
            (fork, reads.get())
        };
        // Block `i` is `links[i]`: slot, number, parent.
        assert_eq!(walk(&[(9, 9, 0)]), (Ok(None), 2), "its own parent");
        assert_eq!(walk(&[(9, 9, 1), (8, 8, 0)]), (Ok(None), 3));
        assert_eq!(walk(&[(9, 9, 1), (9, 9, 0)]), (Ok(None), 2));
        assert_eq!(walk(&[(9, 9, 1), (10, 8, 0xff)]), (Ok(None), 2));
        assert_eq!(walk(&[(9, 9, 1), (8, 10, 0xff)]), (Ok(None), 2));
        // A boundary block (block 1) and its child in one slot.
        assert_eq!(
            walk(&[(9, 9, 1), (9, 8, 2), (7, 8, 0xff)]),
            (Ok(Some(None)), 3)
        );
    }

    #[test]
    fn every_chain_from_origin_is_plausible_for_an_empty_chain_db() {
        let (_dir, db) = our_chain(0, 0);
        assert!(is_plausible(
            &candidate(None, 0, 1),
            &[],
            &db,
            K,
            &mut LastVerdict::default()
        ));
        assert!(!is_plausible(
            &candidate(None, 0, 0),
            &[],
            &db,
            K,
            &mut LastVerdict::default()
        ));
    }

    /// A Byron boundary block on our tip: the block number does not grow.
    #[test]
    fn a_block_on_our_tip_is_plausible_whatever_its_number() {
        let (_dir, db) = our_chain(0, 10);
        for anchor in [3, 9, 10] {
            let mut c = candidate(Some(anchor), 10, 11);
            let last = c.entries.len() - 1;
            c.entries[last].block_no = 10;
            assert!(
                is_plausible(&c, &[], &db, K, &mut LastVerdict::default()),
                "{anchor}"
            );
        }
    }

    /// Two stored tips of the same height: the lower VRF output wins, from Conway
    /// on only up to 5 slots apart. Between equal outputs we keep our chain.
    #[test]
    fn a_tie_is_decided_by_the_rule_of_the_era() {
        use dugite_primitives::block::{
            BlockHeader, HeaderProtocol, OperationalCert, ProtocolVersion, VrfOutput,
        };
        let header = |chain: u8, slot: u64, vrf: u8| BlockHeader {
            header_hash: hash(chain, 10),
            prev_hash: hash(0, 9),
            issuer_vkey: vec![chain; 32],
            vrf_vkey: vec![2; 32],
            vrf_result: VrfOutput {
                output: vec![vrf; 64],
                proof: vec![4; 80],
            },
            block_number: BlockNo(10),
            slot: SlotNo(slot),
            epoch_nonce: Hash32::ZERO,
            body_size: 0,
            body_hash: Hash32::ZERO,
            operational_cert: OperationalCert {
                hot_vkey: vec![5; 32],
                sequence_number: 0,
                kes_period: 0,
                sigma: vec![6; 64],
            },
            protocol_version: ProtocolVersion { major: 0, minor: 0 },
            kes_signature: Vec::new(),
            nonce_vrf_output: Vec::new(),
            nonce_vrf_proof: Vec::new(),
            header_protocol: HeaderProtocol::Praos,
            leios: None,
        };
        for (era, slot, vrf, want) in [
            (Era::Conway, 105, 7, true),
            (Era::Conway, 106, 7, false),
            (Era::Conway, 105, 9, false),
            (Era::Babbage, 106, 7, true),
            (Era::Babbage, 106, 9, false),
            (Era::Dijkstra, 105, 7, true),
            (Era::Dijkstra, 106, 7, false),
            (Era::Dijkstra, 105, 9, false),
            // Equal outputs: neither is better.
            (Era::Babbage, 105, 8, false),
            (Era::Conway, 105, 8, false),
            (Era::Dijkstra, 105, 8, false),
        ] {
            let (_dir, mut db) = our_chain(0, 9);
            for h in [header(0, 100, 8), header(1, slot, vrf)] {
                let view = SelectView::of_header(era, &h, false);
                db.add_block_with_view(
                    h.header_hash,
                    h.slot,
                    h.block_number,
                    h.prev_hash,
                    vec![0],
                    view,
                )
                .unwrap();
                db.shown();
            }
            assert_eq!(db.get_tip_info().unwrap().1, hash(0, 10));
            let mut c = candidate(Some(9), 9, 10);
            c.entries[0].slot = slot;
            let got = is_plausible(&c, &[], &db, K, &mut LastVerdict::default());
            assert_eq!(got, want, "{era:?}, slot {slot}, VRF {vrf}");
        }
    }
}
