//! Where our ChainSync client starts to follow a peer.
//!
//! Haskell offers a selection of the last k blocks of our chain and the block
//! before them (`mkOffsets` over the current fragment, `findIntersectionTop`,
//! ouroboros-consensus 5.5.0.0 `ChainSync/Client.hs` L1056-1099), whatever the
//! state of the node. A peer without any of them is given up and asked again
//! later (`ForkTooDeep`); an answer that was not offered is `InvalidIntersection`;
//! and every header extends the last one, the first the intersection
//! (`UnexpectedPrevHash`).
//!
//! The first half runs the client against a peer played by hand, the second two
//! nodes with real blocks over TCP.

use super::connection_lifecycle::tests::{
    candidate_of, has_candidate, header_at, in_genesis_state, lifecycle_of, lifecycle_on,
    set_active_slots_and_csj, spawn_chainsync,
};
use super::connection_lifecycle::{ConnectionLifecycleManager, FetchedBlock, PeerFailureKind};
use super::era_tag_tests::Harness;
use super::networking::{NodePeerManager, PeerManagerConfig};
use super::peer_connection::PeerConnection;
use super::sync::ChainSyncClientResult;
use dugite_network::codec::Point as Wire;
use dugite_network::mux::Direction;
use dugite_network::peer::manager::{PeerSource, PeerState};
use dugite_network::protocol::chainsync::{decode_message, encode_message, ChainSyncMessage};
use dugite_network::MuxChannel;
use dugite_primitives::block::{Point, Tip};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_storage::ChainDB;
use std::net::SocketAddr;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, RwLock};
use tokio_util::bytes::Bytes;
use tokio_util::sync::CancellationToken;

const K: u64 = 40;

/// The hash of block `n` of chain `chain`; ours is chain 0.
fn hash(chain: u8, n: u64) -> Hash32 {
    let mut b = [0x5a; 32];
    b[0] = chain;
    b[24..].copy_from_slice(&n.to_be_bytes());
    Hash32::from_bytes(b)
}

/// Block `n` of our chain, in slot `n`. 0 is genesis.
fn ours(n: u64) -> Wire {
    match n {
        0 => Wire::Origin,
        _ => Wire::Specific(n, *hash(0, n).as_bytes()),
    }
}

/// Our node: blocks `1..=len`, the first `immutable` of them in the
/// ImmutableDB, and the ledger at the point `ledger`.
struct Us {
    lc: ConnectionLifecycleManager,
    failures: mpsc::Receiver<(SocketAddr, PeerFailureKind)>,
    _dir: tempfile::TempDir,
}

/// The states of a node in which its client looks for an intersection:
/// (name, blocks, immutable ones, ledger tip).
fn states() -> [(&'static str, u64, u64, (u64, Hash32)); 6] {
    [
        ("normal operation", 100, 50, (100, hash(0, 100))),
        ("nothing immutable yet", 100, 0, (100, hash(0, 100))),
        // The VolatileDB is empty.
        ("after an import", 100, 100, (100, hash(0, 100))),
        ("ledger ahead of the store", 100, 100, (105, hash(0, 105))),
        ("ledger below the immutable tip", 100, 50, (30, hash(0, 30))),
        ("ledger not on the chain", 100, 50, (70, hash(9, 70))),
    ]
}

impl Us {
    fn new(len: u64, immutable: u64, ledger_tip: (u64, Hash32)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();
        let hashes: Vec<_> = (1..=immutable).map(|n| (n, hash(0, n))).collect();
        let batch: Vec<_> = hashes
            .iter()
            .map(|(n, h)| (SlotNo(*n), h, BlockNo(*n), b"block".as_slice(), false))
            .collect();
        db.put_blocks_batch(&batch).unwrap();
        for n in immutable + 1..=len {
            let prev = if n == 1 { Hash32::ZERO } else { hash(0, n - 1) };
            db.add_block(hash(0, n), SlotNo(n), BlockNo(n), prev, b"block".to_vec())
                .unwrap();
        }
        let mut ledger = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        if ledger_tip.0 > 0 {
            ledger.tip = Tip {
                point: Point::Specific(SlotNo(ledger_tip.0), ledger_tip.1),
                block_number: BlockNo(ledger_tip.0),
            };
        }
        let (lc, failures) = lifecycle_on(
            Arc::new(RwLock::new(db)),
            Arc::new(RwLock::new(ledger)),
            crate::genesis_peer_state::PeerStateRegistry::new(),
            K,
        );
        Self {
            lc,
            failures,
            _dir: dir,
        }
    }

    /// Start our client for a peer played by the test.
    fn follow(&mut self) -> Peer {
        // Room for all pipelined requests (300): the test does not read them.
        let (egress_tx, egress) = mpsc::channel(1_000);
        let (ingress, ingress_rx) = mpsc::channel(64);
        let channel = MuxChannel::new(
            2,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            1 << 20,
            Arc::new(AtomicUsize::new(0)),
        );
        let cancel = CancellationToken::new();
        spawn_chainsync(&mut self.lc, peer_addr(), channel, cancel.clone());
        Peer {
            egress,
            ingress,
            _cancel: cancel.drop_guard(),
        }
    }

    /// How the client ended.
    async fn ended(&mut self) -> PeerFailureKind {
        let report = tokio::time::timeout(Duration::from_secs(5), self.failures.recv());
        report.await.expect("the client ends").unwrap().1
    }

    /// Whether the client goes on for a while.
    async fn goes_on(&mut self) -> bool {
        let report = tokio::time::timeout(Duration::from_millis(300), self.failures.recv());
        report.await.is_err()
    }
}

fn peer_addr() -> SocketAddr {
    "192.0.2.17:3001".parse().unwrap()
}

/// The server's end of a ChainSync session.
struct Peer {
    egress: mpsc::Receiver<(u16, Direction, Bytes)>,
    ingress: mpsc::Sender<Bytes>,
    _cancel: tokio_util::sync::DropGuard,
}

impl Peer {
    async fn next(&mut self) -> ChainSyncMessage {
        let message = tokio::time::timeout(Duration::from_secs(5), self.egress.recv()).await;
        decode_message(&message.expect("a message").expect("the client is up").2).unwrap()
    }

    async fn offer(&mut self) -> Vec<Wire> {
        match self.next().await {
            ChainSyncMessage::MsgFindIntersect(points) => points,
            other => panic!("expected MsgFindIntersect, got {other:?}"),
        }
    }

    async fn requested(&mut self) {
        let msg = self.next().await;
        assert!(matches!(msg, ChainSyncMessage::MsgRequestNext), "{msg:?}");
    }

    /// The client may be gone already.
    async fn send(&mut self, msg: ChainSyncMessage) {
        let _ = self.ingress.send(encode_message(&msg).into()).await;
    }

    /// `MsgIntersectFound`, from a peer whose tip is `tip`.
    async fn found(&mut self, point: Wire, tip: Wire) {
        let (tip_slot, tip_hash) = slot_and_hash(&tip);
        self.send(ChainSyncMessage::MsgIntersectFound {
            point,
            tip_slot,
            tip_hash,
            tip_block_number: tip_slot,
        })
        .await;
    }

    /// The honest answer of a peer whose chain is ours up to block `len`.
    async fn answer(&mut self, offer: &[Wire], len: u64) -> Option<Wire> {
        let has = |p: &&Wire| slot_and_hash(p).0 <= len;
        let tip = ours(len);
        match offer.iter().find(has) {
            Some(point) => {
                self.found(point.clone(), tip).await;
                Some(point.clone())
            }
            None => {
                let (tip_slot, tip_hash) = slot_and_hash(&tip);
                self.send(ChainSyncMessage::MsgIntersectNotFound {
                    tip_slot,
                    tip_hash,
                    tip_block_number: tip_slot,
                })
                .await;
                None
            }
        }
    }

    async fn roll_back(&mut self, point: Wire) {
        self.send(ChainSyncMessage::MsgRollBackward {
            point,
            tip_slot: 1_000,
            tip_hash: [0x77; 32],
            tip_block_number: 1_000,
        })
        .await;
    }

    /// Send the header of block `n` in slot `n`; returns its hash.
    async fn header(&mut self, n: u64, parent: Option<[u8; 32]>) -> [u8; 32] {
        self.header_in_slot(n, n, parent).await
    }

    async fn header_in_slot(&mut self, n: u64, slot: u64, parent: Option<[u8; 32]>) -> [u8; 32] {
        let (header, hash) = header_at(n, slot, parent);
        self.send(ChainSyncMessage::MsgRollForward {
            header,
            tip_slot: 1_000,
            tip_hash: [0x77; 32],
            tip_block_number: 1_000,
        })
        .await;
        hash
    }
}

fn slot_and_hash(p: &Wire) -> (u64, [u8; 32]) {
    match p {
        Wire::Origin => (0, [0; 32]),
        Wire::Specific(slot, hash) => (*slot, *hash),
    }
}

/// Nothing older than the block before our last k: not our immutable tip, not
/// older immutable blocks, not Origin, and not the ledger tip. The ledger may be
/// anywhere.
#[tokio::test(flavor = "multi_thread")]
async fn the_offer_is_our_last_k_blocks_whatever_the_state_of_the_node() {
    for (state, len, immutable, ledger) in states() {
        let volatile = len - immutable;
        // 1, 2, 3, 5, 8, .. below min(k, volatile), and that itself.
        let offsets: &[u64] = match volatile {
            0 => &[0, 0],
            50 | 100 => &[0, 1, 2, 3, 5, 8, 13, 21, 34, 40],
            _ => unreachable!(),
        };
        let expected: Vec<_> = offsets.iter().map(|o| ours(len - o)).collect();
        let mut us = Us::new(len, immutable, ledger);
        assert_eq!(us.follow().offer().await, expected, "{state}");
    }
    // Origin is the block before our last k only near genesis.
    for (len, last) in [(0, 0), (1, 0), (K, 0), (K + 1, 1)] {
        let mut us = Us::new(len, 0, (len, hash(0, len)));
        let offer = us.follow().offer().await;
        assert_eq!(offer.first(), Some(&ours(len)));
        assert_eq!(offer.last(), Some(&ours(last)), "{len} blocks");
    }
}

/// A peer that claims an intersection we did not offer is disconnected, also
/// when the point and the peer's tip are on our chain: it cannot have read our
/// offer, and it would have us download a chain that we cannot switch to.
#[tokio::test(flavor = "multi_thread")]
async fn an_intersection_that_is_not_one_of_our_last_k_blocks_is_an_error() {
    for (state, len, immutable, ledger) in states() {
        // Genesis, an old block, and the newest one that is not in the window.
        let newest = if immutable == len {
            len - 1
        } else {
            len - K - 1
        };
        for (at, tip) in [(0, 200), (10, 10), (newest, newest), (newest, 200)] {
            let mut us = Us::new(len, immutable, ledger);
            let mut peer = us.follow();
            peer.offer().await;
            peer.found(ours(at), ours(tip)).await;
            let end = us.ended().await;
            assert!(
                !matches!(end, PeerFailureKind::Ended(_)),
                "{state}: an intersection at {at}, the peer's tip at {tip}: {end:?}"
            );
        }
    }
}

/// A peer that is far behind us has none of the points. It is left for later,
/// without a failure, and is followed once it has caught up.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_far_behind_us_is_followed_once_it_has_caught_up() {
    for (state, len, immutable, ledger) in states() {
        let mut us = Us::new(len, immutable, ledger);
        for behind in [
            30,
            if immutable == len {
                len - 1
            } else {
                len - K - 1
            },
        ] {
            let mut peer = us.follow();
            let offer = peer.offer().await;
            assert_eq!(peer.answer(&offer, behind).await, None, "{state}");
            let end = us.ended().await;
            assert_eq!(
                end,
                PeerFailureKind::Ended(ChainSyncClientResult::ForkTooDeep),
                "{state}"
            );
        }
        let mut peer = us.follow();
        let offer = peer.offer().await;
        let at = peer.answer(&offer, len).await;
        assert_eq!(at, Some(ours(len)), "{state}");
        peer.requested().await;
        peer.roll_back(ours(len)).await;
        peer.requested().await;
        assert!(us.goes_on().await, "{state}");
        assert!(has_candidate(&us.lc, peer_addr()).await, "{state}");
    }
}

/// A jumper that takes over from the dynamo asks for an intersection again: its
/// server stands at the last jump. With none left it is given up as one that we
/// followed (`NoMoreIntersection`), not as a new one (`ForkTooDeep`).
#[tokio::test(flavor = "multi_thread")]
async fn a_jumper_that_takes_over_asks_for_an_intersection_again() {
    for has_one in [false, true] {
        let mut us = Us::new(100, 0, (100, hash(0, 100)));
        in_genesis_state(&mut us.lc, GenesisSyncState::Syncing, None);
        let csj = CsjRegistry::new(true, 1_000);
        set_active_slots_and_csj(&mut us.lc, (1, 20), csj.clone());
        let dynamo = "192.0.2.18:3001".parse().unwrap();
        let its_client = csj.register(dynamo, false, WithOrigin::At(100));
        let jump = Wire::Specific(150, [0x33; 32]);
        csj.update_jump_info(
            &dynamo,
            CandidateFragment::new(FragAnchor::Point(150, [0x33; 32])),
        );

        let mut peer = us.follow();
        peer.offer().await;
        peer.found(ours(90), jump.clone()).await;
        assert_eq!(peer.offer().await, [jump.clone()]);
        peer.found(jump.clone(), jump.clone()).await;
        assert!(peer.is_silent().await, "a jumper asks for no header");

        csj.unregister(&dynamo, &its_client);
        let mut offer = peer.offer().await;
        if offer == [jump.clone()] {
            peer.found(jump.clone(), jump.clone()).await;
            offer = peer.offer().await;
        }
        assert_eq!(offer[..2], [ours(100), ours(99)]);
        if has_one {
            peer.found(ours(99), jump).await;
            peer.requested().await;
            let at = (99, *hash(0, 99).as_bytes());
            assert_eq!(candidate_of(&us.lc, peer_addr()).await, (at, 0));
            assert!(us.goes_on().await);
        } else {
            assert_eq!(peer.answer(&offer, 30).await, None);
            let end = PeerFailureKind::Ended(ChainSyncClientResult::NoMoreIntersection);
            assert_eq!(us.ended().await, end);
        }
    }
}

/// The first header extends the intersection, each other one the header before
/// it or the point of the last rollback.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_that_does_not_extend_the_peers_chain_ends_the_session() {
    let tip = *hash(0, 100).as_bytes();
    let before = *hash(0, 99).as_bytes();
    let unknown = [0xAB; 32];
    for first in [Some(before), Some(unknown), None] {
        let mut us = Us::new(100, 50, (100, hash(0, 100)));
        let mut peer = us.follow();
        peer.offer().await;
        peer.found(ours(100), ours(100)).await;
        peer.requested().await;
        peer.roll_back(ours(100)).await;
        peer.header(101, first).await;
        let end = us.ended().await;
        assert!(!matches!(end, PeerFailureKind::Ended(_)), "{end:?}");
    }

    // After a rollback: a second child of the block rolled back to, a block of
    // the chain that is gone, an unknown one, and genesis.
    for case in 0..4 {
        let mut us = Us::new(100, 50, (100, hash(0, 100)));
        let mut peer = us.follow();
        peer.offer().await;
        peer.found(ours(100), ours(100)).await;
        peer.requested().await;
        peer.roll_back(ours(100)).await;
        let b101 = peer.header_in_slot(101, 101, Some(tip)).await;
        let b102 = peer.header_in_slot(102, 102, Some(b101)).await;
        peer.roll_back(ours(100)).await;
        peer.header_in_slot(101, 105, Some(tip)).await;
        assert!(us.goes_on().await, "an honest chain");
        let parent = [Some(tip), Some(b101), Some(b102), None][case];
        peer.header_in_slot(102, 106, parent).await;
        let end = us.ended().await;
        assert!(!matches!(end, PeerFailureKind::Ended(_)), "{case}: {end:?}");
    }
}

/// A new node offers Origin and takes the chain from its first block.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_node_follows_a_long_chain_from_genesis() {
    let mut us = Us::new(0, 0, (0, Hash32::ZERO));
    let mut peer = us.follow();
    assert!(peer.offer().await.iter().all(|p| *p == Wire::Origin));
    peer.found(Wire::Origin, Wire::Specific(1_000_000, [0x77; 32]))
        .await;
    peer.requested().await;
    peer.roll_back(Wire::Origin).await;
    // The peer changes to another chain, which starts at genesis too.
    let first = peer.header(0, None).await;
    peer.header(1, Some(first)).await;
    peer.roll_back(Wire::Origin).await;
    let mut last = None;
    for n in 0..20 {
        last = Some(peer.header(n, last).await);
    }
    assert!(us.goes_on().await);
    assert!(has_candidate(&us.lc, peer_addr()).await);
    // It has read them all: number 21 does not follow number 19.
    peer.header(21, last).await;
    let end = us.ended().await;
    assert!(!matches!(end, PeerFailureKind::Ended(_)), "{end:?}");
}

// ── Two nodes ───────────────────────────────────────────────────────────────

const PV: u64 = 10;
const MAGIC: u64 = 764_824_073;

/// A node with its connections, and the blocks it has downloaded.
struct Side {
    h: Harness,
    lc: ConnectionLifecycleManager,
    failures: mpsc::Receiver<(SocketAddr, PeerFailureKind)>,
    fetched: mpsc::Receiver<FetchedBlock>,
    pm: NodePeerManager,
}

impl Side {
    async fn new() -> Self {
        Self::with(Harness::new_with(PV, K, dugite_storage::StorageConfig::default()).await)
    }

    fn with(mut h: Harness) -> Self {
        let (lc, failures, fetched) = lifecycle_of(&mut h.node);
        Self {
            h,
            lc,
            failures,
            fetched,
            pm: NodePeerManager::new(PeerManagerConfig::default()),
        }
    }

    /// Forge and adopt the block at `position` on `parent`.
    async fn forge(&mut self, position: u64, parent: (u64, Hash32)) -> (Vec<u8>, (u64, Hash32)) {
        let (from, to) = (parent.0 + 1, parent.0 + 90);
        let (slot, cbor) = self
            .h
            .honest_leader_block(Era::Conway, PV, from, to, position, parent.1)
            .await;
        let block = self.h.deliver(&cbor).await;
        let tip = (slot, *block.hash());
        assert_eq!(self.tips().await, both(point(tip)), "block {position}");
        (cbor, tip)
    }

    /// The tips of the ledger and of the store.
    async fn tips(&self) -> [Point; 2] {
        [
            self.h.ledger_tip_point().await,
            self.h.chain_db_tip_point().await,
        ]
    }

    /// The number of blocks that the ledger has counted.
    async fn blocks_applied(&self) -> u64 {
        self.h
            .node
            .ledger_state
            .read()
            .await
            .consensus
            .epoch_block_count
    }

    async fn apply_what_was_fetched(&mut self) {
        while let Ok(fetched) = self.fetched.try_recv() {
            self.h.node.apply_fetched_block(fetched).await;
        }
    }

    fn assert_follows(&mut self, addr: SocketAddr) {
        assert!(self.failures.try_recv().is_err(), "a client has ended");
        assert_eq!(self.pm.inner.get_peer(&addr).unwrap().state, PeerState::Hot);
    }
}

fn point(tip: (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(tip.0), tip.1)
}

/// The ledger and the store at `tip`.
fn both(tip: Point) -> [Point; 2] {
    [tip.clone(), tip]
}

/// Connect two nodes that are both hot for each other. Returns the address of
/// `b` at `a`, and the other way round.
async fn connect(a: &mut Side, b: &mut Side) -> (SocketAddr, SocketAddr) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let to_b = listener.local_addr().unwrap();
    let accept = async {
        let (stream, peer) = listener.accept().await.unwrap();
        let conn = PeerConnection::accept(stream, peer, MAGIC, false, true).await;
        (peer, conn.unwrap())
    };
    let (dialled, (to_a, accepted)) = tokio::join!(
        PeerConnection::connect(to_b, MAGIC, false, true, None, None),
        accept
    );
    a.pm.inner.add_peer(to_b, PeerSource::Ledger);
    a.lc.register_warm_connection(to_b, dialled.unwrap(), 1.0, &mut a.pm)
        .unwrap();
    b.lc.register_inbound_connection(to_a, accepted, 1.0, &mut b.pm)
        .await
        .unwrap();
    a.lc.promote_to_hot(to_b, &mut a.pm).await.unwrap();
    b.lc.promote_to_hot(to_a, &mut b.pm).await.unwrap();
    (to_b, to_a)
}

/// Both nodes take in blocks until `a` is at `tip`.
async fn until_at(a: &mut Side, b: &mut Side, tip: (u64, Hash32)) {
    let start = Instant::now();
    while a.tips().await != both(point(tip)) {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "at {:?}, not at {:?}",
            a.tips().await,
            point(tip)
        );
        a.apply_what_was_fetched().await;
        b.apply_what_was_fetched().await;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Two nodes of a new network, both at genesis or one some blocks ahead: each
/// follows the other, and the blocks that one makes later reach the other.
#[tokio::test(flavor = "multi_thread")]
async fn two_nodes_that_start_at_genesis_follow_each_other() {
    for ahead in [0, 3] {
        let (mut a, mut b) = (Side::new().await, Side::new().await);
        let mut tip = (0, Hash32::ZERO);
        for position in 1..=ahead {
            tip = b.forge(position, tip).await.1;
        }
        let (to_b, to_a) = connect(&mut a, &mut b).await;
        if ahead > 0 {
            until_at(&mut a, &mut b, tip).await;
        } else {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        for position in ahead + 1..=ahead + 2 {
            tip = b.forge(position, tip).await.1;
            until_at(&mut a, &mut b, tip).await;
        }
        // And back.
        tip = a.forge(ahead + 3, tip).await.1;
        until_at(&mut b, &mut a, tip).await;
        a.assert_follows(to_b);
        b.assert_follows(to_a);
        assert_eq!(a.blocks_applied().await, ahead + 3);
        assert_eq!(b.blocks_applied().await, ahead + 3);
    }
}

/// The ledger snapshot of an import is ahead of the imported blocks. The offer is
/// the tip of the store, so the peer sends the missing blocks. They are stored,
/// and the ledger, which has them, does not apply them again; it goes on with the
/// first block after its own tip.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_behind_the_ledger_is_filled_from_the_network() {
    const LEDGER: usize = 6;
    for (immutable, stored) in [(3, 3), (0, 3), (0, 0)] {
        let (mut a, mut b) = (Side::new().await, Side::new().await);
        let mut chain = Vec::new();
        let mut tip = (0, Hash32::ZERO);
        for position in 1..=9 {
            let (cbor, new) = b.forge(position, tip).await;
            if position <= LEDGER as u64 {
                a.h.deliver(&cbor).await;
            }
            chain.push((cbor, new, tip.1));
            tip = new;
        }
        let ledger_tip = point(chain[LEDGER - 1].1);
        assert_eq!(a.tips().await, both(ledger_tip.clone()), "test setup");

        // A store that ends at block `stored`.
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();
        let old = &chain[..immutable];
        let batch: Vec<_> = old
            .iter()
            .zip(0..)
            .map(|((cbor, (slot, h), _), n)| (SlotNo(*slot), h, BlockNo(n), cbor.as_slice(), false))
            .collect();
        db.put_blocks_batch(&batch).unwrap();
        for (n, (cbor, (slot, h), prev)) in chain.iter().enumerate().take(stored).skip(immutable) {
            db.add_block(*h, SlotNo(*slot), BlockNo(n as u64), *prev, cbor.clone())
                .unwrap();
        }
        let store_tip = match stored {
            0 => Point::Origin,
            n => point(chain[n - 1].1),
        };
        *a.h.node.chain_db.write().await = db;
        a.h.node
            .chain_fragment
            .write()
            .await
            .rollback_to(&store_tip);
        assert_eq!(a.tips().await, [ledger_tip, store_tip], "test setup");

        let (to_b, _) = connect(&mut a, &mut b).await;
        until_at(&mut a, &mut b, tip).await;
        assert_eq!(a.blocks_applied().await, 9, "each block once");
        for (_, (_, h), _) in &chain {
            assert!(a.h.node.chain_db.read().await.has_block(h), "a hole");
        }
        a.assert_follows(to_b);
    }
}
