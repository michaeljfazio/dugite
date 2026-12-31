//! What a peer is served over ChainSync and BlockFetch, from the node's own
//! `ChainDBBlockProvider` on a real store, read back by our own client's code.

use super::serve::ChainDBBlockProvider;
use super::wire_header::WireHeader;
use dugite_network::codec::Point;
use dugite_network::protocol::blockfetch::server::BlockFetchServer;
use dugite_network::protocol::blockfetch::{self, BlockFetchMessage};
use dugite_network::protocol::chainsync::server::ChainSyncServer;
use dugite_network::protocol::chainsync::{self, ChainSyncMessage};
use dugite_network::{Direction, MuxChannel};
use dugite_primitives::block::Block;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_storage::config::ImmutableConfig;
use dugite_storage::{ChainDB, SharedChainDb};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tokio_util::bytes::Bytes;

const BYRON_EPOCH_SLOTS: u64 = 21_600;
const K: usize = 20;

/// The peer's end of one mini-protocol.
struct Peer {
    to_us: mpsc::Sender<Bytes>,
    from_us: mpsc::Receiver<(u16, Direction, Bytes)>,
}

impl Peer {
    fn new(protocol: u16) -> (Self, MuxChannel) {
        let (egress, from_us) = mpsc::channel(1024);
        let (to_us, ingress) = mpsc::channel(1024);
        let ours = MuxChannel::new(
            protocol,
            Direction::ResponderDir,
            egress,
            ingress,
            1 << 20,
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        (Self { to_us, from_us }, ours)
    }

    async fn recv(&mut self) -> Bytes {
        let answer = tokio::time::timeout(Duration::from_secs(20), self.from_us.recv()).await;
        answer.expect("an answer").expect("the server runs").2
    }
}

struct ChainSyncPeer {
    peer: Peer,
    _announce: broadcast::Sender<dugite_network::BlockAnnouncement>,
    _rollback: broadcast::Sender<dugite_network::RollbackAnnouncement>,
}

impl ChainSyncPeer {
    fn new(chain_db: &Arc<SharedChainDb>) -> Self {
        let (peer, mut ours) = Peer::new(2);
        let provider = ChainDBBlockProvider {
            chain_db: chain_db.clone(),
        };
        let (_announce, announced) = broadcast::channel(4);
        let (_rollback, rolled_back) = broadcast::channel(4);
        tokio::spawn(async move {
            ChainSyncServer::new()
                .run(&mut ours, &provider, announced, rolled_back)
                .await
        });
        Self {
            peer,
            _announce,
            _rollback,
        }
    }

    async fn ask(&mut self, message: ChainSyncMessage) -> ChainSyncMessage {
        chainsync::decode_message(&self.ask_raw(message).await).unwrap()
    }

    async fn ask_raw(&mut self, message: ChainSyncMessage) -> Bytes {
        let bytes = Bytes::from(chainsync::encode_message(&message));
        self.peer.to_us.send(bytes).await.unwrap();
        self.peer.recv().await
    }

    /// Intersects at `at`, and returns the tip the server names. The first answer
    /// after it is a rollback to `at`.
    async fn intersect(&mut self, at: Point) -> (u64, [u8; 32], u64) {
        let tip = match self
            .ask(ChainSyncMessage::MsgFindIntersect(vec![at.clone()]))
            .await
        {
            ChainSyncMessage::MsgIntersectFound {
                point,
                tip_slot,
                tip_hash,
                tip_block_number,
            } => {
                assert_eq!(point, at);
                (tip_slot, tip_hash, tip_block_number)
            }
            other => panic!("no intersection at {at:?}: {other:?}"),
        };
        match self.ask(ChainSyncMessage::MsgRequestNext).await {
            ChainSyncMessage::MsgRollBackward { point, .. } => assert_eq!(point, at),
            other => panic!("no rollback to {at:?}: {other:?}"),
        }
        tip
    }

    async fn next_header(&mut self) -> Vec<u8> {
        match self.ask(ChainSyncMessage::MsgRequestNext).await {
            ChainSyncMessage::MsgRollForward { header, .. } => header,
            other => panic!("no header: {other:?}"),
        }
    }
}

/// The blocks BlockFetch serves for a range, `None` for `MsgNoBlocks`.
async fn fetch(chain_db: &Arc<SharedChainDb>, from: Point, to: Point) -> Option<Vec<Vec<u8>>> {
    let (mut peer, mut ours) = Peer::new(3);
    let provider = ChainDBBlockProvider {
        chain_db: chain_db.clone(),
    };
    tokio::spawn(async move { BlockFetchServer::run(&mut ours, &provider).await });
    let ask = blockfetch::encode_message(&BlockFetchMessage::MsgRequestRange { from, to });
    peer.to_us.send(Bytes::from(ask)).await.unwrap();
    let mut blocks = Vec::new();
    loop {
        match blockfetch::decode_message(&peer.recv().await).unwrap() {
            BlockFetchMessage::MsgNoBlocks => return None,
            BlockFetchMessage::MsgStartBatch => {}
            BlockFetchMessage::MsgBlock(block) => blocks.push(block),
            BlockFetchMessage::MsgBatchDone => return Some(blocks),
            other => panic!("unexpected {other:?}"),
        }
    }
}

fn point(slot: u64, hash: &Hash32) -> Point {
    Point::Specific(slot, *hash.as_bytes())
}

/// A peer reads all of Byron from us. The first main block shares its slot with
/// the boundary block, as in 171 of mainnet's 176 Byron epochs (here by the slot
/// it is stored with), and the boundary block is one of epoch 0 or of epoch 1.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_syncs_byron_from_us() {
    let stored: Vec<(Vec<u8>, Block)> = super::block_no_tests::preprod_byron_era()
        .into_iter()
        .map(|cbor| {
            let block = dugite_serialization::decode_block_with_byron_epoch_length(
                &cbor,
                BYRON_EPOCH_SLOTS,
            )
            .unwrap();
            (cbor, block)
        })
        .collect();
    assert_eq!(stored.len(), 46);
    assert!(stored[0].1.is_byron_ebb());
    for (first_slot, flushed) in [(0, false), (0, true), (BYRON_EPOCH_SLOTS, true)] {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open_with_genesis_parents(
            dir.path(),
            &ImmutableConfig::default(),
            K,
            BYRON_EPOCH_SLOTS,
            &[*stored[0].1.prev_hash()],
            super::stored_body_bound_to_header,
        )
        .unwrap();
        let mut points = Vec::new();
        for (i, (cbor, b)) in stored.iter().enumerate() {
            let slot = first_slot + if i == 1 { 0 } else { b.slot().0 };
            points.push(point(slot, b.hash()));
            assert!(db
                .add_block(
                    *b.hash(),
                    SlotNo(slot),
                    b.block_number(),
                    *b.prev_hash(),
                    cbor.clone(),
                )
                .unwrap());
        }
        if flushed {
            assert_eq!(db.shown().flush_to_immutable().unwrap(), 46 - K as u64);
            db.persist().unwrap();
        }
        let db = Arc::new(SharedChainDb::new(db));
        let case = format!("first slot {first_slot}, flushed {flushed}");

        let mut peer = ChainSyncPeer::new(&db);
        let tip = peer.intersect(Point::Origin).await;
        let last = &stored[45].1;
        assert_eq!(
            tip,
            (first_slot + last.slot().0, *last.hash().as_bytes(), 45)
        );
        for (i, (_, block)) in stored.iter().enumerate() {
            let header = peer.next_header().await;
            assert_eq!(
                WireHeader::read(&header, 0).expect("a header").facts.hash,
                *block.hash().as_bytes(),
                "{case}: header {i}"
            );
        }

        // A boundary block is a point like any other.
        let mut peer = ChainSyncPeer::new(&db);
        peer.intersect(points[0].clone()).await;
        let header = peer.next_header().await;
        assert_eq!(
            WireHeader::read(&header, 0).expect("a header").facts.hash,
            *stored[1].1.hash().as_bytes(),
            "{case}: the block after the boundary block"
        );

        for (from, to) in [(0, 45), (0, 0), (1, 1), (0, 1), (1, 45)] {
            let blocks = fetch(&db, points[from].clone(), points[to].clone())
                .await
                .unwrap_or_else(|| panic!("{case}: no blocks for {from}..={to}"));
            assert!(
                blocks.iter().eq(stored[from..=to].iter().map(|(b, _)| b)),
                "{case}: {} blocks for {from}..={to}",
                blocks.len()
            );
        }
    }
}

/// The tip in every message that carries one: `[[], 0]` without a block, as cardano-node
/// writes it, and `[[0, hash], 0]` with the boundary block at slot 0, whose number is 0 too.
#[tokio::test(flavor = "multi_thread")]
async fn a_chain_without_a_block_has_its_tip_at_the_origin() {
    let ebb = super::block_no_tests::preprod_byron_era().remove(0);
    let block = dugite_serialization::decode_block_with_byron_epoch_length(&ebb, BYRON_EPOCH_SLOTS)
        .unwrap();
    assert_eq!((block.slot().0, block.block_number().0), (0, 0));
    let dir = tempfile::tempdir().unwrap();
    let db = ChainDB::open_with_genesis_parents(
        dir.path(),
        &ImmutableConfig::default(),
        K,
        BYRON_EPOCH_SLOTS,
        &[*block.prev_hash()],
        super::stored_body_bound_to_header,
    )
    .unwrap();
    let db = Arc::new(SharedChainDb::new(db));
    let mut block_0 = vec![0x82, 0x82, 0x00, 0x58, 0x20];
    block_0.extend(block.hash().as_bytes());
    block_0.push(0x00);
    for tip in [vec![0x82, 0x80, 0x00], block_0] {
        let with_block = tip.len() > 3;
        if with_block {
            assert!(db
                .write()
                .await
                .add_block(
                    *block.hash(),
                    block.slot(),
                    block.block_number(),
                    *block.prev_hash(),
                    ebb.clone(),
                )
                .unwrap());
        }
        let mut peer = ChainSyncPeer::new(&db);
        let elsewhere = ChainSyncMessage::MsgFindIntersect(vec![Point::Specific(9, [9; 32])]);
        let origin = ChainSyncMessage::MsgFindIntersect(vec![Point::Origin]);
        for (message, head) in [
            (elsewhere, &[0x82, 0x06][..]),
            (origin, &[0x83, 0x05, 0x80][..]),
            (ChainSyncMessage::MsgRequestNext, &[0x83, 0x03, 0x80][..]),
        ] {
            assert_eq!(peer.ask_raw(message).await[..], [head, &tip].concat());
        }
        if with_block {
            let forward = peer.ask_raw(ChainSyncMessage::MsgRequestNext).await;
            assert_eq!(forward[..2], [0x83, 0x02]);
            assert!(forward.ends_with(&tip));
        }
    }
}

/// Ranges over the border between the immutable and the volatile store, on the
/// node's own store, before and after a switch to a fork.
#[tokio::test(flavor = "multi_thread")]
async fn a_range_is_served_from_our_chain_only() {
    use super::fetch_test_net::{chain, Leader, TestBlock, OUR_POOL, OUR_VRF, US};
    let old = chain(None, 10, US);
    let fork = Leader {
        pool: OUR_POOL + 1,
        opcert: 1,
        vrf: OUR_VRF,
        salt: 1,
    };
    // Blocks 9 to 12, in the slots of the old 9 and 10 and the two after.
    let new = chain(Some(&old[7]), 4, fork);
    let dir = tempfile::tempdir().unwrap();
    let mut db = ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), 4).unwrap();
    let add = |db: &mut ChainDB, b: &TestBlock| {
        db.add_block_with_view(
            b.hash(),
            b.header.slot,
            b.header.block_number,
            b.header.prev_hash,
            b.cbor.clone(),
            b.view(),
        )
        .unwrap()
    };
    for b in &old {
        assert!(add(&mut db, b));
    }
    assert_eq!(db.shown().flush_to_immutable().unwrap(), 6);
    db.persist().unwrap();
    let db = Arc::new(SharedChainDb::new(db));

    let served = |from: Point, to: Point| {
        let db = db.clone();
        async move { fetch(&db, from, to).await }
    };
    let bytes = |blocks: &[TestBlock]| Some(blocks.iter().map(|b| b.cbor.clone()).collect());
    // Block 6 is the last immutable one.
    for (from, to) in [(0, 9), (5, 6), (4, 5), (6, 7), (5, 5), (6, 6)] {
        assert_eq!(
            served(old[from].point(), old[to].point()).await,
            bytes(&old[from..=to]),
            "blocks {} to {}",
            from + 1,
            to + 1
        );
    }
    // A hash of ours with a slot that is not its own, on either side of the border.
    let moved = |b: &TestBlock, slot: u64| point(slot, &b.hash());
    for b in [&old[2], &old[7]] {
        for slot in [b.slot() - 1, b.slot() + 1] {
            assert_eq!(served(old[0].point(), moved(b, slot)).await, None);
            assert_eq!(served(moved(b, slot), old[9].point()).await, None);
        }
    }

    {
        let mut db = db.write().await;
        for b in &new {
            assert!(!add(&mut db, b), "a fork");
        }
        db.switch_to_fork(&new[3].hash(), false).expect("a switch");
        assert!(
            db.has_block(&old[9].hash()),
            "the old chain is still stored"
        );
    }
    let ours: Vec<TestBlock> = old[..8].iter().chain(&new).cloned().collect();
    for (from, to) in [(0, 11), (4, 8), (7, 8), (8, 11)] {
        assert_eq!(
            served(ours[from].point(), ours[to].point()).await,
            bytes(&ours[from..=to]),
            "blocks {} to {} after the switch",
            from + 1,
            to + 1
        );
    }
    for (from, to) in [
        (&old[4], &old[9]),
        (&old[7], &old[8]),
        (&old[8], &old[9]),
        (&old[8], &new[3]),
        (&old[9], &new[3]),
        (&new[0], &old[9]),
    ] {
        assert_eq!(
            served(from.point(), to.point()).await,
            None,
            "block {} to block {}, an end on the chain we left",
            from.number(),
            to.number()
        );
    }
}
