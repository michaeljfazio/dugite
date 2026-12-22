//! A peer more than k blocks behind us loses our ChainSync client, not its
//! connection.
//!
//! `ForkTooDeep` is a clean end of ChainSync (ouroboros-consensus 5.5.0.0
//! `ChainSync/Client.hs` L1079-1081). `peerMonitoringLoop` (ouroboros-network
//! 2.1.1.0 `PeerStateActions.hs` L744-748) answers the clean end of a hot
//! protocol with `deactivatePeerConnection`: the other hot protocols get to
//! their `Done` states and the peer is warm, with a delay before its next
//! promotion and no failure. Our responders are not touched. These tests run
//! the node's own tasks against a remote over a real duplex TCP connection.

use super::connection_lifecycle::tests::{
    has_candidate, lifecycle_on, rollbacks_counted, use_up_the_deactivate_timeout,
};
use super::connection_lifecycle::{ConnectionLifecycleManager, PeerFailureKind};
use super::networking::{NodePeerManager, PeerManagerConfig};
use super::peer_connection::PeerConnection;
use dugite_network::codec::Point;
use dugite_network::peer::governor::{
    Governor, GovernorAction, GovernorConfig, LocalRootGroupTarget,
};
use dugite_network::peer::manager::{PeerSource, PeerState};
use dugite_network::protocol::chainsync::{decode_message, encode_message, ChainSyncMessage};
use dugite_network::MuxChannel;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

const MAGIC: u64 = 764_824_073;
const K: u64 = 40;
/// Our chain: blocks 1..=100, slot = block number.
const OUR_LEN: u64 = 100;

fn hash(n: u64) -> Hash32 {
    let mut b = [0x5a; 32];
    b[24..].copy_from_slice(&n.to_be_bytes());
    Hash32::from_bytes(b)
}

/// `[era, [header, bodies, witnesses, aux data, invalid txs]]`, as far as the
/// ChainSync server looks. The header is `[n]`.
fn block(n: u64) -> Vec<u8> {
    vec![
        0x82, 0x07, 0x85, 0x81, 0x18, n as u8, 0x80, 0x80, 0xa0, 0x80,
    ]
}

/// Who opened the connection. An inbound duplex one runs the same clients.
#[derive(Clone, Copy, Debug)]
enum Opened {
    ByUs,
    ByThem,
}

struct Us {
    lc: ConnectionLifecycleManager,
    failures: tokio::sync::mpsc::Receiver<(SocketAddr, PeerFailureKind)>,
    pm: NodePeerManager,
    chain: Arc<RwLock<dugite_storage::ChainDB>>,
    _db: tempfile::TempDir,
}

/// The remote's responder ends, played by hand.
struct Remote {
    conn: PeerConnection,
    chainsync: MuxChannel,
    blockfetch: MuxChannel,
    tx: MuxChannel,
}

impl Us {
    fn new() -> Self {
        Self::with_chain(OUR_LEN)
    }

    fn with_chain(len: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut db = dugite_storage::ChainDB::open(dir.path()).unwrap();
        for n in 1..=len {
            let prev = if n == 1 { Hash32::ZERO } else { hash(n - 1) };
            db.add_block(hash(n), SlotNo(n), BlockNo(n), prev, block(n))
                .unwrap();
        }
        let mut ledger = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        ledger.tip = dugite_primitives::block::Tip {
            point: dugite_primitives::block::Point::Specific(SlotNo(len), hash(len)),
            block_number: BlockNo(len),
        };
        let chain = Arc::new(RwLock::new(db));
        let (lc, failures) = lifecycle_on(
            chain.clone(),
            Arc::new(RwLock::new(ledger)),
            crate::genesis_peer_state::PeerStateRegistry::new(),
            K,
            true,
        );
        Self {
            lc,
            failures,
            pm: NodePeerManager::new(PeerManagerConfig::default()),
            chain,
            _db: dir,
        }
    }

    /// A hot peer whose responders the test plays.
    async fn hot_peer(&mut self, opened: Opened) -> (SocketAddr, Remote) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = listener.local_addr().unwrap();
        let accept = async {
            let (stream, peer) = listener.accept().await.unwrap();
            let conn = PeerConnection::accept(stream, peer, MAGIC, false, true)
                .await
                .unwrap();
            (peer, conn)
        };
        let (dialled, (peer, accepted)) = tokio::join!(
            PeerConnection::connect(listen, MAGIC, false, true, None, None),
            accept
        );
        let dialled = dialled.unwrap();
        let (addr, mut conn) = match opened {
            Opened::ByUs => {
                self.pm.inner.add_peer(listen, PeerSource::Ledger);
                self.lc
                    .register_warm_connection(listen, dialled, 1.0, &mut self.pm)
                    .unwrap();
                (listen, accepted)
            }
            Opened::ByThem => {
                self.lc
                    .register_inbound_connection(peer, accepted, 1.0, &mut self.pm)
                    .await
                    .unwrap();
                (peer, dialled)
            }
        };
        self.lc.promote_to_hot(addr, &mut self.pm).await.unwrap();
        let remote = Remote {
            chainsync: conn.chainsync_server_channel.take().unwrap(),
            blockfetch: conn.blockfetch_server_channel.take().unwrap(),
            tx: conn.txsubmission_server_channel.take().unwrap(),
            conn,
        };
        (addr, remote)
    }

    /// Take the reports of our protocols and sweep the connections, as
    /// `Node::run` does, until the peer can be promoted again some day or its
    /// connection is gone.
    async fn settle(&mut self, addr: SocketAddr) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            while let Ok((from, kind)) = self.failures.try_recv() {
                self.lc.peer_reported(from, kind, &mut self.pm).await;
            }
            self.lc.cleanup_dead_connections(&mut self.pm).await;
            self.lc.close_idle_connections(&mut self.pm).await;
            if !self.lc.has_connection(&addr) || self.promotes_after(addr, Duration::from_secs(131))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the hot protocols have not ended");
    }

    fn assert_warm_on_the_same_connection(&self, addr: SocketAddr, remote: &Remote) {
        assert!(self.lc.has_connection(&addr), "the connection is kept");
        assert!(remote.conn.is_alive(), "the remote's end is up");
        let peer = self.pm.inner.get_peer(&addr).unwrap();
        assert_eq!(peer.state, PeerState::Warm);
        assert_eq!(peer.failure_count, 0, "no failure is counted");
    }

    /// Whether the governor promotes `addr`, a local root below its hot
    /// valency, `after` from now.
    fn promotes_after(&self, addr: SocketAddr, after: Duration) -> bool {
        let group = LocalRootGroupTarget {
            members: [addr].into_iter().collect(),
            warm_valency: 1,
            hot_valency: 1,
        };
        Governor::new(GovernorConfig::default())
            .compute_actions_with_blp_at(
                Instant::now() + after,
                &self.pm.inner,
                &[group],
                &Default::default(),
                &Default::default(),
                None,
                &Default::default(),
            )
            .iter()
            .any(|a| matches!(a, GovernorAction::PromoteToHot(p) if *p == addr))
    }
}

async fn recv(ch: &mut MuxChannel) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(5), ch.recv())
        .await
        .expect("a message from our client")
        .expect("the connection is up")
        .to_vec()
}

impl Remote {
    async fn expect_find_intersect(&mut self) -> Vec<Point> {
        match decode_message(&recv(&mut self.chainsync).await).unwrap() {
            ChainSyncMessage::MsgFindIntersect(points) => points,
            other => panic!("expected MsgFindIntersect, got {other:?}"),
        }
    }

    async fn send_chainsync(&mut self, msg: ChainSyncMessage) {
        self.chainsync.send(encode_message(&msg)).await.unwrap();
    }

    /// `MsgIntersectNotFound` to every offer, until the client ends.
    async fn refuse_every_point(&mut self) {
        self.expect_find_intersect().await;
        loop {
            self.send_chainsync(ChainSyncMessage::MsgIntersectNotFound {
                tip_slot: 500,
                tip_hash: [0x77; 32],
                tip_block_number: 500,
            })
            .await;
            match decode_message(&recv(&mut self.chainsync).await).unwrap() {
                ChainSyncMessage::MsgFindIntersect(_) => {}
                ChainSyncMessage::MsgDone => return,
                other => panic!("{other:?}"),
            }
        }
    }

    async fn expect_chainsync_done(&mut self) {
        let msg = decode_message(&recv(&mut self.chainsync).await).unwrap();
        assert!(matches!(msg, ChainSyncMessage::MsgDone), "{msg:?}");
    }

    /// BlockFetch and TxSubmission2 get to their `Done` states:
    /// `MsgClientDone`, and `MsgDone` in answer to a blocking request, the only
    /// place where a TxSubmission2 client may send it.
    async fn expect_the_others_done(&mut self) {
        assert_eq!(recv(&mut self.blockfetch).await, [0x81, 0x01]);
        assert_eq!(recv(&mut self.tx).await, [0x81, 0x06], "MsgInit");
        // MsgRequestTxIds(blocking, ack 0, req 3).
        self.tx
            .send(vec![0x84, 0x00, 0xf5, 0x00, 0x03])
            .await
            .unwrap();
        assert_eq!(recv(&mut self.tx).await, [0x81, 0x04], "MsgDone");
    }
}

/// `MsgIntersectNotFound`: Haskell's `ForkTooDeep`, a clean end of ChainSync
/// (ouroboros-consensus 5.5.0.0 `ChainSync/Client.hs` L1079-1081) with a
/// re-promotion delay of 120 s (`Node/ExitPolicy.hs`). The same connection
/// carries the next ChainSync.
#[tokio::test(flavor = "multi_thread")]
async fn fork_too_deep_leaves_the_peer_warm_for_two_minutes() {
    for opened in [Opened::ByUs, Opened::ByThem] {
        let mut us = Us::new();
        let (addr, mut remote) = us.hot_peer(opened).await;
        remote.refuse_every_point().await;
        remote.expect_the_others_done().await;
        us.settle(addr).await;
        us.assert_warm_on_the_same_connection(addr, &remote);

        assert!(!us.promotes_after(addr, Duration::from_secs(1)));
        assert!(!us.promotes_after(addr, Duration::from_secs(115)));
        assert!(us.promotes_after(addr, Duration::from_secs(131)));

        us.lc.promote_to_hot(addr, &mut us.pm).await.unwrap();
        remote.expect_find_intersect().await;
        assert_eq!(recv(&mut remote.tx).await, [0x81, 0x06], "a new MsgInit");
    }
}

/// A peer whose only common point is below our last k blocks is `ForkTooDeep`
/// too: Haskell offers no such point.
#[tokio::test(flavor = "multi_thread")]
async fn an_intersection_below_the_k_window_leaves_the_peer_warm() {
    let mut us = Us::new();
    let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
    let offered = remote.expect_find_intersect().await;
    assert!(offered.contains(&Point::Origin), "{offered:?}");
    remote
        .send_chainsync(ChainSyncMessage::MsgIntersectFound {
            point: Point::Origin,
            tip_slot: 500,
            tip_hash: [0x77; 32],
            tip_block_number: 500,
        })
        .await;
    remote.expect_chainsync_done().await;
    remote.expect_the_others_done().await;
    us.settle(addr).await;
    us.assert_warm_on_the_same_connection(addr, &remote);
    assert!(!us.promotes_after(addr, Duration::from_secs(115)));
    assert!(
        !has_candidate(&us.lc, addr).await,
        "nothing to select a chain anchored at genesis from"
    );
}

/// A relay's case: a node that is syncing from us, more than k blocks behind,
/// goes on syncing from us on the same connection while our own ChainSync
/// client gives up on it.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_syncing_from_us_goes_on_while_our_client_gives_up() {
    for opened in [Opened::ByThem, Opened::ByUs] {
        let mut us = Us::new();
        let (addr, mut remote) = us.hot_peer(opened).await;
        let mut sync = remote.conn.chainsync_client_channel.take().unwrap();
        let find = ChainSyncMessage::MsgFindIntersect(vec![Point::Origin]);
        sync.send(encode_message(&find)).await.unwrap();
        let found = decode_message(&recv(&mut sync).await).unwrap();
        assert!(matches!(found, ChainSyncMessage::MsgIntersectFound { .. }));
        assert_eq!(first_rollback(&mut sync).await, Point::Origin);
        assert_eq!(next_header(&mut sync).await, 1);

        // Its own chain is still at genesis.
        remote.expect_find_intersect().await;
        remote
            .send_chainsync(ChainSyncMessage::MsgIntersectFound {
                point: Point::Origin,
                tip_slot: 1,
                tip_hash: *hash(1).as_bytes(),
                tip_block_number: 1,
            })
            .await;
        remote.expect_chainsync_done().await;
        assert_eq!(next_header(&mut sync).await, 2, "while our clients stop");
        remote.expect_the_others_done().await;
        us.settle(addr).await;
        us.assert_warm_on_the_same_connection(addr, &remote);
        for n in 3..=OUR_LEN {
            assert_eq!(next_header(&mut sync).await, n);
        }
    }
}

/// While the other protocols stop, the peer is warm and is left alone. If they
/// do not in 300 s, or one fails, the connection is closed as a failure.
#[tokio::test(flavor = "multi_thread")]
async fn protocols_that_do_not_stop_cleanly_end_the_connection() {
    for fails in [false, true] {
        let mut us = Us::new();
        let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
        remote.refuse_every_point().await;
        assert_eq!(recv(&mut remote.blockfetch).await, [0x81, 0x01]);
        // No blocking request comes, so TxSubmission2 cannot end.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let (from, kind) = us.failures.try_recv().expect("reported");
        us.lc.peer_reported(from, kind, &mut us.pm).await;
        us.lc.cleanup_dead_connections(&mut us.pm).await;
        us.assert_warm_on_the_same_connection(addr, &remote);
        assert!(!us.promotes_after(addr, Duration::from_secs(1000)));

        if fails {
            remote.tx.send(vec![0x81, 0x18, 0x63]).await.unwrap();
        } else {
            use_up_the_deactivate_timeout(&mut us.lc, addr);
        }
        us.settle(addr).await;
        assert!(!us.lc.has_connection(&addr), "the connection is closed");
        assert_eq!(us.pm.inner.get_peer(&addr).unwrap().failure_count, 1);
    }
}

async fn request_next(sync: &mut MuxChannel) -> ChainSyncMessage {
    sync.send(encode_message(&ChainSyncMessage::MsgRequestNext))
        .await
        .unwrap();
    decode_message(&recv(sync).await).unwrap()
}

/// The number in the next header that our server sends.
async fn next_header(sync: &mut MuxChannel) -> u64 {
    match request_next(sync).await {
        ChainSyncMessage::MsgRollForward { header, .. } => u64::from(*header.last().unwrap()),
        other => panic!("expected a header, got {other:?}"),
    }
}

/// Where our server rolls a client back to before its first header.
async fn first_rollback(sync: &mut MuxChannel) -> Point {
    match request_next(sync).await {
        ChainSyncMessage::MsgRollBackward { point, .. } => point,
        other => panic!("expected MsgRollBackward, got {other:?}"),
    }
}

/// From the node's own ChainDB, wherever in it the intersection is. Blocks up
/// to 60 are in the ImmutableDB.
#[tokio::test(flavor = "multi_thread")]
async fn our_server_starts_with_a_rollback_to_the_intersection() {
    for n in [0, 5, 60, 90, OUR_LEN] {
        let mut us = Us::new();
        {
            let mut db = us.chain.write().await;
            db.flush_to_immutable_batch_retain(K, 60).unwrap();
            // Lookups by slot do not see the chunk that is being written (#1966).
            // This call goes away with that defect.
            db.persist().unwrap();
            assert_eq!(db.get_immutable_tip().block_number, BlockNo(60));
        }
        let (_, mut remote) = us.hot_peer(Opened::ByThem).await;
        let mut sync = remote.conn.chainsync_client_channel.take().unwrap();
        let point = match n {
            0 => Point::Origin,
            _ => Point::Specific(n, *hash(n).as_bytes()),
        };
        let find = ChainSyncMessage::MsgFindIntersect(vec![point.clone()]);
        sync.send(encode_message(&find)).await.unwrap();
        let found = decode_message(&recv(&mut sync).await).unwrap();
        assert!(matches!(found, ChainSyncMessage::MsgIntersectFound { .. }));
        assert_eq!(first_rollback(&mut sync).await, point);
        if n < OUR_LEN {
            assert_eq!(next_header(&mut sync).await, n + 1);
        } else {
            let reply = request_next(&mut sync).await;
            assert!(
                matches!(reply, ChainSyncMessage::MsgAwaitReply),
                "{reply:?}"
            );
        }
    }
}

/// Our own client takes the first rollback as part of the intersection: no
/// failure, and not one of the rollbacks that are counted.
#[tokio::test(flavor = "multi_thread")]
async fn our_client_does_not_count_the_first_rollback() {
    let mut us = Us::new();
    let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
    remote.expect_find_intersect().await;
    let point = Point::Specific(OUR_LEN, *hash(OUR_LEN).as_bytes());
    let (tip_slot, tip_hash) = (OUR_LEN, *hash(OUR_LEN).as_bytes());
    let tip_block_number = OUR_LEN;
    remote
        .send_chainsync(ChainSyncMessage::MsgIntersectFound {
            point: point.clone(),
            tip_slot,
            tip_hash,
            tip_block_number,
        })
        .await;
    for counted in [0, 1] {
        let msg = decode_message(&recv(&mut remote.chainsync).await).unwrap();
        assert!(matches!(msg, ChainSyncMessage::MsgRequestNext), "{msg:?}");
        assert_eq!(rollbacks_counted(&us.lc), 0);
        remote
            .send_chainsync(ChainSyncMessage::MsgRollBackward {
                point: point.clone(),
                tip_slot,
                tip_hash,
                tip_block_number,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(rollbacks_counted(&us.lc), counted);
    }
    assert!(has_candidate(&us.lc, addr).await);
    assert!(us.failures.try_recv().is_err());
    assert_eq!(us.pm.inner.get_peer(&addr).unwrap().failure_count, 0);
}

/// Within k blocks of genesis a peer that has only genesis is followed: we can
/// still switch to its chain. Two nodes started together on a new network
/// would otherwise never sync from each other.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_at_genesis_is_followed_within_k_blocks_of_it() {
    let mut us = Us::with_chain(K - 1);
    let (addr, mut remote) = us.hot_peer(Opened::ByThem).await;
    remote.expect_find_intersect().await;
    remote
        .send_chainsync(ChainSyncMessage::MsgIntersectFound {
            point: Point::Origin,
            tip_slot: 0,
            tip_hash: [0; 32],
            tip_block_number: 0,
        })
        .await;
    let msg = decode_message(&recv(&mut remote.chainsync).await).unwrap();
    assert!(matches!(msg, ChainSyncMessage::MsgRequestNext), "{msg:?}");
    assert!(has_candidate(&us.lc, addr).await);
    assert!(us.failures.try_recv().is_err());
}
