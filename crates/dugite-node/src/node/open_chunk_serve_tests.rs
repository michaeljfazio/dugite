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

use dugite_ledger::LedgerState;
use dugite_network::codec::Point as WirePoint;
use dugite_network::error::ProtocolError;
use dugite_network::mux::{Direction, MuxChannel};
use dugite_network::protocol::blockfetch::{self, server::BlockFetchServer, BlockFetchMessage};
use dugite_network::protocol::chainsync::server::{extract_header_for_chainsync, ChainSyncServer};
use dugite_network::protocol::chainsync::{self, ChainSyncMessage};
use dugite_network::protocol::local_chainsync::server::LocalChainSyncServer;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_storage::{ChainDB, SharedChainDb};
use tokio::sync::{broadcast, mpsc};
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
    let (h, chain, _) = node_with_a_chain_and_its_first_ledger(chunk_k, gap).await;
    (h, chain)
}

/// [`node_with_a_chain`] and the ledger state after its first block, of which
/// there is a snapshot too.
async fn node_with_a_chain_and_its_first_ledger(
    chunk_k: usize,
    gap: u64,
) -> (Harness, Vec<Stored>, LedgerState) {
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
    h.node.save_ledger_snapshot().await;
    let first_ledger = h.node.ledger_state.read().await.clone();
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
    (h, chain, first_ledger)
}

/// Damage a finished chunk in the middle of `chain`, which was made with a
/// `chunk_k` of 2: change a byte of its first block. Returns the chunk and the
/// position of that block.
async fn damage_a_block(h: &Harness, chain: &[Stored]) -> (u64, usize) {
    let chunk = chain[6].0 / 20;
    let first = chain.iter().position(|b| b.0 / 20 == chunk).unwrap();
    assert!(first > 0, "control: blocks before the chunk");
    assert!(
        chunk < chain[LEN as usize - 3].0 / 20,
        "control: the chunk is finished"
    );
    let dir = {
        let db = h.node.chain_db.read().await;
        db.immutable_dir().unwrap().to_path_buf()
    };
    let path = dir.join(format!("{chunk:05}.chunk"));
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[100] ^= 1;
    std::fs::write(&path, bytes).unwrap();
    (chunk, first)
}

/// Wait for the node to halt; the reason names the chunk, the slot, the cause
/// and what to do.
async fn assert_halts_on(h: &Harness, chunk: u64, slot: u64) {
    let mut halt = h.node.ledger_halt.subscribe();
    let reason = tokio::time::timeout(Duration::from_secs(30), halt.wait_for(|r| r.is_some()))
        .await
        .expect("the node halts")
        .unwrap()
        .clone()
        .unwrap();
    for part in [
        format!("chunk {chunk:05}"),
        format!("slot {slot} "),
        "CRC32 mismatch".into(),
        "Restart the node".into(),
        "mithril-import".into(),
    ] {
        assert!(reason.contains(&part), "no {part:?} in: {reason}");
    }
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
    chain_db: Arc<SharedChainDb>,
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
            // At the tip, or not a point of this chain: nothing more to serve.
            ChainSyncMessage::MsgAwaitReply | ChainSyncMessage::MsgIntersectNotFound { .. } => {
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
    chain_db: Arc<SharedChainDb>,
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

/// A peer names a stored point whose index cannot be read. Whether the point is
/// on our chain is then not known: the session ends, where "no intersection" and
/// "no blocks" would say that it is not.
#[tokio::test(flavor = "multi_thread")]
async fn a_point_whose_index_cannot_be_read_is_not_answered_as_unknown() {
    let (h, chain) = node_with_a_chain(2, 5).await;
    let (named, last) = (&chain[6], &chain[LEN as usize - 1]);
    let point = || WirePoint::Specific(named.0, *named.1.as_bytes());
    let db = || h.node.chain_db.clone();
    for wire in [Wire::N2n, Wire::N2c] {
        let (served, ended) = follow(db(), wire, point()).await;
        assert_eq!(served.len(), LEN as usize - 7, "{wire:?}: control");
        assert!(ended.is_none(), "{wire:?}: control: {ended:?}");
    }
    let (blocks, _) = fetch(db(), &chain[0], named).await;
    assert_eq!(blocks.len(), 7, "control");

    let dir = db().read().await.immutable_dir().unwrap().to_path_buf();
    std::fs::remove_file(dir.join(format!("{:05}.secondary", named.0 / 20))).unwrap();
    let unreadable = |ended: &Option<Result<(), ProtocolError>>| {
        matches!(ended, Some(Err(ProtocolError::LocalBlockUnreadable { .. })))
    };
    for wire in [Wire::N2n, Wire::N2c] {
        let (served, ended) = follow(db(), wire, point()).await;
        assert!(served.is_empty(), "{wire:?}");
        assert!(unreadable(&ended), "{wire:?}: {ended:?}");
    }
    let (blocks, ended) = fetch(db(), &chain[0], named).await;
    assert!(blocks.is_empty(), "none before the end is known");
    assert!(unreadable(&ended), "{ended:?}");
    // The points around the chunk are answered.
    let (blocks, ended) = fetch(db(), last, last).await;
    assert_eq!((blocks.len(), ended.is_none()), (1, true));
}

/// A damaged block found while serving a peer or a client stops the node, as in
/// cardano-node, and the stop leaves no clean marker. A point or a range the
/// node does not have is not damage.
#[tokio::test(flavor = "multi_thread")]
async fn damage_found_while_serving_halts_the_node_an_unknown_point_does_not() {
    for server in ["ChainSync", "LocalChainSync", "BlockFetch"] {
        let (h, chain) = node_with_a_chain(2, 5).await;
        h.node.halt_on_storage_failure().await;
        let marker = {
            let db = h.node.chain_db.read().await;
            db.immutable_dir().unwrap().join("clean")
        };
        let unknown: Stored = (chain[4].0, Hash32::from_bytes([0xEE; 32]), Vec::new());
        let last = &chain[chain.len() - 1];
        let serve = |unknown_too: bool| {
            let db = h.node.chain_db.clone();
            let (chain, unknown) = (&chain, &unknown);
            async move {
                let wire = match server {
                    "ChainSync" => Wire::N2n,
                    "LocalChainSync" => Wire::N2c,
                    _ => {
                        if unknown_too {
                            fetch(db.clone(), unknown, last).await;
                            fetch(db.clone(), &chain[0], unknown).await;
                        }
                        fetch(db, &chain[0], last).await;
                        return;
                    }
                };
                if unknown_too {
                    let point = WirePoint::Specific(unknown.0, *unknown.1.as_bytes());
                    follow(db.clone(), wire, point).await;
                }
                follow(db, wire, WirePoint::Origin).await;
            }
        };
        serve(true).await;
        h.node.flush_chain_db_for_shutdown().await;
        assert!(marker.exists(), "{server}: control: a clean stop");
        std::fs::remove_file(&marker).unwrap();
        assert!(h.node.ledger_halted().is_none(), "{server}: no damage yet");

        let (chunk, first) = damage_a_block(&h, &chain).await;
        serve(false).await;
        assert_halts_on(&h, chunk, chain[first].0).await;
        h.node.flush_chain_db_for_shutdown().await;
        assert!(!marker.exists(), "{server}: no clean marker");
    }
}

/// The node's own walks over the stored chain halt on a damaged block as well,
/// where they used to warn and read it again on the next event: the catch-up at
/// startup, the advance to a rollback target, and the replay after a rollback
/// to a snapshot. No reader but the walk itself reports the damage here.
#[tokio::test(flavor = "multi_thread")]
async fn a_walk_over_the_stored_chain_halts_on_a_damaged_block() {
    let point = |b: &Stored| Point::Specific(SlotNo(b.0), b.1);
    for walk in ["catch-up", "gap bridge", "rollback replay"] {
        let (h, chain, first_ledger) = node_with_a_chain_and_its_first_ledger(2, 5).await;
        let (chunk, first) = damage_a_block(&h, &chain).await;
        if walk == "rollback replay" {
            // Anchored off the chain, so the rollback needs the snapshot.
            let nowhere = (chain[0].0 + 1, Hash32::from_bytes([0x77; 32]));
            super::ledger_seq_undo_tests::anchor_seq_at(&h, nowhere).await;
        } else {
            *h.node.ledger_state.write().await = first_ledger;
        }
        match walk {
            "catch-up" => {
                let (_tx, rx) = tokio::sync::watch::channel(false);
                h.node.settle_chain_db_with_ledger(&rx).await;
            }
            "gap bridge" => {
                let target = point(&chain[chain.len() - 1]);
                assert!(!h.node.handle_ledger_rollback(&target).await);
            }
            _ => {
                let target = point(&chain[chain.len() - 2]);
                assert!(!h.node.handle_ledger_rollback(&target).await);
            }
        }
        assert_eq!(
            h.ledger_tip_point().await,
            point(&chain[first - 1]),
            "{walk}: the ledger is at the last block before the damage"
        );
        assert!(h.node.ledger_halted().is_some(), "{walk}");
        assert_halts_on(&h, chunk, chain[first].0).await;
    }
}

/// `run` itself watches for damage: it returns the reason as an error.
#[tokio::test(flavor = "multi_thread")]
async fn run_returns_the_storage_failure() {
    let (mut h, chain) = node_with_a_chain(2, 5).await;
    let (chunk, first) = damage_a_block(&h, &chain).await;
    let read = h.node.chain_db.read().await.get_block(&chain[first].1);
    assert!(read.unwrap().is_none());
    assert!(h.node.ledger_halted().is_none(), "nothing watches yet");
    let run = tokio::time::timeout(Duration::from_secs(60), h.node.run());
    let err = run.await.expect("the node stops").expect_err("on an error");
    let err = err.to_string();
    assert!(err.contains(&format!("chunk {chunk:05}")), "{err}");
    assert!(err.contains("storage failure: "), "{err}");
    assert!(!err.contains("ledger halted"), "{err}");
}

/// Damage found by the last reader before a stop is still the reason of the stop.
/// A ledger halt that follows does not replace it, nor the other way round.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_reason_to_halt_is_kept() {
    for ledger_first in [false, true] {
        let (h, chain) = node_with_a_chain(2, 5).await;
        if ledger_first {
            h.node.halt_ledger("It is stuck.", "Do this.");
        }
        let (_, first) = damage_a_block(&h, &chain).await;
        let read = h.node.chain_db.read().await.get_block(&chain[first].1);
        assert!(read.unwrap().is_none());
        // Nothing watches: the shutdown flush itself looks.
        h.node.flush_chain_db_for_shutdown().await;
        h.node.halt_ledger("It fell behind.", "Do that.");
        let reason = h.node.ledger_halted().expect("a reason");
        let kept = if ledger_first {
            "ledger halted: It is stuck. Do this."
        } else {
            "storage failure: "
        };
        assert!(reason.starts_with(kept), "{reason}");
    }
}

/// Close the node's ChainDB and open it again as `Node::new` does.
async fn restart_chain_db(h: &Harness, n: usize) {
    let path = h.dir.path().join("chain-db-open-chunk");
    let config = dugite_storage::StorageConfig::default().immutable;
    let mut db = h.node.chain_db.write().await;
    // The directory is locked while it is open.
    let elsewhere = h.dir.path().join(format!("elsewhere-{n}"));
    *db = ChainDB::open_with_config(&elsewhere, &config, 2).expect("open ChainDB");
    *db = ChainDB::open_with_genesis_parents(
        &path,
        &config,
        2,
        dugite_storage::chain_db::immutable_chunk_size(2),
        &[],
        super::stored_body_bound_to_header,
    )
    .expect("open ChainDB again");
}

/// A peer reads a damaged block of an older chunk. The node halts and moves
/// nothing more to the ImmutableDB. The next start cuts the chain there, the
/// blocks come back (from the VolatileDB's log if they are still in it, from a
/// peer if not), and the peer that asks again is served all of them. Two more
/// restarts change nothing.
#[tokio::test(flavor = "multi_thread")]
async fn after_a_halt_the_next_start_repairs_the_chain_and_serves_the_block() {
    for still_in_the_log in [true, false] {
        let (mut h, mut chain) = node_with_a_chain(2, 5).await;
        // Blocks that the shutdown flush would move.
        h.node.volatile_retain_override = Some(1_000);
        for n in LEN + 1..=LEN + 4 {
            let (slot, prev, _) = chain[chain.len() - 1];
            let (slot, hash) = super::startup_replay_tests::extend(&mut h, slot + 5, n, prev).await;
            let cbor = h.node.chain_db.read().await.get_block(&hash).unwrap();
            chain.push((slot, hash, cbor.expect("a stored block")));
        }
        if !still_in_the_log {
            h.node.chain_db.write().await.compact_volatile_wal();
        }
        let (chunk, first) = damage_a_block(&h, &chain).await;
        h.node.halt_on_storage_failure().await;
        let stored = |h: &Harness| {
            let db = h.node.chain_db.clone();
            async move { db.read().await.get_immutable_tip_point() }
        };
        let tip = stored(&h).await;
        let last = chain.len() - 1;
        fetch(h.node.chain_db.clone(), &chain[0], &chain[last]).await;
        assert_halts_on(&h, chunk, chain[first].0).await;
        h.node.flush_chain_db_for_shutdown().await;
        assert_eq!(stored(&h).await, tip, "nothing is moved after the failure");
        assert_eq!(h.node.chain_db.read().await.volatile_block_count(), 6);

        restart_chain_db(&h, 0).await;
        if !still_in_the_log {
            assert_eq!(
                stored(&h).await.and_then(|p| p.hash().copied()),
                Some(chain[first - 1].1),
                "the chain ends before the damage"
            );
            let queue = h.node.chain_sel_handle.clone().expect("a ChainSelQueue");
            for (n, (slot, hash, cbor)) in chain.iter().enumerate().skip(first) {
                let (no, prev) = (n as u64 + 1, chain[n - 1].1);
                let no = dugite_primitives::time::BlockNo(no);
                // A peer's copy. Those that are still stored are selected with the last
                // one that is not.
                queue
                    .submit_block(*hash, SlotNo(*slot), no, prev, cbor.clone())
                    .await
                    .expect("the queue runs");
            }
            let tip = h.node.chain_db.read().await.get_tip_info();
            assert_eq!(tip.unwrap().1, chain[last].1);
        }
        for restart in 1..=3 {
            let db = h.node.chain_db.clone();
            let (blocks, ended) = fetch(db, &chain[0], &chain[last]).await;
            assert!(ended.is_none(), "restart {restart}: {ended:?}");
            let expected: Vec<_> = chain.iter().map(|b| b.2.clone()).collect();
            assert!(blocks == expected, "restart {restart}: every block");
            let db = h.node.chain_db.read().await;
            assert!(db.storage_failure().borrow().is_none());
            drop(db);
            restart_chain_db(&h, restart).await;
        }
    }
}

/// A flush that fails part-way has still moved blocks: the chain fragment must
/// start at the new ImmutableDB tip. The node stops, and the next start moves the rest.
#[tokio::test(flavor = "multi_thread")]
async fn a_flush_that_fails_part_way_is_followed_by_the_usual_upkeep() {
    let mut h = Harness::new_with(PV, 2, dugite_storage::StorageConfig::default()).await;
    let path = h.dir.path().join("chain-db-open-chunk");
    let config = dugite_storage::StorageConfig::default();
    *h.node.chain_db.write().await =
        ChainDB::open_with_config(&path, &config.immutable, 2).expect("open ChainDB");
    h.node.volatile_retain_override = Some(1_000);
    let mut tip = h.bootstrap(Era::Conway, PV).await;
    let first_chunk = tip.0 / 20;
    for n in 2..=LEN {
        tip = super::startup_replay_tests::extend(&mut h, tip.0 + 5, n, tip.1).await;
    }
    h.node.volatile_retain_override = Some(2);
    // The first chunk cannot be finished: its primary index cannot be written.
    let primary = path.join(format!("immutable/{first_chunk:05}.primary"));
    std::fs::create_dir(&primary).unwrap();
    h.node.run_background_maintenance().await;
    let immutable_tip = {
        let db = h.node.chain_db.read().await;
        db.get_immutable_tip_point().expect("some blocks moved")
    };
    assert_eq!(immutable_tip.slot().unwrap().0 / 20, first_chunk);
    assert_eq!(
        *h.node.chain_fragment.read().await.anchor(),
        immutable_tip,
        "the fragment follows the blocks that moved"
    );
    let reason = h.node.ledger_halted().expect("the node stops");
    let start = "storage failure: the ImmutableDB ";
    assert!(reason.starts_with(start), "{reason}");

    // The cause is gone, and still nothing moves before the next start.
    std::fs::remove_dir(&primary).unwrap();
    let left = h.node.chain_db.read().await.volatile_block_count();
    assert!(left > 2, "control: {left}");
    h.node.run_background_maintenance().await;
    let mut db = h.node.chain_db.write().await;
    assert_eq!(db.volatile_block_count(), left);
    let elsewhere = h.dir.path().join("another-chain-db");
    drop(std::mem::replace(
        &mut *db,
        ChainDB::open(&elsewhere).expect("open"),
    ));
    let mut db = ChainDB::open_with_config(&path, &config.immutable, 2).expect("open ChainDB");
    assert_eq!(db.volatile_block_count(), left);
    db.shown().flush_to_immutable().expect("flush");
    assert_eq!(db.volatile_block_count(), 2, "the rest moved");
}

/// A hole in the selected chain stops the node: the running copy as well as the
/// one at shutdown copy nothing over it, and the reason says what to do.
#[tokio::test(flavor = "multi_thread")]
async fn a_hole_in_the_chain_to_copy_halts_the_node() {
    for at_shutdown in [false, true] {
        let (mut h, chain) = node_with_a_chain(2, 5).await;
        h.node.volatile_retain_override = Some(1_000);
        let (mut slot, mut hash, _) = chain[chain.len() - 1].clone();
        for n in LEN + 1..=LEN + 3 {
            (slot, hash) = super::startup_replay_tests::extend(&mut h, slot + 5, n, hash).await;
        }
        let before = {
            let mut db = h.node.chain_db.write().await;
            assert_eq!(db.volatile_block_count(), 5, "control");
            db.remove_volatile_block(&chain[chain.len() - 1].1);
            db.get_immutable_tip()
        };
        assert!(h.node.ledger_halted().is_none(), "control");
        if at_shutdown {
            h.node.flush_chain_db_for_shutdown().await;
        } else {
            h.node.volatile_retain_override = Some(2);
            h.node.run_background_maintenance().await;
        }
        let reason = h.node.ledger_halted().expect("the node halts");
        assert!(reason.starts_with("storage failure: "), "{reason}");
        assert!(
            reason.contains("does not follow the ImmutableDB"),
            "{reason}"
        );
        assert!(reason.contains("Restart the node"), "{reason}");
        let db = h.node.chain_db.read().await;
        assert_eq!(db.get_immutable_tip(), before, "nothing was copied");
        assert_eq!(db.volatile_block_count(), 4);
        if !at_shutdown {
            let visible = &h.node.visible_chain;
            visible.assert_one_fault("does not connect");
        }
    }
}

/// Out of file descriptors is the one cause for which the operator must do
/// something else than restart: the message names the limit, and no import.
#[tokio::test(flavor = "multi_thread")]
async fn the_halt_names_the_open_files_limit_when_that_is_the_cause() {
    for (code, limit) in [
        (libc::EMFILE, true),
        (libc::ENFILE, true),
        (libc::EIO, false),
    ] {
        let (halt, reason) = tokio::sync::watch::channel(None);
        let failure = dugite_storage::StorageFailure {
            chunk: 7,
            first_slot: 1,
            last_slot: 2,
            reason: std::io::Error::from_raw_os_error(code).to_string(),
            os_error: Some(code),
        };
        super::halt_for_storage_failure(&halt, &failure);
        let reason = reason.borrow().clone().expect("a reason");
        assert_eq!(reason.contains("`ulimit -n`"), limit, "{reason}");
        assert_eq!(reason.contains("LimitNOFILE"), limit, "{reason}");
        assert_eq!(reason.contains("mithril-import"), !limit, "{reason}");
    }
}
