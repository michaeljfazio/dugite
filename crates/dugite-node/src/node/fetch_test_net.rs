//! A node with a chain of its own and one hot peer, over TCP: the node runs its
//! own ChainSync and BlockFetch clients, the test plays the peer's answers.

use super::connection_lifecycle::tests::{
    candidates_of, lifecycle_on, metrics_of, set_fetched_blocks_tx, Candidates,
};
use super::connection_lifecycle::{ConnectionLifecycleManager, PeerFailureKind};
use super::networking::{NodePeerManager, PeerManagerConfig};
use super::peer_connection::PeerConnection;
use crate::genesis_peer_state::PeerStateRegistry;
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
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, RwLock};

const MAGIC: u64 = 764_824_073;
const K: u64 = 40;
/// Our chain: blocks 1..=10, block `n` in slot `20 n`.
pub(super) const OUR_LEN: u64 = 10;
/// The pool and the VRF output byte of all our blocks.
pub(super) const OUR_POOL: u8 = 1;
pub(super) const OUR_VRF: u8 = 0x80;
pub(super) const SOON: Duration = Duration::from_secs(20);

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
    pub(super) fn slot(&self) -> u64 {
        self.header.slot.0
    }
    pub(super) fn number(&self) -> u64 {
        self.header.block_number.0
    }
    pub(super) fn point(&self) -> Point {
        Point::Specific(self.slot(), *self.hash().as_bytes())
    }
    pub(super) fn view(&self) -> dugite_consensus::SelectView {
        dugite_consensus::SelectView::of_header(Era::Babbage, &self.header, false)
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
pub(super) fn chain(parent: Option<&TestBlock>, len: u64, by: Leader) -> Vec<TestBlock> {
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
pub(super) struct Net {
    lc: ConnectionLifecycleManager,
    /// Nobody reads the reports; the channel stays open.
    _failures: mpsc::Receiver<(SocketAddr, PeerFailureKind)>,
    pm: NodePeerManager,
    conns: Vec<PeerConnection>,
    _db: tempfile::TempDir,
    pub(super) addr: SocketAddr,
    registry: Arc<PeerStateRegistry>,
    pub(super) fetched: mpsc::Receiver<super::forge_task::ToApply>,
    chainsync: MuxChannel,
    blockfetch: MuxChannel,
    pub(super) ours: Vec<TestBlock>,
}

/// The node dials a new peer and makes it hot.
pub(super) async fn dial(
    lc: &mut ConnectionLifecycleManager,
    pm: &mut NodePeerManager,
) -> (SocketAddr, PeerConnection) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept = async {
        let (stream, peer) = listener.accept().await.unwrap();
        PeerConnection::accept(stream, peer, MAGIC, false, false)
            .await
            .unwrap()
    };
    let (dialled, conn) = tokio::join!(
        PeerConnection::connect(addr, MAGIC, false, false, None, None),
        accept
    );
    pm.inner.add_peer(addr, PeerSource::Ledger);
    lc.register_warm_connection(addr, dialled.unwrap(), 1.0, pm)
        .await
        .unwrap();
    lc.promote_to_hot(addr, pm).await.unwrap();
    (addr, conn)
}

impl Net {
    /// Our chain, and a hot peer that agrees on our block `intersection`.
    pub(super) async fn new(intersection: u64) -> Self {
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

        let mut pm = NodePeerManager::new(PeerManagerConfig::default());
        let (addr, mut conn) = dial(&mut lc, &mut pm).await;
        let mut net = Self {
            chainsync: conn.chainsync_server_channel.take().unwrap(),
            blockfetch: conn.blockfetch_server_channel.take().unwrap(),
            lc,
            _failures: failures,
            pm,
            conns: vec![conn],
            _db: dir,
            addr,
            registry,
            fetched,
            ours,
        };
        net.agree_on(intersection).await;
        net
    }

    /// From here on the test plays another peer, which agrees on our block
    /// `intersection` too.
    pub(super) async fn next_peer(&mut self, intersection: u64) {
        let (addr, mut conn) = dial(&mut self.lc, &mut self.pm).await;
        self.addr = addr;
        self.chainsync = conn.chainsync_server_channel.take().unwrap();
        self.blockfetch = conn.blockfetch_server_channel.take().unwrap();
        self.conns.push(conn);
        self.agree_on(intersection).await;
    }

    async fn agree_on(&mut self, intersection: u64) {
        let find = tokio::time::timeout(SOON, self.chainsync.recv())
            .await
            .expect("MsgFindIntersect in time")
            .unwrap();
        assert!(matches!(
            chainsync::decode_message(&find).unwrap(),
            chainsync::ChainSyncMessage::MsgFindIntersect(_)
        ));
        let at = self.ours[intersection as usize - 1].clone();
        self.tell(&chainsync::ChainSyncMessage::MsgIntersectFound {
            point: at.point(),
            tip_slot: at.slot(),
            tip_hash: *at.hash().as_bytes(),
            tip_block_number: at.number(),
        })
        .await;
        self.roll_back(&at).await;
    }

    pub(super) async fn tell(&mut self, msg: &chainsync::ChainSyncMessage) {
        self.chainsync
            .send(chainsync::encode_message(msg))
            .await
            .unwrap();
    }

    /// Sweep the connections as `Node::run` does. Whether the peer's connection
    /// lives, and how many failures are counted for it.
    pub(super) async fn peer(&mut self) -> (bool, u32) {
        self.lc.cleanup_dead_connections(&mut self.pm).await;
        let failures = self.pm.inner.get_peer(&self.addr).unwrap().failure_count;
        (self.lc.has_connection(&self.addr), failures)
    }

    /// Wait until the node knows that the peer's chain ends with `head`.
    pub(super) async fn peer_chain_ends_with(&self, head: &TestBlock) {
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

    pub(super) async fn roll_back(&mut self, to: &TestBlock) {
        self.tell(&chainsync::ChainSyncMessage::MsgRollBackward {
            point: to.point(),
            tip_slot: to.slot(),
            tip_hash: *to.hash().as_bytes(),
            tip_block_number: to.number(),
        })
        .await;
        self.peer_chain_ends_with(to).await;
    }

    pub(super) async fn announce(&mut self, b: &TestBlock) {
        self.tell(&chainsync::ChainSyncMessage::MsgRollForward {
            header: b.wire_header.clone(),
            tip_slot: b.slot(),
            tip_hash: *b.hash().as_bytes(),
            tip_block_number: b.number(),
        })
        .await;
        self.peer_chain_ends_with(b).await;
    }

    /// The candidate chains, which BlockFetch takes its work from.
    pub(super) fn candidates(&self) -> Candidates {
        candidates_of(&self.lc)
    }

    pub(super) fn metrics(&self) -> Arc<crate::metrics::NodeMetrics> {
        metrics_of(&self.lc)
    }

    /// The peer's chain as the node knows it. It can be read after the session too.
    pub(super) fn peer_state(&self) -> Arc<crate::genesis_peer_state::PeerChainState> {
        self.registry.get(&self.addr).expect("a session")
    }

    /// The ranges the node has asked for and the test has not read, up to the end of
    /// the connection.
    pub(super) async fn asked_for_until_closed(&mut self) -> Vec<(Point, Point)> {
        let mut ranges = Vec::new();
        // The channel itself does not end with the connection: the `MuxHandle` in the
        // peer's `PeerConnection` keeps its sender. The peer's mux ends when the node has
        // closed the socket, and has handed on by then all that came before.
        let closed = self.conns.last().expect("a connection").mux_ended();
        let read = async {
            loop {
                let data = tokio::select! {
                    biased;
                    data = self.blockfetch.recv() => data.unwrap(),
                    () = closed.cancelled() => break,
                };
                if let blockfetch::BlockFetchMessage::MsgRequestRange { from, to } =
                    blockfetch::decode_message(&data).unwrap()
                {
                    ranges.push((from, to));
                }
            }
        };
        tokio::time::timeout(SOON, read)
            .await
            .expect("the peer sees the connection close");
        ranges
    }

    /// The next range the node asks for, `None` if it asks for none within `limit`.
    pub(super) async fn asked_for(&mut self, limit: Duration) -> Option<(Point, Point)> {
        let data = tokio::time::timeout(limit, self.blockfetch.recv())
            .await
            .ok()?
            .expect("an open connection");
        match blockfetch::decode_message(&data).unwrap() {
            blockfetch::BlockFetchMessage::MsgRequestRange { from, to } => Some((from, to)),
            other => panic!("not a request: {other:?}"),
        }
    }

    /// Send these messages of the BlockFetch server.
    pub(super) async fn answer(&mut self, messages: &[blockfetch::BlockFetchMessage]) {
        for msg in messages {
            self.blockfetch
                .send(blockfetch::encode_message(msg))
                .await
                .unwrap();
        }
    }

    /// Send this message of the BlockFetch server, unless the node has ended the connection.
    pub(super) async fn answer_if_open(&mut self, msg: &blockfetch::BlockFetchMessage) {
        let _ = self.blockfetch.send(blockfetch::encode_message(msg)).await;
    }
}
