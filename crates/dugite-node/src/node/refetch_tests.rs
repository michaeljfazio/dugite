//! When BlockFetch asks for a block again that it has downloaded: at once if the node
//! dropped it for lack of disk space, after a pause if the node refused it. While the
//! disk is full it asks for nothing.

use super::connection_lifecycle::tests::{has_headers, ingestion_of, lifecycle_on, set_max_range};
use super::connection_lifecycle::tests::{set_fetched_blocks_tx, spawn_blockfetch};
use super::connection_lifecycle::{ConnectionLifecycleManager, FetchedBlock, PeerFailureKind};
use super::era_tag_tests::Harness;
use super::fetch_test_net::{chain, TestBlock, US};
use super::forge_clock_tests::{capture_logs, one_log_test_at_a_time};
use crate::genesis_peer_state::{FragAnchor, PeerStateRegistry};
use dugite_network::codec::Point as Wire;
use dugite_network::mux::Direction;
use dugite_network::protocol::blockfetch::{decode_message, encode_message, BlockFetchMessage};
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::time::SlotNo;
use dugite_storage::{ChainDB, SharedChainDb};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, RwLock};
use tokio_util::bytes::Bytes;

/// The protocol version and era of the blocks.
const PV: u64 = 10;
/// The worker looks every 10 ms.
const QUIET: Duration = Duration::from_secs(1);
/// Less than the pause for a refused block.
const SOON: Duration = Duration::from_secs(20);

/// The peer's end of a BlockFetch client.
struct Remote {
    to_node: mpsc::Sender<Bytes>,
    from_node: mpsc::Receiver<(u16, Direction, Bytes)>,
}

impl Remote {
    fn new(lc: &ConnectionLifecycleManager, addr: SocketAddr) -> Self {
        let (to_node, from_node) = spawn_blockfetch(lc, addr);
        Self { to_node, from_node }
    }

    /// The first and last slot of the next range the node asks for, `None` if it asks
    /// for none within `limit`.
    async fn asked_for(&mut self, limit: Duration) -> Option<(u64, u64)> {
        let request = tokio::time::timeout(limit, self.from_node.recv());
        let (_, _, data) = request.await.ok()?.expect("the worker runs");
        match decode_message(&data).unwrap() {
            BlockFetchMessage::MsgRequestRange {
                from: Wire::Specific(from, _),
                to: Wire::Specific(to, _),
            } => Some((from, to)),
            other => panic!("not a range: {other:?}"),
        }
    }

    /// Answer a request with these blocks.
    async fn serve(&self, blocks: &[&[u8]]) {
        use BlockFetchMessage::{MsgBatchDone, MsgBlock, MsgStartBatch};
        let mut answer = vec![MsgStartBatch];
        answer.extend(blocks.iter().map(|b| MsgBlock(b.to_vec())));
        answer.push(MsgBatchDone);
        for message in answer {
            self.to_node
                .send(encode_message(&message).into())
                .await
                .unwrap();
        }
    }
}

fn peer() -> SocketAddr {
    "192.0.2.17:3001".parse().unwrap()
}

/// `[era, #6.24(header)]` of a block `[era + 1, [header, ...]]`, as ChainSync carries it.
fn wire_header(block: &[u8]) -> Vec<u8> {
    let mut d = minicbor::Decoder::new(block);
    d.array().unwrap();
    let era = d.u64().unwrap() - 1;
    d.array().unwrap();
    let start = d.position();
    d.skip().unwrap();
    let mut out = Vec::new();
    let mut e = minicbor::Encoder::new(&mut out);
    e.array(2).unwrap().u64(era).unwrap();
    e.tag(minicbor::data::Tag::new(24)).unwrap();
    e.bytes(&block[start..d.position()]).unwrap();
    out
}

/// A node that drops the blocks it gets while the disk is full. It asks for none
/// meanwhile, and has them all soon after. The blocks go through the function that the
/// run loop calls for each.
#[tokio::test(flavor = "multi_thread")]
async fn blocks_dropped_for_lack_of_disk_space_arrive_once_there_is_space() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let parent = h.bootstrap(Era::Conway, PV).await;
    let mut blocks = Vec::new();
    let mut last = parent;
    for number in 2..=3 {
        let (from, to) = (last.0 + 1, last.0 + 200);
        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, PV, from, to, number, last.1)
            .await;
        last = (slot, *h.decode(&cbor).unwrap().hash());
        blocks.push((last, cbor));
    }
    let all = Some((blocks[0].0 .0, last.0));

    let full = h.node.ingestion_paused.clone();
    let registry = PeerStateRegistry::new();
    let (mut lc, _failures) = lifecycle_on(
        h.node.chain_db.clone(),
        h.node.ledger_state.clone(),
        registry,
        40,
    );
    *ingestion_of(&mut lc) = full.clone();
    set_fetched_blocks_tx(&mut lc, h.tx.clone());
    let headers: Vec<_> = blocks
        .iter()
        .map(|((slot, hash), cbor)| (*slot, *hash, wire_header(cbor)))
        .collect();
    let anchor = FragAnchor::Point(parent.0, *parent.1.as_bytes());
    has_headers(&lc, peer(), anchor, &headers).await;

    full.store(true, Ordering::Relaxed);
    let mut remote = Remote::new(&lc, peer());
    assert_eq!(remote.asked_for(QUIET).await, None, "the disk is full");
    full.store(false, Ordering::Relaxed);
    assert_eq!(remote.asked_for(SOON).await, all);

    let served: Vec<&[u8]> = blocks.iter().map(|(_, cbor)| cbor.as_slice()).collect();
    full.store(true, Ordering::Relaxed);
    for has_space in [false, true] {
        remote.serve(&served).await;
        for _ in &blocks {
            let rx = h.node.fetched_blocks_rx.as_mut().unwrap();
            let block = tokio::time::timeout(SOON, rx.recv()).await;
            let block = block.expect("the block arrives").unwrap();
            h.node.apply_fetched_block(block).await;
        }
        if !has_space {
            assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
            assert_ne!(
                h.ledger_tip_point().await,
                Point::Specific(SlotNo(last.0), last.1)
            );
            assert_eq!(remote.asked_for(QUIET).await, None, "the disk is full");
            full.store(false, Ordering::Relaxed);
            assert_eq!(remote.asked_for(SOON).await, all, "nothing is lost");
        }
    }
    let tip = Point::Specific(SlotNo(last.0), last.1);
    assert_eq!(h.chain_db_tip_point().await, tip);
    assert_eq!(h.ledger_tip_point().await, tip);
    assert_eq!(remote.asked_for(QUIET).await, None, "all are stored");
}

/// A worker on an empty store, on the paused clock, and a peer that has `blocks`.
struct Worker {
    _lc: ConnectionLifecycleManager,
    _failures: mpsc::Receiver<(SocketAddr, PeerFailureKind)>,
    _dir: tempfile::TempDir,
    remote: Remote,
    fetched: mpsc::Receiver<FetchedBlock>,
    full: Arc<AtomicBool>,
}

impl Worker {
    async fn new(blocks: &[TestBlock], max_range: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        let (mut lc, failures) = lifecycle_on(
            Arc::new(SharedChainDb::new(ChainDB::open(dir.path()).unwrap())),
            Arc::new(RwLock::new(ledger)),
            PeerStateRegistry::new(),
            40,
        );
        set_max_range(&mut lc, max_range);
        let (tx, fetched) = mpsc::channel(100);
        set_fetched_blocks_tx(&mut lc, tx);
        let headers: Vec<_> = blocks
            .iter()
            .map(|b| (b.header.slot.0, b.hash(), b.wire_header.clone()))
            .collect();
        has_headers(&lc, peer(), FragAnchor::Origin, &headers).await;
        let full = ingestion_of(&mut lc).clone();
        Self {
            remote: Remote::new(&lc, peer()),
            _lc: lc,
            _failures: failures,
            _dir: dir,
            fetched,
            full,
        }
    }
}

/// A block that the node refused is asked for again after 60 s, not before.
#[tokio::test(start_paused = true)]
async fn a_refused_block_is_fetched_again_after_a_minute() {
    let blocks = chain(None, 2, US);
    let mut worker = Worker::new(&blocks, 100).await;
    for _ in 0..3 {
        assert_eq!(worker.remote.asked_for(SOON).await, Some((20, 40)));
        worker
            .remote
            .serve(&[&blocks[0].cbor, &blocks[1].cbor])
            .await;
        for _ in &blocks {
            drop(worker.fetched.recv().await.unwrap());
        }
        let almost = Duration::from_secs(59);
        assert_eq!(worker.remote.asked_for(almost).await, None);
    }
}

/// The disk is full when some ranges have been asked for, two at a time. No other one
/// is asked for until there is space; then all are, also those that were dropped.
#[tokio::test(start_paused = true)]
async fn the_rest_of_a_batch_waits_for_disk_space() {
    let blocks = chain(None, 4, US);
    let mut worker = Worker::new(&blocks, 1).await;
    assert_eq!(worker.remote.asked_for(SOON).await, Some((20, 20)));
    assert_eq!(worker.remote.asked_for(SOON).await, Some((40, 40)));
    worker.full.store(true, Ordering::Relaxed);
    for b in &blocks[..2] {
        worker.remote.serve(&[&b.cbor]).await;
        worker.fetched.recv().await.unwrap().on_its_way.put_off();
    }
    let long = Duration::from_secs(600);
    assert_eq!(worker.remote.asked_for(long).await, None);
    worker.full.store(false, Ordering::Relaxed);
    for b in &blocks {
        let slot = b.header.slot.0;
        assert_eq!(worker.remote.asked_for(SOON).await, Some((slot, slot)));
        worker.remote.serve(&[&b.cbor]).await;
    }
}

/// A peer is asked for an invalid block again and again. It is logged once.
#[tokio::test(flavor = "multi_thread")]
async fn an_invalid_block_is_logged_once_per_peer() {
    let _alone = one_log_test_at_a_time().await;
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let parent = h.bootstrap(Era::Conway, PV).await;
    let (_, block) = h
        .honest_leader_block(Era::Conway, PV, parent.0 + 1, parent.0 + 200, 2, parent.1)
        .await;
    let decoded = h.decode(&block).unwrap();
    let (slot, hash) = (decoded.slot(), *decoded.hash());
    let selection = h.node.chain_sel_handle.clone().unwrap();
    selection
        .invalid_cache
        .write()
        .await
        .insert(hash, slot, "a test".into());

    let (logs, _guard) = capture_logs();
    let other = "192.0.2.18:3001".parse().unwrap();
    for from in [peer(), peer(), other, peer(), other] {
        h.deliver_from(from, &block).await;
    }
    let warnings = logs.lines_with("WARN");
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    for (line, from) in warnings.iter().zip([peer(), other]) {
        assert!(line.contains(&from.to_string()), "{line}");
        assert!(line.contains("a test"), "{line}");
    }
}
