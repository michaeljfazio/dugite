//! What a peer gets from a running node while the ImmutableDB chunk is still
//! being written (#1966).
//!
//! The chain is made by the node itself: honest blocks applied by the ledger
//! and moved to the ImmutableDB by the node's own background maintenance. It is
//! then served by the real ChainSync, LocalChainSync and BlockFetch servers over
//! the node's own block provider. Nothing calls `ChainDB::persist`: a running
//! node calls it at shutdown only.
//!
//! Haskell: a follower streams the ImmutableDB, the current chunk included, and
//! switches to the in-memory chain only at the ImmutableDB tip
//! (ouroboros-consensus 5.5.0.0 `ChainDB/Impl/Follower.hs`,
//! `rollForwardImmutableDB`); a read that fails is an exception, which ends the
//! mini-protocol and with it the connection.

use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::Duration;

use dugite_network::codec::Point as WirePoint;
use dugite_network::error::ProtocolError;
use dugite_network::mux::{Direction, MuxChannel};
use dugite_network::protocol::blockfetch::{self, server::BlockFetchServer, BlockFetchMessage};
use dugite_network::protocol::chainsync::server::{extract_header_for_chainsync, ChainSyncServer};
use dugite_network::protocol::chainsync::{self, ChainSyncMessage};
use dugite_network::protocol::local_chainsync::server::LocalChainSyncServer;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_storage::ChainDB;
use tokio::sync::{broadcast, mpsc, RwLock};
use tokio_util::bytes::Bytes;

use super::era_tag_tests::Harness;
use super::serve::ChainDBBlockProvider;

const PV: u64 = 10;
/// Blocks on the test chain; all but the last two are in the ImmutableDB.
const LEN: u64 = 14;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Wire {
    N2n,
    N2c,
}

/// A stored block: slot, hash, bytes.
type Stored = (u64, Hash32, Vec<u8>);

/// A node with a chain of [`LEN`] blocks, flushed as a running node flushes
/// them. `chunk_k` is the k the ChainDB takes its chunk size from: a chunk has
/// `10 * chunk_k` slots. `gap` is the least distance between two blocks, in slots.
async fn node_with_a_chain(chunk_k: usize, gap: u64) -> (Harness, Vec<Stored>) {
    let mut h = Harness::new_with(PV, 2, dugite_storage::StorageConfig::default()).await;
    h.node.volatile_retain_override = Some(2);
    let path = h.dir.path().join("chain-db-open-chunk");
    *h.node.chain_db.write().await = ChainDB::open_with_config(
        &path,
        &dugite_storage::StorageConfig::default().immutable,
        chunk_k,
    )
    .expect("open ChainDB");
    let mut points = vec![h.bootstrap(Era::Conway, PV).await];
    for n in 2..=LEN {
        let (slot, prev) = points[points.len() - 1];
        points.push(super::startup_replay_tests::extend(&mut h, slot + gap, n, prev).await);
        h.node.run_background_maintenance().await;
    }
    let mut chain = Vec::new();
    {
        let db = h.node.chain_db.read().await;
        assert_eq!(
            db.volatile_block_count(),
            2,
            "all but two blocks were flushed"
        );
        for (slot, hash) in points {
            let cbor = db.get_block(&hash).unwrap().expect("a stored block");
            chain.push((slot, hash, cbor));
        }
    }
    (h, chain)
}

type Channel = (
    MuxChannel,
    mpsc::Receiver<(u16, Direction, Bytes)>,
    mpsc::Sender<Bytes>,
);

fn channel(protocol: u16) -> Channel {
    let (egress_tx, egress_rx) = mpsc::channel(64);
    let (ingress_tx, ingress_rx) = mpsc::channel(64);
    let channel = MuxChannel::new(
        protocol,
        Direction::ResponderDir,
        egress_tx,
        ingress_rx,
        10_000_000,
        Arc::new(AtomicUsize::new(0)),
    );
    (channel, egress_rx, ingress_tx)
}

/// Intersect at `from` and request blocks until the server has no more (`None`)
/// or ends the session (its result). Returns the payloads it served.
async fn follow(
    chain_db: Arc<RwLock<ChainDB>>,
    wire: Wire,
    from: WirePoint,
) -> (Vec<Vec<u8>>, Option<Result<(), ProtocolError>>) {
    let provider = ChainDBBlockProvider { chain_db };
    let (mut ch, mut egress, ingress) = channel(if wire == Wire::N2n { 2 } else { 5 });
    let (ann_tx, ann_rx) = broadcast::channel(16);
    let (rb_tx, rb_rx) = broadcast::channel(16);
    let server = tokio::spawn(async move {
        match wire {
            Wire::N2n => {
                ChainSyncServer::new()
                    .run(&mut ch, &provider, ann_rx, rb_rx)
                    .await
            }
            Wire::N2c => {
                LocalChainSyncServer::new()
                    .run(&mut ch, &provider, ann_rx, rb_rx)
                    .await
            }
        }
    });
    let mut served = Vec::new();
    let mut request = ChainSyncMessage::MsgFindIntersect(vec![from]);
    let ended = loop {
        ingress
            .send(Bytes::from(chainsync::encode_message(&request)))
            .await
            .expect("the server is listening");
        request = ChainSyncMessage::MsgRequestNext;
        let reply = tokio::time::timeout(Duration::from_secs(30), egress.recv())
            .await
            .expect("the server answers or ends");
        let Some((_, _, bytes)) = reply else {
            break Some(server.await.expect("no panic"));
        };
        let message = match wire {
            Wire::N2n => chainsync::decode_message(&bytes),
            Wire::N2c => chainsync::decode_message_n2c(&bytes),
        }
        .expect("a ChainSync message");
        match message {
            ChainSyncMessage::MsgRollForward { header, .. } => served.push(header),
            ChainSyncMessage::MsgAwaitReply => {
                server.abort();
                break None;
            }
            ChainSyncMessage::MsgIntersectFound { .. }
            | ChainSyncMessage::MsgRollBackward { .. } => {}
            other => panic!("unexpected {other:?}"),
        }
    };
    drop((ann_tx, rb_tx));
    (served, ended)
}

/// What the servers of `wire` must send for `chain`.
fn payloads(wire: Wire, chain: &[Stored]) -> Vec<Vec<u8>> {
    chain
        .iter()
        .map(|(_, _, cbor)| match wire {
            Wire::N2n => extract_header_for_chainsync(cbor).expect("a header"),
            Wire::N2c => {
                let mut e = minicbor::Encoder::new(Vec::new());
                e.tag(minicbor::data::Tag::new(24)).unwrap();
                e.bytes(cbor).unwrap();
                e.into_writer()
            }
        })
        .collect()
}

/// Which blocks of `chain` were served, by position, so that a failure names the
/// hole.
fn positions(wire: Wire, chain: &[Stored], served: &[Vec<u8>]) -> Vec<Option<usize>> {
    let all = payloads(wire, chain);
    served
        .iter()
        .map(|s| all.iter().position(|p| p == s))
        .collect()
}

/// Request the range and collect the block bytes, up to the end of the batch or
/// of the session.
async fn fetch(
    chain_db: Arc<RwLock<ChainDB>>,
    from: &Stored,
    to: &Stored,
) -> (Vec<Vec<u8>>, Option<Result<(), ProtocolError>>) {
    let provider = ChainDBBlockProvider { chain_db };
    let (mut ch, mut egress, ingress) = channel(3);
    let server = tokio::spawn(async move { BlockFetchServer::run(&mut ch, &provider).await });
    let point = |b: &Stored| WirePoint::Specific(b.0, *b.1.as_bytes());
    ingress
        .send(Bytes::from(blockfetch::encode_message(
            &BlockFetchMessage::MsgRequestRange {
                from: point(from),
                to: point(to),
            },
        )))
        .await
        .unwrap();
    let mut blocks = Vec::new();
    loop {
        let reply = tokio::time::timeout(Duration::from_secs(30), egress.recv())
            .await
            .expect("the server answers or ends");
        let Some((_, _, bytes)) = reply else {
            return (blocks, Some(server.await.expect("no panic")));
        };
        match blockfetch::decode_message(&bytes).expect("a BlockFetch message") {
            BlockFetchMessage::MsgStartBatch => {}
            BlockFetchMessage::MsgBlock(cbor) => blocks.push(cbor),
            BlockFetchMessage::MsgBatchDone | BlockFetchMessage::MsgNoBlocks => {
                server.abort();
                return (blocks, None);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// A peer that intersects at genesis, or at a block in the chunk being written,
/// is served every block from there to the tip.
#[tokio::test(flavor = "multi_thread")]
async fn chainsync_serves_the_chunk_being_written() {
    let (h, chain) = node_with_a_chain(2160, 1).await;
    for wire in [Wire::N2n, Wire::N2c] {
        for start in [None, Some(0), Some(5), Some(LEN as usize - 3)] {
            let from = match start {
                None => WirePoint::Origin,
                Some(i) => WirePoint::Specific(chain[i].0, *chain[i].1.as_bytes()),
            };
            let rest = start.map_or(0, |i| i + 1);
            let (served, ended) = follow(h.node.chain_db.clone(), wire, from).await;
            assert!(ended.is_none(), "{wire:?} from {start:?}: {ended:?}");
            assert_eq!(
                positions(wire, &chain, &served),
                (rest..chain.len()).map(Some).collect::<Vec<_>>(),
                "{wire:?} from {start:?}"
            );
        }
    }
}

/// A BlockFetch range over the seam between the chunk being written and the
/// VolatileDB, and one inside the chunk.
#[tokio::test(flavor = "multi_thread")]
async fn blockfetch_serves_the_chunk_being_written() {
    let (h, chain) = node_with_a_chain(2160, 1).await;
    let last = chain.len() - 1;
    for (from, to) in [(0, last), (3, 7), (last - 3, last), (4, 4)] {
        let (blocks, ended) = fetch(h.node.chain_db.clone(), &chain[from], &chain[to]).await;
        assert!(ended.is_none(), "{from}..={to}: {ended:?}");
        let want: Vec<Vec<u8>> = chain[from..=to].iter().map(|b| b.2.clone()).collect();
        assert_eq!(blocks.len(), want.len(), "{from}..={to}");
        assert!(blocks == want, "{from}..={to}: the bytes differ");
    }
}

/// A chunk that cannot be read ends the session: the peer gets the blocks before
/// it and then no block that does not follow them.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_ends_the_session_rather_than_skip_blocks() {
    let (h, chain) = node_with_a_chain(2, 5).await;
    // The chunk (20 slots) of a block in the middle of the chain.
    let chunk = chain[6].0 / 20;
    let before = chain.iter().filter(|b| b.0 / 20 < chunk).count();
    assert!(before > 0, "control: blocks before the chunk");
    assert!(
        chunk < chain[LEN as usize - 3].0 / 20,
        "control: the chunk is finished"
    );
    let dir = {
        let db = h.node.chain_db.read().await;
        db.immutable_dir().unwrap().to_path_buf()
    };
    std::fs::remove_file(dir.join(format!("{chunk:05}.secondary"))).unwrap();
    for wire in [Wire::N2n, Wire::N2c] {
        let (served, ended) = follow(h.node.chain_db.clone(), wire, WirePoint::Origin).await;
        assert_eq!(
            positions(wire, &chain, &served),
            (0..before).map(Some).collect::<Vec<_>>(),
            "{wire:?}"
        );
        assert!(matches!(ended, Some(Err(_))), "{wire:?}: {ended:?}");
    }
    let (blocks, ended) = fetch(h.node.chain_db.clone(), &chain[0], &chain[chain.len() - 1]).await;
    assert!(blocks.len() <= before, "no block after the unreadable ones");
    assert!(matches!(ended, Some(Err(_))), "BlockFetch: {ended:?}");
}
