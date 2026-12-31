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
    metrics_of, set_active_slots_and_csj, spawn_chainsync,
};
use super::connection_lifecycle::{ConnectionLifecycleManager, PeerFailureKind};
use super::empty_topology_tests::{counted_clock, with_hang_guard};
use super::era_tag_tests::Harness;
use super::forge_clock_tests::{capture_logs, one_log_test_at_a_time};
use super::networking::{NodePeerManager, PeerManagerConfig};
use super::peer_connection::{ClientProtocolOutcome, PeerConnection};
use super::sync::ChainSyncClientResult;
use crate::csj::{CsjInstruction, CsjRegistry};
use crate::genesis_peer_state::{CandidateFragment, FragAnchor, PeerStateRegistry, WithOrigin};
use crate::gsm::GenesisSyncState;
use dugite_network::codec::Point as Wire;
use dugite_network::mux::Direction;
use dugite_network::peer::manager::{PeerSource, PeerState};
use dugite_network::protocol::chainsync::{decode_message, encode_message, ChainSyncMessage};
use dugite_network::MuxChannel;
use dugite_primitives::block::{Point, Tip};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_storage::{ChainDB, SharedChainDb};
use std::net::SocketAddr;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Barrier, RwLock};
use tokio::task::JoinError;
use tokio_util::bytes::Bytes;
use tokio_util::sync::CancellationToken;

pub(super) const K: u64 = 40;

/// The hash of block `n` of chain `chain`; ours is chain 0.
pub(super) fn hash(chain: u8, n: u64) -> Hash32 {
    let mut b = [0x5a; 32];
    b[0] = chain;
    b[24..].copy_from_slice(&n.to_be_bytes());
    Hash32::from_bytes(b)
}

/// Block `n` of our chain, in slot `n`. 0 is genesis.
pub(super) fn ours(n: u64) -> Wire {
    match n {
        0 => Wire::Origin,
        _ => Wire::Specific(n, *hash(0, n).as_bytes()),
    }
}

/// How a client ended: cleanly, or with the error that ends the connection too.
pub(super) type End = Result<ChainSyncClientResult, String>;

/// Our node: blocks `1..=len`, the first `immutable` of them in the
/// ImmutableDB, and the ledger at the point `ledger`.
pub(super) struct Us {
    pub(super) lc: ConnectionLifecycleManager,
    failures: mpsc::Receiver<(SocketAddr, PeerFailureKind)>,
    /// What the tasks of the clients return.
    outcomes: mpsc::UnboundedReceiver<Result<ClientProtocolOutcome, JoinError>>,
    outcomes_tx: mpsc::UnboundedSender<Result<ClientProtocolOutcome, JoinError>>,
    pub(super) db: Arc<SharedChainDb>,
    pub(super) registry: Arc<PeerStateRegistry>,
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
    pub(super) fn new(len: u64, immutable: u64, ledger_tip: (u64, Hash32)) -> Self {
        Self::with_forecast_range(len, immutable, ledger_tip, 129_600)
    }

    /// As [`Self::new`], with a stability window (3k/f) of `range` slots, on a chain
    /// without a Byron era: from a tip in Byron the forecast range is 2k.
    pub(super) fn with_forecast_range(
        len: u64,
        immutable: u64,
        ledger_tip: (u64, Hash32),
        range: u64,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();
        // A test makes up to 26 of these chains; nothing opens one again after a crash.
        db.set_volatile_wal_sync_per_write(false);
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
        db.shown();
        let mut ledger = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        ledger.shelley_transition_epoch = 0;
        ledger.stability_window_3kf = range;
        if ledger_tip.0 > 0 {
            ledger.tip = Tip {
                point: Point::Specific(SlotNo(ledger_tip.0), ledger_tip.1),
                block_number: BlockNo(ledger_tip.0),
            };
        }
        let db = Arc::new(SharedChainDb::new(db));
        let registry = PeerStateRegistry::new();
        let (lc, failures) = lifecycle_on(
            db.clone(),
            Arc::new(RwLock::new(ledger)),
            registry.clone(),
            K,
        );
        let (outcomes_tx, outcomes) = mpsc::unbounded_channel();
        Self {
            lc,
            failures,
            outcomes,
            outcomes_tx,
            db,
            registry,
            _dir: dir,
        }
    }

    /// Start our client for a peer played by the test.
    pub(super) fn follow(&mut self) -> Peer {
        self.follow_at(peer_addr())
    }

    pub(super) fn follow_at(&mut self, addr: SocketAddr) -> Peer {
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
        let client = spawn_chainsync(&mut self.lc, addr, channel, cancel.clone());
        let (outcomes, given_up) = (self.outcomes_tx.clone(), cancel.clone());
        tokio::spawn(async move {
            let outcome = client.await;
            // Not that of a client whose peer the test has dropped.
            if !given_up.is_cancelled() {
                let _ = outcomes.send(outcome);
            }
        });
        Peer {
            _cancel: cancel.drop_guard(),
            egress,
            ingress,
            tip: 1_000,
            asked: 0,
            answered: 0,
        }
    }

    /// Our blocks up to number `n` of 100 are copied to the ImmutableDB.
    pub(super) async fn make_immutable(&self, n: u64) {
        let mut db = self.db.write().await;
        db.shown()
            .flush_to_immutable_batch_retain(100 - n, 1_000)
            .unwrap();
        assert_eq!(db.get_immutable_tip_point(), Some(point((n, hash(0, n)))));
    }

    /// How the client ended.
    pub(super) async fn ended(&mut self) -> End {
        let end = tokio::time::timeout(Duration::from_secs(5), self.next_end());
        end.await.expect("the client ends")
    }

    /// Whether the client goes on for a while.
    pub(super) async fn goes_on(&mut self) -> bool {
        let end = tokio::time::timeout(Duration::from_millis(300), self.next_end());
        end.await.is_err()
    }

    /// A clean end is reported by the client, a failure is what its task returns.
    async fn next_end(&mut self) -> End {
        loop {
            tokio::select! {
                biased;
                report = self.failures.recv() => match report.expect("open").1 {
                    PeerFailureKind::Ended(result) => return Ok(result),
                    other => panic!("{other:?}"),
                },
                outcome = self.outcomes.recv() => {
                    match outcome.expect("open").expect("the client did not panic") {
                        ClientProtocolOutcome::Failed(error) => return Err(error),
                        ClientProtocolOutcome::Ended => {}
                    }
                }
            }
        }
    }
}

pub(super) fn peer_addr() -> SocketAddr {
    "192.0.2.17:3001".parse().unwrap()
}

/// The server's end of a ChainSync session.
pub(super) struct Peer {
    /// The first field, to be dropped before the channels are.
    _cancel: tokio_util::sync::DropGuard,
    egress: mpsc::Receiver<(u16, Direction, Bytes)>,
    ingress: mpsc::Sender<Bytes>,
    /// The slot and number of the tip it reports.
    pub(super) tip: u64,
    /// Requests for a header that were read, and replies to them.
    asked: usize,
    answered: usize,
}

impl Peer {
    pub(super) async fn next(&mut self) -> ChainSyncMessage {
        let message = tokio::time::timeout(Duration::from_secs(5), self.egress.recv()).await;
        self.read(&message.expect("a message").expect("the client is up").2)
    }

    /// Whether the client sends nothing for a while.
    pub(super) async fn is_silent(&mut self) -> bool {
        let message = tokio::time::timeout(Duration::from_millis(300), self.egress.recv()).await;
        message.is_err()
    }

    pub(super) async fn offer(&mut self) -> Vec<Wire> {
        match self.next().await {
            ChainSyncMessage::MsgFindIntersect(points) => points,
            other => panic!("expected MsgFindIntersect, got {other:?}"),
        }
    }

    /// As [`Self::offer`]. Waits for ever if the client has ended without one: its
    /// channel is closed a moment before [`Us::ended`] hears of the end.
    pub(super) async fn offer_unless_gone(&mut self) -> Vec<Wire> {
        match self.egress.recv().await {
            Some(message) => match self.read(&message.2) {
                ChainSyncMessage::MsgFindIntersect(points) => points,
                other => panic!("expected MsgFindIntersect, got {other:?}"),
            },
            None => std::future::pending().await,
        }
    }

    pub(super) async fn requested(&mut self) {
        let msg = self.next().await;
        assert!(matches!(msg, ChainSyncMessage::MsgRequestNext), "{msg:?}");
    }

    /// The client may be gone already.
    pub(super) async fn send(&mut self, msg: ChainSyncMessage) {
        self.answered += usize::from(matches!(
            msg,
            ChainSyncMessage::MsgRollForward { .. } | ChainSyncMessage::MsgRollBackward { .. }
        ));
        let _ = self.ingress.send(encode_message(&msg).into()).await;
    }

    /// `MsgIntersectFound`, from a peer whose tip is `tip`.
    pub(super) async fn found(&mut self, point: Wire, tip: Wire) {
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
    pub(super) async fn answer(&mut self, offer: &[Wire], len: u64) -> Option<Wire> {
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

    /// Answer every request that is still open, for which an ending client waits,
    /// up to its `MsgDone`. `false`: it ended without one; [`Us::ended`] tells why.
    async fn answer_all(&mut self, at: Wire) -> bool {
        loop {
            let message = tokio::time::timeout(Duration::from_millis(300), self.egress.recv());
            if let Ok(message) = message.await {
                let Some(message) = message else {
                    return false;
                };
                match self.read(&message.2) {
                    ChainSyncMessage::MsgDone => return true,
                    _ => continue,
                }
            }
            assert!(self.asked > self.answered, "no MsgDone");
            for _ in self.answered..self.asked {
                self.roll_back(at.clone()).await;
            }
        }
    }

    fn read(&mut self, message: &[u8]) -> ChainSyncMessage {
        let message = decode_message(message).unwrap();
        self.asked += usize::from(matches!(message, ChainSyncMessage::MsgRequestNext));
        message
    }

    pub(super) async fn roll_back(&mut self, point: Wire) {
        self.send(ChainSyncMessage::MsgRollBackward {
            point,
            tip_slot: self.tip,
            tip_hash: [0x77; 32],
            tip_block_number: self.tip,
        })
        .await;
    }

    /// Send the header of block `n` in slot `n`; returns its hash.
    pub(super) async fn header(&mut self, n: u64, parent: Option<[u8; 32]>) -> [u8; 32] {
        self.header_in_slot(n, n, parent).await
    }

    pub(super) async fn header_in_slot(
        &mut self,
        n: u64,
        slot: u64,
        parent: Option<[u8; 32]>,
    ) -> [u8; 32] {
        let (header, hash) = header_at(n, slot, parent);
        self.send(ChainSyncMessage::MsgRollForward {
            header,
            tip_slot: self.tip,
            tip_hash: [0x77; 32],
            tip_block_number: self.tip,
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
                end.is_err(),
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
            assert_eq!(end, Ok(ChainSyncClientResult::ForkTooDeep), "{state}");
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
            Default::default(),
            FragAnchor::Origin,
        );

        let mut peer = us.follow();
        peer.offer().await;
        peer.found(ours(90), jump.clone()).await;
        assert_eq!(peer.offer().await, std::slice::from_ref(&jump));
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
            // The old intersection was 90; the server goes on from the new one.
            peer.roll_back(ours(99)).await;
            peer.header(101, Some(at.1)).await;
            assert!(us.goes_on().await);
        } else {
            assert_eq!(peer.answer(&offer, 30).await, None);
            let end = Ok(ChainSyncClientResult::NoMoreIntersection);
            assert_eq!(us.ended().await, end);
        }
    }
}

/// The dynamo's chain leaves ours at block 90, a jumper's at block 70. The jumper is
/// found out at block 70: its jumps go back to the block before our last k
/// (`mkGoodJumpInfo`, `Jumping.hs`), not only to the dynamo's intersection.
#[tokio::test(flavor = "multi_thread")]
async fn a_jumper_is_searched_back_to_the_block_before_our_last_k() {
    let mut us = Us::new(100, 0, (100, hash(0, 100)));
    in_genesis_state(&mut us.lc, GenesisSyncState::Syncing, None);
    let csj = CsjRegistry::new(true, 1_000);
    set_active_slots_and_csj(&mut us.lc, (1, 20), csj.clone());

    let mut dynamo = us.follow();
    dynamo.offer().await;
    dynamo.found(ours(90), ours(90)).await;
    dynamo.requested().await;
    dynamo.roll_back(ours(90)).await;
    let its_block = dynamo
        .header_in_slot(91, 101, Some(*hash(0, 90).as_bytes()))
        .await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while csj.fragment_head_slot(&peer_addr()) != Some(101) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the header is taken");

    let jumper = "192.0.2.18:3001".parse().unwrap();
    let _its_client = csj.register(jumper, false, WithOrigin::At(70));
    let mut offered = Vec::new();
    let good = loop {
        assert!(offered.len() < 20, "{offered:?}");
        match csj.next_instruction(&jumper) {
            CsjInstruction::Jump(jump) => {
                let point = jump.tip_point().expect("no jump to Origin");
                offered.push(point);
                let accepted = point.0 <= 70;
                csj.process_jump_result(&jumper, jump, accepted);
            }
            CsjInstruction::JumpToGoodPoint(good) => break good.tip_point(),
            other => panic!("{other:?} after {offered:?}"),
        }
    };
    assert_eq!(offered[0], (101, its_block), "the dynamo's newest header");
    assert_eq!(good, Some((70, *hash(0, 70).as_bytes())));
    let oldest = 100 - K;
    assert!(offered.iter().all(|p| p.0 > oldest), "{offered:?}");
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
        assert!(end.is_err(), "{end:?}");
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
        assert!(end.is_err(), "{case}: {end:?}");
    }
}

/// A rollback goes to a header of the peer's chain, or to one of our last k blocks
/// up to the intersection; the first one too (`attemptRollback` on `theirFrag`,
/// `Client.hs` L1125-1133, L1549-1583). Any other point, such as a block of a chain
/// that we never saw, would let the peer go on from there without an intersection.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_goes_to_a_point_of_the_peers_chain_or_ends_the_session() {
    let foreign = |slot: u64| Wire::Specific(slot, [0xAB; 32]);
    let past = Ok(ChainSyncClientResult::RolledBackPastIntersection);
    // The intersection is our block 90, of 100. The window starts at block 60.
    for (immutable, to, taken) in [
        (0, ours(90), true),
        (0, ours(89), true),
        (0, ours(60), true),
        (0, ours(59), false),
        (0, Wire::Origin, false),
        (50, ours(60), true),
        (50, ours(59), false),
        // Below the immutable tip, and not the intersection.
        (50, ours(49), false),
        // On our chain, but the peer never said that it has it.
        (0, ours(95), false),
        (0, foreign(90), false),
        (0, foreign(95), false),
        (0, foreign(200), false),
        (0, foreign(70), false),
    ] {
        for is_first in [true, false] {
            let case = format!("{immutable} immutable, to {to:?}, first: {is_first}");
            let mut us = Us::new(100, immutable, (100, hash(0, 100)));
            let mut peer = us.follow();
            peer.offer().await;
            peer.found(ours(90), Wire::Specific(1_000, [0x77; 32]))
                .await;
            if !is_first {
                peer.roll_back(ours(90)).await;
                let b91 = peer
                    .header_in_slot(91, 101, Some(*hash(0, 90).as_bytes()))
                    .await;
                let b92 = peer.header_in_slot(92, 102, Some(b91)).await;
                // To a header of its own, and on from there.
                peer.roll_back(Wire::Specific(101, b91)).await;
                peer.header_in_slot(92, 103, Some(b91)).await;
                // The header that is gone is no point of its chain any more.
                if to == foreign(200) {
                    peer.roll_back(Wire::Specific(102, b92)).await;
                }
            }
            peer.roll_back(to.clone()).await;
            let (slot, parent) = slot_and_hash(&to);
            let next = (slot + 1).max(300);
            peer.header_in_slot(slot + 1, next, Some(parent)).await;
            if taken {
                assert!(us.goes_on().await, "{case}");
                assert_eq!(candidate_of(&us.lc, peer_addr()).await.1, 1, "{case}");
                continue;
            }
            let done = peer.answer_all(ours(90)).await;
            assert_eq!((us.ended().await, done), (past.clone(), true), "{case}");
            assert!(!has_candidate(&us.lc, peer_addr()).await, "{case}");
        }
    }
}

/// Agree on our tip, take a header of the peer, and let it roll back to `to`. In the
/// session our blocks up to `immutable` become immutable.
async fn end_by_rolling_back(us: &mut Us, addr: SocketAddr, to: Wire, immutable: Option<u64>) {
    let mut peer = us.follow_at(addr);
    peer.offer().await;
    if let Some(n) = immutable {
        us.make_immutable(n).await;
    }
    peer.found(ours(100), Wire::Specific(1_000, [0x77; 32]))
        .await;
    peer.roll_back(ours(100)).await;
    peer.header_in_slot(101, 101, Some(*hash(0, 100).as_bytes()))
        .await;
    peer.roll_back(to.clone()).await;
    let done = peer.answer_all(ours(100)).await;
    let past = Ok(ChainSyncClientResult::RolledBackPastIntersection);
    assert_eq!((us.ended().await, done), (past, true), "{to:?}");
}

/// What an operator sees who is on the wrong chain: one warning for each session that
/// ended because the peer's chain is not ours, with our immutable tip and the peer's
/// tip. One plain line when the peer says that it is behind us, as one that is still
/// syncing does, and none when it did nothing but wait for us.
#[tokio::test]
async fn each_peer_on_another_chain_is_one_warning_with_both_tips() {
    let _one = one_log_test_at_a_time().await;
    let (logs, _guard) = capture_logs();
    // We offer our blocks from 60 on.
    let mut us = Us::new(100, 50, (100, hash(0, 100)));
    let addr = |i: usize| SocketAddr::from(([192, 0, 2, 100 + i as u8], 3001));
    let lines_of = |addr: SocketAddr, immutable: u64, tip: u64| {
        let mut lines = logs.lines_with(&format!("peer_addr={addr} "));
        lines.retain(|l| l.contains("no longer following"));
        for line in &lines {
            for part in [
                format!(
                    "our_immutable_tip={} ",
                    point((immutable, hash(0, immutable)))
                ),
                format!("our_tip_block=100 peer_tip_slot={tip} peer_tip_block={tip} "),
            ] {
                assert!(format!("{line} ").contains(&part), "no {part} in {line}");
            }
        }
        let count = |level| lines.iter().filter(|l| l.contains(level)).count();
        [count(" WARN "), count(" INFO ")]
    };

    let foreign = |slot: u64| Wire::Specific(slot, [0xAB; 32]);
    // Points that the peer made up or never said that it has.
    let points = [foreign(70), foreign(79), foreign(1), ours(59), Wire::Origin];
    for (i, to) in points.into_iter().enumerate() {
        end_by_rolling_back(&mut us, addr(i), to.clone(), None).await;
        assert_eq!(lines_of(addr(i), 50, 1_000), [1, 0], "{to:?}");
    }
    // One of its chain, which our immutable tip has passed since.
    end_by_rolling_back(&mut us, addr(5), ours(70), Some(80)).await;
    assert_eq!(lines_of(addr(5), 80, 1_000), [1, 0]);

    // `ForkTooDeep`.
    let deep = Ok(ChainSyncClientResult::ForkTooDeep);
    for (i, tip, lines) in [
        (10, 1_000, [1, 0]),
        (12, 100, [1, 0]),
        (13, 99, [0, 1]),
        (14, 30, [0, 1]),
    ] {
        let mut peer = us.follow_at(addr(i));
        peer.offer().await;
        peer.send(ChainSyncMessage::MsgIntersectNotFound {
            tip_slot: tip,
            tip_hash: [0x77; 32],
            tip_block_number: tip,
        })
        .await;
        assert_eq!(us.ended().await, deep);
        assert_eq!(lines_of(addr(i), 80, tip), lines, "tip {tip}");
    }

    // Our immutable tip passes the intersection: the peer is on our chain, and its
    // next header has us look for a new one. No line says that we stop following it.
    let mut peer = us.follow_at(addr(11));
    peer.offer().await;
    peer.found(ours(85), Wire::Specific(1_000, [0x77; 32]))
        .await;
    peer.requested().await;
    us.make_immutable(90).await;
    peer.roll_back(ours(85)).await;
    assert!(us.goes_on().await);
    assert_eq!(lines_of(addr(11), 90, 1_000), [0, 0]);

    // The first rollback goes further back than the intersection, which is allowed, but
    // to a block that our immutable tip has passed.
    let mut peer = us.follow_at(addr(15));
    peer.offer().await;
    peer.found(ours(95), Wire::Specific(1_000, [0x77; 32]))
        .await;
    peer.requested().await;
    us.make_immutable(93).await;
    peer.roll_back(ours(92)).await;
    let done = peer.answer_all(ours(92)).await;
    let past = Ok(ChainSyncClientResult::RolledBackPastIntersection);
    assert_eq!((us.ended().await, done), (past, true));
    assert_eq!(lines_of(addr(15), 93, 1_000), [1, 0]);

    let metrics = metrics_of(&us.lc).to_prometheus();
    for (reason, count) in [
        ("asked_to_terminate", 0),
        ("fork_too_deep", 4),
        ("no_more_intersection", 0),
        ("rolled_back_past_intersection", 7),
        ("own_chain_stalled", 0),
    ] {
        let line =
            format!("dugite_chainsync_sessions_ended_total{{reason=\"{reason}\"}} {count}\n");
        assert!(metrics.contains(&line), "{line}");
    }
}

/// Each way a session ends without a failure has a count of its own.
#[test]
fn every_end_of_a_session_is_counted() {
    use ChainSyncClientResult::*;
    let ends = [
        AskedToTerminate,
        ForkTooDeep,
        NoMoreIntersection,
        RolledBackPastIntersection,
        OwnChainStalled,
    ];
    let metrics = crate::metrics::NodeMetrics::new();
    for (n, end) in ends.into_iter().enumerate() {
        for _ in 0..=n {
            metrics.record_chainsync_session_ended(end);
        }
    }
    for (n, end) in ends.into_iter().enumerate() {
        assert_eq!(metrics.chainsync_sessions_ended(end), n as u64 + 1);
    }
}

/// One louder line when for minutes no peer has had any of our last k blocks, and none
/// while one peer has. A peer that is asked and does not answer shares nothing yet.
#[tokio::test]
async fn a_node_that_no_peer_shares_a_chain_with_says_so() {
    let _one = one_log_test_at_a_time().await;
    let (logs, _guard) = capture_logs();
    let mut us = Us::new(100, 80, (100, hash(0, 100)));
    let start = Instant::now();
    let after = |minutes: u64| start + Duration::from_secs(60 * minutes);
    let said = || {
        logs.lines_with("No peer has any of our last k blocks")
            .len()
    };
    let mut silent = us.follow_at("192.0.2.18:3001".parse().unwrap());
    silent.offer().await;
    for minutes in [0, 2, 4] {
        let mut peer = us.follow();
        let offer = peer.offer().await;
        assert_eq!(peer.answer(&offer, 30).await, None);
        assert_eq!(us.ended().await, Ok(ChainSyncClientResult::ForkTooDeep));
        us.lc
            .notice_if_no_peer_shares_our_chain(after(minutes))
            .await;
        assert_eq!(said(), 0);
    }
    let mut peer = us.follow();
    let offer = peer.offer().await;
    for minutes in [5, 6] {
        us.lc
            .notice_if_no_peer_shares_our_chain(after(minutes))
            .await;
        assert_eq!(said(), 1, "once in five minutes");
    }
    let line = &logs.lines_with("No peer has any of our last k blocks")[0];
    for part in [
        "ERROR".to_string(),
        "sessions=3 minutes=5 ".to_string(),
        format!("our_tip={} ", point((100, hash(0, 100)))),
        format!("our_immutable_tip={} ", point((80, hash(0, 80)))),
        "highest_peer_tip_slot=30".to_string(),
    ] {
        assert!(line.contains(&part), "no {part} in {line}");
    }

    assert!(us.goes_on().await, "both peers are still being asked");

    // The last peer has our chain. That is enough, though others still have not.
    peer.answer(&offer, 100).await;
    peer.requested().await;
    for minutes in [10, 12, 14, 16, 18, 20] {
        let mut other = us.follow_at("192.0.2.19:3001".parse().unwrap());
        let offer = other.offer().await;
        assert_eq!(other.answer(&offer, 30).await, None);
        assert_eq!(us.ended().await, Ok(ChainSyncClientResult::ForkTooDeep));
        us.lc
            .notice_if_no_peer_shares_our_chain(after(minutes))
            .await;
    }
    assert_eq!(said(), 1);
}

/// `UnexpectedSlotNo`: a header is in a later slot than the one before it, be that
/// the intersection or a header.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_in_no_later_slot_ends_the_session() {
    for (first, slot) in [(true, 100), (true, 7), (false, 105), (false, 101)] {
        let mut us = Us::new(100, 50, (100, hash(0, 100)));
        let mut peer = us.follow();
        peer.offer().await;
        peer.found(ours(100), ours(100)).await;
        peer.requested().await;
        peer.roll_back(ours(100)).await;
        let mut parent = *hash(0, 100).as_bytes();
        let mut n = 101;
        if !first {
            parent = peer.header_in_slot(101, 105, Some(parent)).await;
            n = 102;
            assert!(us.goes_on().await);
        }
        peer.header_in_slot(n, slot, Some(parent)).await;
        let end = us.ended().await;
        assert!(end.is_err(), "{slot}: {end:?}");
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
    assert!(end.is_err(), "{end:?}");
}

// ── Two nodes ───────────────────────────────────────────────────────────────

const PV: u64 = 10;
const MAGIC: u64 = 764_824_073;

/// A node with its connections, and the blocks it has downloaded.
struct Side {
    h: Harness,
    lc: ConnectionLifecycleManager,
    failures: mpsc::Receiver<(SocketAddr, PeerFailureKind)>,
    fetched: mpsc::Receiver<super::forge_task::ToApply>,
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
            self.h.node.apply_fetched_block(fetched.fetched()).await;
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
        .await
        .unwrap();
    b.lc.register_inbound_connection(to_a, accepted, 1.0, &mut b.pm)
        .await
        .unwrap();
    a.lc.promote_to_hot(to_b, &mut a.pm).await.unwrap();
    b.lc.promote_to_warm(to_a, &mut b.pm).await.unwrap();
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

/// A ledger ahead of the store, as no start leaves it, and with the header state of its own
/// tip only. The offer is the tip of the store, so the peer sends headers that nothing can
/// judge. None is taken in unjudged, and the peer is not at fault. That the session ends
/// after 300 s: `a_wait_for_our_own_state_ends_when_our_chain_stands_still`.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_taken_unjudged_into_a_store_behind_the_ledger() {
    const LEDGER: usize = 6;
    for stored in [3, 0] {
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
        let restarted = super::header_wait_tests::restarted_ledger(&a.h).await;
        a.h.node.header_shadow.publish(&restarted);

        // A store that ends at block `stored`.
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();
        for (n, (cbor, (slot, h), prev)) in chain.iter().enumerate().take(stored) {
            db.add_block(*h, SlotNo(*slot), BlockNo(n as u64), *prev, cbor.clone())
                .unwrap();
        }
        let store_tip = match stored {
            0 => Point::Origin,
            n => point(chain[n - 1].1),
        };
        db.shown();
        *a.h.node.chain_db.write().await = db;
        a.h.node
            .chain_fragment
            .write()
            .await
            .rollback_to(&store_tip);
        let tips = [ledger_tip, store_tip];
        assert_eq!(a.tips().await, tips, "test setup");

        let (to_b, _) = connect(&mut a, &mut b).await;
        let start = Instant::now();
        while !has_candidate(&a.lc, to_b).await {
            assert!(start.elapsed() < Duration::from_secs(20), "no session");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(a.fetched.try_recv().is_err(), "a block was fetched");
        assert_eq!(
            candidate_of(&a.lc, to_b).await.1,
            0,
            "a header was taken in"
        );
        assert_eq!(a.tips().await, tips);
        a.assert_follows(to_b);
    }
}

/// A peer of a running node, played by hand on an accepted connection. It agrees on
/// the node's tip `tip`. With `back_to` it rolls back to that point, for the whole
/// session, after it has met the test twice at the barrier; without, it has nothing new. Returns once the session has ended, or after
/// the first request that has to wait.
async fn play_server(
    listener: tokio::net::TcpListener,
    magic: u64,
    tip: Wire,
    back_to: Option<(Wire, Arc<Barrier>)>,
) -> (PeerConnection, MuxChannel) {
    let (stream, addr) = listener.accept().await.unwrap();
    let conn = PeerConnection::accept(stream, addr, magic, false, false).await;
    let mut conn = conn.unwrap();
    let mut channel = conn.chainsync_server_channel.take().unwrap();
    let (tip_slot, tip_hash, tip_block_number) = (1_000_000, [0x77; 32], 1_000_000);
    let mut to = tip.clone();
    let mut asked = 0;
    loop {
        let message = channel.recv().await.expect("the node is up");
        let reply = match decode_message(&message).unwrap() {
            ChainSyncMessage::MsgFindIntersect(points) => {
                assert_eq!(points[0], tip);
                ChainSyncMessage::MsgIntersectFound {
                    point: tip.clone(),
                    tip_slot,
                    tip_hash,
                    tip_block_number,
                }
            }
            ChainSyncMessage::MsgRequestNext if asked == 1 && back_to.is_none() => {
                ChainSyncMessage::MsgAwaitReply
            }
            ChainSyncMessage::MsgRequestNext => {
                if let (1, Some((point, meet))) = (asked, &back_to) {
                    meet.wait().await;
                    meet.wait().await;
                    to = point.clone();
                }
                let point = to.clone();
                asked += 1;
                ChainSyncMessage::MsgRollBackward {
                    point,
                    tip_slot,
                    tip_hash,
                    tip_block_number,
                }
            }
            ChainSyncMessage::MsgDone => return (conn, channel),
            other => panic!("{other:?}"),
        };
        let waits = matches!(reply, ChainSyncMessage::MsgAwaitReply);
        channel.send(encode_message(&reply)).await.unwrap();
        if waits {
            return (conn, channel);
        }
    }
}

/// Five peers of a running node roll back to an old block of our chain, below our
/// immutable tip, as anyone can who knows the chain. Each loses its session, and no
/// more: the connections stay, a sixth peer is followed, and the node runs on.
/// cardano-node: `RolledBackPastIntersection` ends that one client.
///
/// The block is one that we never offered.
#[test]
fn peers_that_roll_back_below_our_immutable_tip_do_not_stop_the_node() {
    five_peers_roll_back("rollbacks_below_the_immutable_tip", 6, 6, 3);
}

/// The same with a block that we offered, and that our immutable tip has passed since:
/// it is on the chain of each peer.
#[test]
fn peers_that_roll_back_to_a_block_that_became_immutable_do_not_stop_the_node() {
    five_peers_roll_back("rollbacks_to_a_new_immutable_block", 3, 8, 5);
}

/// Our node has nine blocks, `immutable` of them in the ImmutableDB, and `then` once the
/// five peers have agreed on our tip. After that they roll back to block `back_to`.
fn five_peers_roll_back(name: &'static str, immutable: usize, then: u64, back_to: usize) {
    with_hang_guard(name, move || async move {
        const BLOCKS: u64 = 9;
        let mut h = Harness::new_with(PV, K, dugite_storage::StorageConfig::default()).await;
        let mut chain: Vec<(Vec<u8>, (u64, Hash32), Hash32)> = Vec::new();
        let mut tip = (0, Hash32::ZERO);
        for position in 1..=BLOCKS {
            let (from, to) = (tip.0 + 1, tip.0 + 90);
            let (slot, cbor) = h
                .honest_leader_block(Era::Conway, PV, from, to, position, tip.1)
                .await;
            let new = (slot, *h.deliver(&cbor).await.hash());
            chain.push((cbor, new, tip.1));
            tip = new;
        }

        // The same chain with its first blocks in the ImmutableDB, as after an import.
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();
        let batch: Vec<_> = chain[..immutable]
            .iter()
            .zip(1..)
            .map(|((cbor, (slot, h), _), n)| (SlotNo(*slot), h, BlockNo(n), cbor.as_slice(), false))
            .collect();
        db.put_blocks_batch(&batch).unwrap();
        for ((cbor, (slot, h), prev), n) in chain.iter().zip(1..).skip(immutable) {
            db.add_block(*h, SlotNo(*slot), BlockNo(n), *prev, cbor.clone())
                .unwrap();
        }
        db.shown();
        *h.node.chain_db.write().await = db;

        let mut listeners = Vec::new();
        let mut access_points = Vec::new();
        for _ in 0..6 {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            access_points.push(format!(r#"{{ "address": "127.0.0.1", "port": {port} }}"#));
            listeners.push(listener);
        }
        let path = h.dir.path().join("topology.json");
        let topology = format!(
            r#"{{ "localRoots": [ {{ "accessPoints": [ {} ], "advertise": false, "hotValency": 6, "warmValency": 6 }} ], "publicRoots": [], "useLedgerAfterSlot": -1 }}"#,
            access_points.join(", ")
        );
        std::fs::write(&path, topology).unwrap();
        h.node.topology = crate::topology::Topology::load(&path).unwrap();
        h.node.topology_path = path;
        let (clock, _) = counted_clock(&h, tip.0 + 1, 50).await;
        h.node.slot_clock_now_for_test = Some(clock);

        let magic = h.node.network_magic;
        let wire = |(slot, hash): (u64, Hash32)| Wire::Specific(slot, *hash.as_bytes());
        let (tip, old) = (wire(tip), wire(chain[back_to - 1].1));
        let metrics = h.node.metrics.clone();
        let (chain_db, meet) = (h.node.chain_db.clone(), Arc::new(Barrier::new(6)));
        let new_immutable = point(chain[then as usize - 1].1);
        let peers = async {
            let good = listeners.pop().unwrap();
            let good = tokio::spawn(play_server(good, magic, tip.clone(), None));
            let mut sessions = Vec::new();
            for listener in listeners {
                let server = play_server(
                    listener,
                    magic,
                    tip.clone(),
                    Some((old.clone(), meet.clone())),
                );
                sessions.push(tokio::spawn(server));
            }
            meet.wait().await;
            {
                let mut db = chain_db.write().await;
                db.shown()
                    .flush_to_immutable_batch_retain(BLOCKS - then, BLOCKS)
                    .unwrap();
                assert_eq!(db.get_immutable_tip_point(), Some(new_immutable));
            }
            meet.wait().await;
            let mut ended = Vec::new();
            for session in sessions {
                ended.push(session.await.unwrap());
            }
            let (good, mut its_channel) = good.await.unwrap();
            // More than two rounds of the governor, which come every two seconds.
            let more = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let message = its_channel.recv().await.expect("the node is up");
                    // The client asks for more headers ahead of time.
                    match decode_message(&message).unwrap() {
                        ChainSyncMessage::MsgRequestNext => {}
                        other => return other,
                    }
                }
            });
            let more = more.await;
            assert!(more.is_err(), "the good peer's session has ended: {more:?}");
            assert!(good.is_alive());
            for (conn, _) in &ended {
                assert!(conn.is_alive(), "only the session ends");
            }
            let past = ChainSyncClientResult::RolledBackPastIntersection;
            assert_eq!(metrics.chainsync_sessions_ended(past), 5);
        };
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = peers => {}
        }
    });
}
