//! A range that a peer has asked for stays what it was when we said that we have it.
//!
//! Haskell computes the path when the iterator is opened and reads the blocks by hash
//! (ouroboros-consensus 12.0.1 `ChainDB/Impl/Iterator.hs`), so a switch meanwhile neither ends
//! the batch nor mixes two chains into it. The server here is the real one on the node's
//! provider. It can send one message ahead, so that the test says when it reads on.

use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::Duration;

use dugite_consensus::SelectView;
use dugite_network::codec::Point as WirePoint;
use dugite_network::error::ProtocolError;
use dugite_network::protocol::blockfetch::server::BlockFetchServer;
use dugite_network::protocol::blockfetch::{self, BlockFetchMessage};
use dugite_network::protocol::PROTOCOL_N2N_BLOCKFETCH;
use dugite_network::{Direction, MuxChannel};
use dugite_primitives::block::{
    BlockHeader, HeaderProtocol, OperationalCert, Point, ProtocolVersion, VrfOutput,
};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_storage::{ChainDB, SharedChainDb};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::bytes::Bytes;

use super::serve::ChainDBBlockProvider;

/// A ChainDB of made up blocks. Its VolatileDB keeps `K` of them.
struct Store {
    db: Arc<SharedChainDb>,
    _dir: tempfile::TempDir,
}

const K: usize = 500;

/// The block with `number` on `fork`, which is in the slot of that number.
fn hash(fork: u8, number: u64) -> Hash32 {
    let mut bytes = [fork; 32];
    bytes[..8].copy_from_slice(&number.to_be_bytes());
    Hash32::from_bytes(bytes)
}

fn wire(fork: u8, number: u64) -> WirePoint {
    WirePoint::Specific(number, *hash(fork, number).as_bytes())
}

/// What is stored for a block: a CBOR value that names it.
fn body(fork: u8, number: u64) -> Vec<u8> {
    let mut bytes = vec![0x58, 32];
    bytes.extend(hash(fork, number).as_bytes());
    bytes
}

fn bodies(fork: u8, numbers: std::ops::RangeInclusive<u64>) -> Vec<Vec<u8>> {
    numbers.map(|number| body(fork, number)).collect()
}

/// As much of a header as chain selection looks at.
fn header(number: u64) -> BlockHeader {
    BlockHeader {
        header_hash: Hash32::ZERO,
        prev_hash: Hash32::ZERO,
        issuer_vkey: vec![1; 32],
        vrf_vkey: vec![],
        vrf_result: VrfOutput {
            output: vec![1; 32],
            proof: vec![],
        },
        block_number: BlockNo(number),
        slot: SlotNo(number),
        epoch_nonce: Hash32::ZERO,
        body_size: 0,
        body_hash: Hash32::ZERO,
        operational_cert: OperationalCert {
            hot_vkey: vec![],
            sequence_number: 0,
            kes_period: 0,
            sigma: vec![],
        },
        protocol_version: ProtocolVersion { major: 9, minor: 0 },
        kes_signature: vec![],
        nonce_vrf_output: vec![],
        nonce_vrf_proof: vec![],
        header_protocol: HeaderProtocol::Praos,
        leios: None,
    }
}

impl Store {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = ChainDB::open_with_config(dir.path(), &Default::default(), K);
        Self {
            db: Arc::new(SharedChainDb::new(db.unwrap())),
            _dir: dir,
        }
    }

    /// Store the blocks `numbers` of `fork` after the block before them on `of`, and show them.
    async fn grow(&self, of: u8, fork: u8, numbers: std::ops::RangeInclusive<u64>) {
        let mut db = self.db.write().await;
        let (first, last) = (*numbers.start(), *numbers.end());
        for number in numbers {
            let parent = match number {
                1 => Hash32::ZERO,
                _ => hash(if number == first { of } else { fork }, number - 1),
            };
            let view = SelectView::of_header(Era::Conway, &header(number), false);
            db.add_block_with_view(
                hash(fork, number),
                SlotNo(number),
                BlockNo(number),
                parent,
                body(fork, number),
                view,
            )
            .unwrap();
        }
        if of != fork {
            let to = Point::Specific(SlotNo(last), hash(fork, last));
            db.switch_to_fork(to.hash().unwrap(), true)
                .expect("a switch");
        }
        db.show_chain_to(&Point::Specific(SlotNo(last), hash(fork, last)));
        assert_eq!(db.visible_tip().hash(), Some(&hash(fork, last)));
    }
}

impl Store {
    /// What the store does a minute after a copy. How many blocks it deleted.
    async fn collect(&self) -> usize {
        let mut db = self.db.write().await;
        db.expire_gc_schedule_for_test();
        db.gc_volatile()
    }
}

/// A peer that has asked for a range.
struct Peer {
    got: mpsc::Receiver<(u16, Direction, Bytes)>,
    _ask: mpsc::Sender<Bytes>,
    server: JoinHandle<Result<(), ProtocolError>>,
}

impl Peer {
    async fn asks(store: &Store, from: WirePoint, to: WirePoint) -> Self {
        let (egress, got) = mpsc::channel(1);
        let (ask, ingress) = mpsc::channel(1);
        let mut channel = MuxChannel::new(
            PROTOCOL_N2N_BLOCKFETCH,
            Direction::ResponderDir,
            egress,
            ingress,
            1 << 20,
            Arc::new(AtomicUsize::new(0)),
        );
        let provider = ChainDBBlockProvider {
            chain_db: store.db.clone(),
        };
        let server =
            tokio::spawn(async move { BlockFetchServer::run(&mut channel, &provider).await });
        let request = BlockFetchMessage::MsgRequestRange { from, to };
        let request = blockfetch::encode_message(&request);
        ask.send(Bytes::from(request)).await.unwrap();
        Self {
            got,
            _ask: ask,
            server,
        }
    }

    /// The next message, `None` if the server has ended the session.
    async fn next(&mut self) -> Option<BlockFetchMessage> {
        let next = tokio::time::timeout(Duration::from_secs(20), self.got.recv());
        let (_, _, bytes) = next.await.expect("an answer")?;
        Some(blockfetch::decode_message(&bytes).unwrap())
    }

    async fn starts(&mut self) {
        let first = self.next().await;
        assert!(matches!(first, Some(BlockFetchMessage::MsgStartBatch)));
    }

    /// The next `n` blocks, or those up to the end of the batch, and whether it has ended.
    async fn blocks(&mut self, n: usize) -> (Vec<Vec<u8>>, bool) {
        let mut blocks = vec![];
        while blocks.len() < n {
            match self.next().await {
                Some(BlockFetchMessage::MsgBlock(block)) => blocks.push(block),
                Some(BlockFetchMessage::MsgBatchDone) => return (blocks, true),
                other => panic!("{other:?} after {} blocks", blocks.len()),
            }
        }
        (blocks, false)
    }
}

/// The chain switches to a fork while the range is on its way, below the block that was read last
/// and above it. The peer gets the range that it asked for, whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_does_not_change_a_range_on_its_way() {
    for (read, fork_at) in [
        (1, 20),
        (45, 40),
        (120, 100),
        (120, 300),
        (260, 250),
        (449, 2),
    ] {
        let store = Store::new();
        store.grow(0, 0, 1..=450).await;
        let mut peer = Peer::asks(&store, wire(0, 1), wire(0, 450)).await;
        peer.starts().await;
        let (mut got, _) = peer.blocks(read).await;
        store.grow(0, 7, fork_at..=451).await;
        let (rest, done) = peer.blocks(usize::MAX).await;
        got.extend(rest);
        let case = format!("{read} blocks read, a fork from {fork_at}");
        assert_eq!(got.len(), 450, "{case}");
        assert!(got == bodies(0, 1..=450), "{case}: another chain");
        assert!(done, "{case}");
    }
}

/// The blocks move to the ImmutableDB before they are read, or from it to the end of the range.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_range_goes_on_in_the_other_database() {
    for copied in [0, 100, 300] {
        let store = Store::new();
        store.grow(0, 0, 1..=450).await;
        let copy = |retain| {
            let db = store.db.clone();
            async move {
                db.write()
                    .await
                    .flush_to_immutable_batch_retain(retain, 1000)
            }
        };
        assert_eq!(copy(450 - copied).await.unwrap(), copied);
        let mut peer = Peer::asks(&store, wire(0, 5), wire(0, 440)).await;
        peer.starts().await;
        let (mut got, _) = peer.blocks(60).await;
        assert_eq!(copy(30).await.unwrap(), 420 - copied);
        store.collect().await;
        let (rest, done) = peer.blocks(usize::MAX).await;
        got.extend(rest);
        assert!(done && got == bodies(0, 5..=440), "{copied} copied");
    }
}

/// `BlockGCed` (`MiniProtocol/BlockFetch/Server.hs`): the rest of a range on a fork that was
/// left is gone when the ImmutableDB passes it, and the session ends. The batch does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_collected_block_ends_the_session() {
    let store = Store::new();
    store.grow(0, 0, 1..=450).await;
    let mut peer = Peer::asks(&store, wire(0, 1), wire(0, 450)).await;
    peer.starts().await;
    let (_, done) = peer.blocks(10).await;
    assert!(!done);
    {
        store.grow(0, 7, 20..=600).await;
        let mut db = store.db.write().await;
        assert_eq!(db.flush_to_immutable_batch_retain(50, 1000).unwrap(), 550);
    }
    assert!(store.collect().await > 0);
    while let Some(message) = peer.next().await {
        assert!(matches!(message, BlockFetchMessage::MsgBlock(_)));
    }
    let ended = peer.server.await.unwrap();
    assert!(
        matches!(ended, Err(ProtocolError::LocalBlockUnreadable { .. })),
        "{ended:?}"
    );
}
