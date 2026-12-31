//! BlockFetch asks a peer only for a chain that is better than ours.
//!
//! cardano-node drops every candidate that chain selection would not prefer over
//! the current chain before it asks for a block (ouroboros-network 2.1.1.0
//! `BlockFetch/Decision.hs` L405, `filterPlausibleCandidates`;
//! ouroboros-consensus 5.5.0.0 `BlockFetch/ClientInterface.hs`,
//! `plausibleCandidateChain`). These tests run the node's own ChainSync and
//! BlockFetch clients against a remote over TCP whose answers the test plays.

use super::connection_lifecycle::tests::{lifecycle_on, set_fetched_blocks_tx};
use super::connection_lifecycle::{ConnectionLifecycleManager, FetchedBlock, PeerFailureKind};
use super::networking::{NodePeerManager, PeerManagerConfig};
use super::peer_connection::PeerConnection;
use crate::genesis_peer_state::PeerStateRegistry;
use dugite_consensus::SelectView;
use dugite_network::codec::Point;
use dugite_network::peer::manager::PeerSource;
use dugite_network::protocol::{blockfetch, chainsync};
use dugite_network::MuxChannel;
use dugite_primitives::block::{
    Block, BlockHeader, HeaderProtocol, OperationalCert, ProtocolVersion, Tip, VrfOutput,
};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_storage::chain_sel_queue::ChainSelHandle;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, RwLock};

const MAGIC: u64 = 764_824_073;
const K: u64 = 40;
/// Our chain: blocks 1..=10, block `n` in slot `20 n`.
const OUR_LEN: u64 = 10;
/// The pool and the VRF output byte of all our blocks.
const OUR_POOL: u8 = 1;
const OUR_VRF: u8 = 0x80;
/// The fetch worker looks every 10 ms.
const QUIET: Duration = Duration::from_millis(1_000);
const SOON: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub(super) struct TestBlock {
    pub(super) header: BlockHeader,
    pub(super) cbor: Vec<u8>,
    /// `[era, #6.24(header)]`, as ChainSync carries it.
    pub(super) wire_header: Vec<u8>,
}

impl TestBlock {
    pub(super) fn hash(&self) -> Hash32 {
        self.header.header_hash
    }
    fn slot(&self) -> u64 {
        self.header.slot.0
    }
    fn number(&self) -> u64 {
        self.header.block_number.0
    }
    fn point(&self) -> Point {
        Point::Specific(self.slot(), *self.hash().as_bytes())
    }
    pub(super) fn view(&self) -> SelectView {
        SelectView::of_header(Era::Babbage, &self.header, false)
    }
}

/// How a block ties with another one.
#[derive(Clone, Copy)]
pub(super) struct Leader {
    pub(super) pool: u8,
    pub(super) opcert: u64,
    pub(super) vrf: u8,
    /// Any value: makes another block of the same leader and slot.
    pub(super) salt: u16,
}

pub(super) const US: Leader = Leader {
    pool: OUR_POOL,
    opcert: 5,
    vrf: OUR_VRF,
    salt: 0,
};

/// A Babbage block: it decodes, and its header is not validated on arrival.
pub(super) fn block(number: u64, slot: u64, prev: Hash32, by: Leader) -> TestBlock {
    let mut proof = vec![4; 80];
    proof[..2].copy_from_slice(&by.salt.to_be_bytes());
    let header = BlockHeader {
        header_hash: Hash32::ZERO,
        prev_hash: prev,
        issuer_vkey: vec![by.pool; 32],
        vrf_vkey: vec![2; 32],
        vrf_result: VrfOutput {
            output: vec![by.vrf; 64],
            proof,
        },
        block_number: BlockNo(number),
        slot: SlotNo(slot),
        epoch_nonce: Hash32::ZERO,
        body_size: 4,
        // Four empty segments, as `encode_block` writes them.
        body_hash: dugite_consensus::praos::compute_block_body_hash(&[
            &[0x80],
            &[0x80],
            &[0xa0],
            &[0x80],
        ]),
        operational_cert: OperationalCert {
            hot_vkey: vec![5; 32],
            sequence_number: by.opcert,
            kes_period: 0,
            sigma: vec![6; 64],
        },
        protocol_version: ProtocolVersion { major: 8, minor: 0 },
        kes_signature: Vec::new(),
        nonce_vrf_output: Vec::new(),
        nonce_vrf_proof: Vec::new(),
        header_protocol: HeaderProtocol::Praos,
        leios: None,
    };
    let cbor = dugite_serialization::encode_block(
        &Block {
            header,
            transactions: Vec::new(),
            era: Era::Babbage,
            raw_cbor: None,
            byron: None,
            dijkstra: None,
        },
        &[7; 448],
    );
    let header = dugite_serialization::decode_block_with_byron_epoch_length(&cbor, 21_600)
        .expect("the test block decodes")
        .header;
    let mut d = minicbor::Decoder::new(&cbor);
    d.array().unwrap();
    d.u64().unwrap();
    d.array().unwrap();
    let start = d.position();
    d.skip().unwrap();
    let mut wire_header = Vec::new();
    let mut e = minicbor::Encoder::new(&mut wire_header);
    e.array(2).unwrap().u64(5).unwrap();
    e.tag(minicbor::data::Tag::new(24)).unwrap();
    e.bytes(&cbor[start..d.position()]).unwrap();
    TestBlock {
        header,
        cbor,
        wire_header,
    }
}

/// `len` blocks on top of `parent`, 20 slots apart.
fn chain(parent: Option<&TestBlock>, len: u64, by: Leader) -> Vec<TestBlock> {
    let mut out: Vec<TestBlock> = Vec::new();
    for _ in 0..len {
        let (number, slot, prev) = match out.last().or(parent) {
            Some(p) => (p.number() + 1, p.slot() + 20, p.hash()),
            None => (1, 20, Hash32::ZERO),
        };
        out.push(block(number, slot, prev, by));
    }
    out
}

/// The node's side, and the remote's responder ends.
struct Net {
    _lc: ConnectionLifecycleManager,
    _failures: mpsc::Receiver<(SocketAddr, PeerFailureKind)>,
    _pm: NodePeerManager,
    _conn: PeerConnection,
    _db: tempfile::TempDir,
    addr: SocketAddr,
    registry: Arc<PeerStateRegistry>,
    chain_db: Arc<dugite_storage::SharedChainDb>,
    selection: ChainSelHandle,
    fetched: mpsc::Receiver<super::forge_task::ToApply>,
    chainsync: MuxChannel,
    blockfetch: MuxChannel,
    ours: Vec<TestBlock>,
}

impl Net {
    /// Our chain, and a hot peer that agrees on our block `intersection`.
    async fn new(intersection: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut db = dugite_storage::ChainDB::open(dir.path()).unwrap();
        let ours = chain(None, OUR_LEN, US);
        for b in &ours {
            assert!(db
                .add_block_with_view(
                    b.hash(),
                    b.header.slot,
                    b.header.block_number,
                    b.header.prev_hash,
                    b.cbor.clone(),
                    b.view(),
                )
                .unwrap());
        }
        db.shown();
        let mut ledger = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        let tip = ours.last().unwrap();
        ledger.tip = Tip {
            point: dugite_primitives::block::Point::Specific(tip.header.slot, tip.hash()),
            block_number: tip.header.block_number,
        };
        let chain_db = Arc::new(dugite_storage::SharedChainDb::new(db));
        let registry = PeerStateRegistry::new();
        let (mut lc, failures) = lifecycle_on(
            chain_db.clone(),
            Arc::new(RwLock::new(ledger)),
            registry.clone(),
            K,
        );
        let (fetched_tx, fetched) = mpsc::channel(1_000);
        set_fetched_blocks_tx(&mut lc, fetched_tx);
        let (selection, runner) = ChainSelHandle::new(chain_db.clone());
        tokio::spawn(runner);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = async {
            let (stream, peer) = listener.accept().await.unwrap();
            PeerConnection::accept(stream, peer, MAGIC, false, false)
                .await
                .unwrap()
        };
        let (dialled, mut conn) = tokio::join!(
            PeerConnection::connect(addr, MAGIC, false, false, None, None),
            accept
        );
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        pm.inner.add_peer(addr, PeerSource::Ledger);
        lc.register_warm_connection(addr, dialled.unwrap(), 1.0, &mut pm)
            .await
            .unwrap();
        lc.promote_to_hot(addr, &mut pm).await.unwrap();

        let mut net = Self {
            chainsync: conn.chainsync_server_channel.take().unwrap(),
            blockfetch: conn.blockfetch_server_channel.take().unwrap(),
            _lc: lc,
            _failures: failures,
            _pm: pm,
            _conn: conn,
            _db: dir,
            addr,
            registry,
            chain_db,
            selection,
            fetched,
            ours,
        };
        let find = tokio::time::timeout(SOON, net.chainsync.recv())
            .await
            .expect("MsgFindIntersect in time")
            .unwrap();
        assert!(matches!(
            chainsync::decode_message(&find).unwrap(),
            chainsync::ChainSyncMessage::MsgFindIntersect(_)
        ));
        let at = net.ours[intersection as usize - 1].clone();
        net.tell(&chainsync::ChainSyncMessage::MsgIntersectFound {
            point: at.point(),
            tip_slot: at.slot(),
            tip_hash: *at.hash().as_bytes(),
            tip_block_number: at.number(),
        })
        .await;
        net.roll_back(&at).await;
        net
    }

    async fn tell(&mut self, msg: &chainsync::ChainSyncMessage) {
        self.chainsync
            .send(chainsync::encode_message(msg))
            .await
            .unwrap();
    }

    /// Wait until the node knows that the peer's chain ends with `head`.
    async fn peer_chain_ends_with(&self, head: &TestBlock) {
        let want = (head.slot(), *head.hash().as_bytes());
        tokio::time::timeout(SOON, async {
            loop {
                if let Some(state) = self.registry.get(&self.addr) {
                    let crate::genesis_peer_state::FragAnchor::Point(slot, hash) =
                        state.fragment_snapshot().head()
                    else {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                        continue;
                    };
                    if (slot, hash) == want {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the node follows the peer's chain");
    }

    async fn roll_back(&mut self, to: &TestBlock) {
        self.tell(&chainsync::ChainSyncMessage::MsgRollBackward {
            point: to.point(),
            tip_slot: to.slot(),
            tip_hash: *to.hash().as_bytes(),
            tip_block_number: to.number(),
        })
        .await;
        self.peer_chain_ends_with(to).await;
    }

    async fn announce(&mut self, b: &TestBlock) {
        self.tell(&chainsync::ChainSyncMessage::MsgRollForward {
            header: b.wire_header.clone(),
            tip_slot: b.slot(),
            tip_hash: *b.hash().as_bytes(),
            tip_block_number: b.number(),
        })
        .await;
        self.peer_chain_ends_with(b).await;
    }

    /// The next range the node asks for, `None` if it asks for none within `limit`.
    async fn asked_for(&mut self, limit: Duration) -> Option<(Point, Point)> {
        let data = tokio::time::timeout(limit, self.blockfetch.recv())
            .await
            .ok()?
            .expect("an open connection");
        match blockfetch::decode_message(&data).unwrap() {
            blockfetch::BlockFetchMessage::MsgRequestRange { from, to } => Some((from, to)),
            other => panic!("not a request: {other:?}"),
        }
    }

    /// Answer the request with `blocks`; what the node's run loop gets.
    async fn serve(&mut self, blocks: &[TestBlock]) -> Vec<FetchedBlock> {
        use blockfetch::BlockFetchMessage::{MsgBatchDone, MsgBlock, MsgStartBatch};
        let mut out = vec![MsgStartBatch];
        out.extend(blocks.iter().map(|b| MsgBlock(b.cbor.clone())));
        out.push(MsgBatchDone);
        for msg in out {
            self.blockfetch
                .send(blockfetch::encode_message(&msg))
                .await
                .unwrap();
        }
        let mut arrived = Vec::new();
        for b in blocks {
            let got = tokio::time::timeout(SOON, self.fetched.recv())
                .await
                .expect("the block arrives")
                .unwrap()
                .fetched();
            assert_eq!(*got.block.hash(), b.hash());
            arrived.push(got);
        }
        arrived
    }

    /// Give a block to chain selection, as the node does.
    async fn select(&self, b: &TestBlock) {
        self.selection
            .submit_block_with_view(
                b.hash(),
                b.header.slot,
                b.header.block_number,
                b.header.prev_hash,
                b.cbor.clone(),
                b.view(),
            )
            .await
            .expect("chain selection answers");
    }

    async fn serve_and_select(&mut self, blocks: &[TestBlock]) {
        for (b, got) in blocks.iter().zip(self.serve(blocks).await) {
            self.selection
                .submit_block_with_view(
                    b.hash(),
                    got.block.slot(),
                    got.block.block_number(),
                    *got.block.prev_hash(),
                    b.cbor.clone(),
                    SelectView::of_block(&got.block),
                )
                .await
                .expect("chain selection answers");
            self.chain_db.write().await.shown();
        }
    }

    /// The block is no longer in our store.
    async fn lose(&self, b: &TestBlock) {
        let mut db = self.chain_db.write().await;
        assert!(db.has_block(&b.hash()));
        db.remove_volatile_block(&b.hash());
        assert!(!db.has_block(&b.hash()));
    }

    async fn our_tip(&self) -> Hash32 {
        self.chain_db.read().await.get_tip_info().unwrap().1
    }
}

/// A pool signs block after block for one slot, as long as our chain and not
/// better: the same leader as our tip, or one that loses the tiebreak. None is
/// asked for.
#[tokio::test(flavor = "multi_thread")]
async fn many_blocks_for_one_slot_that_do_not_win_are_not_fetched() {
    let mut net = Net::new(OUR_LEN - 1).await;
    let fork = net.ours[OUR_LEN as usize - 2].clone();
    let tip = net.ours[OUR_LEN as usize - 1].clone();
    for salt in 1..=100u16 {
        let by = if salt % 2 == 0 {
            Leader { salt, ..US }
        } else {
            Leader {
                pool: 9,
                vrf: OUR_VRF + 1,
                salt,
                ..US
            }
        };
        let b = block(OUR_LEN, tip.slot(), fork.hash(), by);
        assert_ne!(b.hash(), tip.hash());
        net.announce(&b).await;
        net.roll_back(&fork).await;
    }
    // The last one stays announced.
    let last = block(OUR_LEN, tip.slot(), fork.hash(), Leader { salt: 999, ..US });
    net.announce(&last).await;
    assert_eq!(net.asked_for(QUIET).await, None);
    assert_eq!(net.our_tip().await, tip.hash());
}

/// A block as high as our tip is fetched when it wins the tiebreak: a lower VRF
/// output, or a higher operational certificate counter of the same leader.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_that_wins_the_tiebreak_is_fetched() {
    for by in [
        Leader {
            pool: 9,
            vrf: OUR_VRF - 1,
            ..US
        },
        Leader { opcert: 6, ..US },
    ] {
        let mut net = Net::new(OUR_LEN - 1).await;
        let fork = net.ours[OUR_LEN as usize - 2].clone();
        let b = block(OUR_LEN, fork.slot() + 20, fork.hash(), by);
        net.announce(&b).await;
        assert_eq!(net.asked_for(SOON).await, Some((b.point(), b.point())));
        net.serve_and_select(std::slice::from_ref(&b)).await;
        assert_eq!(net.our_tip().await, b.hash(), "chain selection agrees");
    }
}

/// The peer rolls back below our tip and grows a fork. While the fork is not
/// better nothing is asked for; when it is longer than our chain, all of it is,
/// from the first block after the intersection, and it becomes our chain.
#[tokio::test(flavor = "multi_thread")]
async fn a_losing_fork_that_overtakes_is_fetched_whole_and_adopted() {
    let mut net = Net::new(OUR_LEN).await;
    let at = net.ours[1].clone();
    net.roll_back(&at).await;
    let worse = Leader {
        pool: 9,
        vrf: OUR_VRF + 1,
        ..US
    };
    // Blocks 3..=11: 3..=10 do not beat our chain.
    let fork = chain(Some(&at), 9, worse);
    let (winner, losing) = fork.split_last().unwrap();
    assert_eq!(losing.last().unwrap().number(), OUR_LEN);
    for b in losing {
        net.announce(b).await;
    }
    assert_eq!(net.asked_for(QUIET).await, None, "the fork is not better");

    net.announce(winner).await;
    assert_eq!(
        net.asked_for(SOON).await,
        Some((fork[0].point(), winner.point())),
        "the whole fork, with the blocks passed over before"
    );
    net.serve_and_select(&fork).await;
    assert_eq!(net.our_tip().await, winner.hash());
}

/// The peer goes on from our tip.
#[tokio::test(flavor = "multi_thread")]
async fn blocks_that_extend_our_chain_are_fetched() {
    let mut net = Net::new(OUR_LEN).await;
    let tip = net.ours[OUR_LEN as usize - 1].clone();
    let next = chain(Some(&tip), 1, US).remove(0);
    net.announce(&next).await;
    assert_eq!(
        net.asked_for(SOON).await,
        Some((next.point(), next.point()))
    );
    net.serve_and_select(std::slice::from_ref(&next)).await;
    assert_eq!(net.our_tip().await, next.hash());
}

/// The comparison is with the chain we have now: a fork that would have beaten
/// the one we had when the peer connected is not fetched.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_is_compared_with_the_chain_we_have_now() {
    let mut net = Net::new(OUR_LEN - 1).await;
    let fork = net.ours[OUR_LEN as usize - 2].clone();
    let tip = net.ours[OUR_LEN as usize - 1].clone();
    // Ours grows by two blocks from elsewhere.
    for b in chain(Some(&tip), 2, US) {
        net.selection
            .submit_block_with_view(
                b.hash(),
                b.header.slot,
                b.header.block_number,
                b.header.prev_hash,
                b.cbor.clone(),
                b.view(),
            )
            .await
            .unwrap();
        assert_eq!(net.our_tip().await, b.hash());
        net.chain_db.write().await.shown();
    }
    let worse = Leader {
        pool: 9,
        vrf: OUR_VRF + 1,
        ..US
    };
    for b in chain(Some(&fork), 2, worse) {
        net.announce(&b).await;
    }
    assert_eq!(net.asked_for(QUIET).await, None);
}

/// The peer's chain met ours at our tip, which we then left for another block of
/// the same height. The peer goes on from its own: its chain overtakes ours, and
/// we must follow, though the block where the two met is no longer on our chain.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_goes_on_from_the_tip_we_left_is_followed() {
    let mut net = Net::new(OUR_LEN).await;
    let old_tip = net.ours[OUR_LEN as usize - 1].clone();
    let fork = net.ours[OUR_LEN as usize - 2].clone();
    let sibling = block(
        OUR_LEN,
        old_tip.slot(),
        fork.hash(),
        Leader {
            pool: 9,
            vrf: OUR_VRF - 1,
            ..US
        },
    );
    net.selection
        .submit_block_with_view(
            sibling.hash(),
            sibling.header.slot,
            sibling.header.block_number,
            sibling.header.prev_hash,
            sibling.cbor.clone(),
            sibling.view(),
        )
        .await
        .unwrap();
    assert_eq!(net.our_tip().await, sibling.hash(), "we left the old tip");
    net.chain_db.write().await.shown();

    let next = chain(Some(&old_tip), 2, US);
    for b in &next {
        net.announce(b).await;
        assert_eq!(net.asked_for(SOON).await, Some((b.point(), b.point())));
        net.serve_and_select(std::slice::from_ref(b)).await;
        assert_eq!(net.our_tip().await, b.hash());
    }
}

/// Loses every tiebreak against ours.
const WORSE: Leader = Leader {
    pool: 9,
    opcert: 5,
    vrf: OUR_VRF + 1,
    salt: 0,
};

/// A block counts as fetched while it is stored or on its way to storage. One that was
/// stored and is gone is fetched again. One that we refused is left alone for a while.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetched_block_that_is_no_longer_stored_is_fetched_again() {
    let mut net = Net::new(OUR_LEN - 2).await;
    let fork = chain(Some(&net.ours[OUR_LEN as usize - 3].clone()), 3, WORSE);
    for b in &fork {
        net.announce(b).await;
    }
    let all = Some((fork[0].point(), fork[2].point()));
    assert_eq!(net.asked_for(SOON).await, all);
    let mut on_their_way = net.serve(&fork).await;
    assert_eq!(net.asked_for(QUIET).await, None, "all on their way");
    drop(on_their_way.remove(1));
    assert_eq!(net.asked_for(QUIET).await, None, "one refused");

    net.select(&fork[0]).await;
    drop(on_their_way.remove(0));
    assert_eq!(net.asked_for(QUIET).await, None, "one stored");
    net.lose(&fork[0]).await;
    let first = Some((fork[0].point(), fork[0].point()));
    assert_eq!(net.asked_for(SOON).await, first);
}

/// The parent of the peer's next blocks was stored when it was announced, and is gone
/// when they are to be fetched. All of them are fetched, and we adopt the peer's chain.
/// The peer need not announce the parent again.
#[tokio::test(flavor = "multi_thread")]
async fn a_parent_that_is_no_longer_stored_is_fetched_with_its_children() {
    let mut net = Net::new(OUR_LEN - 2).await;
    let at = net.ours[OUR_LEN as usize - 3].clone();
    let fork = chain(Some(&at), 3, WORSE);
    net.select(&fork[0]).await;
    net.announce(&fork[0]).await;
    net.announce(&fork[1]).await;
    net.lose(&fork[0]).await;
    net.announce(&fork[2]).await;
    let all = Some((fork[0].point(), fork[2].point()));
    assert_eq!(net.asked_for(SOON).await, all);
    net.serve_and_select(&fork).await;
    assert_eq!(net.our_tip().await, fork[2].hash());
}
