//! Hot protocols that end cleanly leave the peer warm, on the same connection.
//!
//! `ChainSyncClientResult` (ouroboros-consensus 5.5.0.0 `ChainSync/Client.hs`)
//! lists the clean ends of ChainSync. `peerMonitoringLoop` (ouroboros-network
//! 2.1.1.0 `PeerStateActions.hs` L744-748) answers the clean end of a hot
//! protocol with `deactivatePeerConnection`: the other hot protocols get to
//! their `Done` states and the peer is warm, with a delay before its next
//! promotion and no failure. A demotion by the governor runs the same function.
//! Our responders are not touched. These tests run the node's own tasks against
//! a remote over a real duplex TCP connection.

use super::client_error_tests::Log;
use super::connection_lifecycle::tests::{
    announce_big_blocks, announce_block, has_candidate, header_at, lifecycle_on, remove_candidate,
    rollbacks_counted, set_active_slots_and_csj, take_fetched_blocks,
    use_up_the_deactivate_timeout,
};
use super::connection_lifecycle::{ConnectionLifecycleManager, LifecycleError, PeerFailureKind};
use super::local_root_duplex_tests::assert_gives_the_wait;
use super::networking::{LocalRootGroupInfo, NodePeerManager, PeerManagerConfig};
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
/// Our chain: blocks 1..=100.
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
#[derive(Clone, Copy, Debug, PartialEq)]
enum Opened {
    ByUs,
    ByThem,
}

/// The slot of block `n`. Blocks 30 and 40 end a chunk (21,600 slots) of the
/// ImmutableDB: the ChainSync client also offers the last block of older chunks.
fn slot(n: u64) -> u64 {
    let chunk = match n {
        0..=30 => 0,
        31..=40 => 1,
        _ => 2,
    };
    chunk * 21_600 + n
}

fn point(n: u64) -> Point {
    Point::Specific(slot(n), *hash(n).as_bytes())
}

struct Us {
    lc: ConnectionLifecycleManager,
    failures: tokio::sync::mpsc::Receiver<(SocketAddr, PeerFailureKind)>,
    pm: NodePeerManager,
    chain: Arc<dugite_storage::SharedChainDb>,
    /// The peers that the Genesis rules look at.
    registry: Arc<crate::genesis_peer_state::PeerStateRegistry>,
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
        Self::with_chain(OUR_LEN, 0)
    }

    /// `len` blocks, the first `immutable` of them in the ImmutableDB.
    fn with_chain(len: u64, immutable: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut db = dugite_storage::ChainDB::open(dir.path()).unwrap();
        let old: Vec<_> = (1..=immutable).map(|n| (hash(n), block(n))).collect();
        let batch: Vec<_> = old
            .iter()
            .zip(1..)
            .map(|((h, cbor), n)| (SlotNo(slot(n)), h, BlockNo(n), cbor.as_slice(), false))
            .collect();
        db.put_blocks_batch(&batch).unwrap();
        for n in immutable + 1..=len {
            let prev = if n == 1 { Hash32::ZERO } else { hash(n - 1) };
            db.add_block(hash(n), SlotNo(slot(n)), BlockNo(n), prev, block(n))
                .unwrap();
        }
        db.shown();
        let mut ledger = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        ledger.tip = dugite_primitives::block::Tip {
            point: dugite_primitives::block::Point::Specific(SlotNo(slot(len)), hash(len)),
            block_number: BlockNo(len),
        };
        let chain = Arc::new(dugite_storage::SharedChainDb::new(db));
        let registry = crate::genesis_peer_state::PeerStateRegistry::new();
        let (lc, failures) = lifecycle_on(
            chain.clone(),
            Arc::new(RwLock::new(ledger)),
            registry.clone(),
            K,
        );
        Self {
            lc,
            failures,
            pm: NodePeerManager::new(PeerManagerConfig::default()),
            chain,
            registry,
            _db: dir,
        }
    }

    /// A duplex connection: the end that dialled, with the address it dialled,
    /// and the end that accepted, with the address it sees.
    async fn connect() -> ((SocketAddr, PeerConnection), (SocketAddr, PeerConnection)) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = listener.local_addr().unwrap();
        let accept = async {
            let (stream, peer) = listener.accept().await.unwrap();
            let conn = PeerConnection::accept(stream, peer, MAGIC, false, true)
                .await
                .unwrap();
            (peer, conn)
        };
        let (dialled, accepted) = tokio::join!(
            PeerConnection::connect(listen, MAGIC, false, true, None, None),
            accept
        );
        ((listen, dialled.unwrap()), accepted)
    }

    /// A hot peer whose responders the test plays.
    async fn hot_peer(&mut self, opened: Opened) -> (SocketAddr, Remote) {
        let (addr, conn) = self.warm_peer(opened).await;
        (addr, self.promote(addr, conn).await)
    }

    /// Promote the peer, whose end of the connection is `conn`.
    async fn promote(&mut self, addr: SocketAddr, mut conn: PeerConnection) -> Remote {
        self.lc.promote_to_hot(addr, &mut self.pm).await.unwrap();
        Remote {
            chainsync: conn.chainsync_server_channel.take().unwrap(),
            blockfetch: conn.blockfetch_server_channel.take().unwrap(),
            tx: conn.txsubmission_server_channel.take().unwrap(),
            conn,
        }
    }

    /// A warm peer, and its end of the connection.
    async fn warm_peer(&mut self, opened: Opened) -> (SocketAddr, PeerConnection) {
        let ((listen, dialled), (peer, accepted)) = Self::connect().await;
        match opened {
            Opened::ByUs => {
                self.pm.inner.add_peer(listen, PeerSource::Ledger);
                self.lc
                    .register_warm_connection(listen, dialled, 1.0, &mut self.pm)
                    .await
                    .unwrap();
                (listen, accepted)
            }
            Opened::ByThem => {
                // Known already: one that is not is forgotten with its connection.
                self.pm.inner.add_peer(peer, PeerSource::Ledger);
                self.lc
                    .register_inbound_connection(peer, accepted, 1.0, &mut self.pm)
                    .await
                    .unwrap();
                assert_eq!(self.state(peer), PeerState::Cold);
                self.lc.promote_to_warm(peer, &mut self.pm).await.unwrap();
                (peer, dialled)
            }
        }
    }

    /// The peer's end `old` hangs up, and before we notice the peer connects
    /// again with the same addresses. Returns its new end.
    async fn reconnect(&mut self, addr: SocketAddr, old: &mut PeerConnection) -> PeerConnection {
        let before = self.lc.connection_count();
        old.shutdown().await;
        let ((_, theirs), (_, mut ours)) = Self::connect().await;
        ours.local_addr = old.addr;
        self.lc
            .register_inbound_connection(addr, ours, 1.0, &mut self.pm)
            .await
            .unwrap();
        assert_eq!(self.lc.connection_count(), before, "the same addresses");
        theirs
    }

    /// A dial of ours has completed.
    async fn register_dial(
        &mut self,
        addr: SocketAddr,
        conn: PeerConnection,
    ) -> Result<(), LifecycleError> {
        self.lc
            .register_warm_connection(addr, conn, 1.0, &mut self.pm)
            .await
    }

    /// The client of a removed connection is cancelled with it, and ends by itself a
    /// little later.
    async fn client_is_gone(&self, addr: SocketAddr, csj: &crate::csj::CsjRegistry) {
        let start = Instant::now();
        while self.registry.get(&addr).is_some() || csj.role_of(&addr).is_some() {
            assert!(start.elapsed() < Duration::from_secs(5), "it still runs");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Take the reports of our protocols and sweep the connections, as
    /// `Node::run` does.
    async fn sweep(&mut self) {
        while let Ok((from, kind)) = self.failures.try_recv() {
            self.lc.peer_reported(from, kind, &mut self.pm).await;
        }
        self.lc.cleanup_dead_connections(&mut self.pm).await;
        self.lc.close_idle_connections(&mut self.pm).await;
    }

    /// Sweep until the peer can be promoted again some day or its connection is
    /// gone.
    async fn settle(&mut self, addr: SocketAddr) {
        self.settle_within(addr, Duration::from_secs(5)).await;
    }

    async fn settle_within(&mut self, addr: SocketAddr, limit: Duration) {
        let start = Instant::now();
        while start.elapsed() < limit {
            self.sweep().await;
            if !self.lc.has_connection(&addr)
                || self.promotes_after(addr, Duration::from_secs(1000))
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
        self.promoted_of(&[addr], 1, after) == [addr]
    }

    /// Which of the local roots `members`, of which `hot` are to be hot, the
    /// governor promotes `after` from now.
    fn promoted_of(&self, members: &[SocketAddr], hot: usize, after: Duration) -> Vec<SocketAddr> {
        self.governor_wants(members, hot, after)
            .into_iter()
            .filter_map(|a| match a {
                GovernorAction::PromoteToHot(p) => Some(p),
                _ => None,
            })
            .collect()
    }

    /// Whether the governor takes the cold local root `addr` when `passed` of its delay is
    /// over. The delay is held against the real clock, so its end is moved instead.
    fn takes_again_after(&mut self, addr: SocketAddr, passed: Duration) -> bool {
        let end = |pm: &mut NodePeerManager, to| {
            let peer = pm.inner.get_peer_mut(&addr).unwrap();
            std::mem::replace(&mut peer.next_connect_after, to)
        };
        let at = end(&mut self.pm, None).expect("a delay");
        end(&mut self.pm, Some(at - passed));
        let actions = self.governor_wants(&[addr], 1, Duration::ZERO);
        end(&mut self.pm, Some(at));
        actions
            .iter()
            .any(|a| matches!(a, GovernorAction::PromoteToWarm(p) if *p == addr))
    }

    /// What the governor does `after` from now with the local roots `members`, of which
    /// `hot` are to be hot.
    fn governor_wants(
        &self,
        members: &[SocketAddr],
        hot: usize,
        after: Duration,
    ) -> Vec<GovernorAction> {
        let group = LocalRootGroupTarget {
            members: members.iter().copied().collect(),
            warm_valency: members.len(),
            hot_valency: hot,
        };
        Governor::new(GovernorConfig::default()).compute_actions_with_blp_at(
            Instant::now() + after,
            &self.pm.inner,
            &[group],
            &Default::default(),
            &Default::default(),
            None,
            &Default::default(),
        )
    }

    /// A second connection with the peer at `addr`, opened by the peer. Returns
    /// the peer's end.
    async fn pair_with(&mut self, addr: SocketAddr) -> PeerConnection {
        let ((_, theirs), (_, ours)) = Self::connect().await;
        self.lc
            .register_inbound_connection(addr, ours, 1.0, &mut self.pm)
            .await
            .unwrap();
        assert_eq!(self.lc.connection_count(), 2);
        theirs
    }

    /// Announce `n` blocks to our BlockFetch client, and wait for its two
    /// requests: it asks for the next range when the first is answered.
    async fn two_ranges_in_flight(&self, addr: SocketAddr, remote: &mut Remote, n: u8) {
        let tip = (slot(OUR_LEN), *hash(OUR_LEN).as_bytes());
        announce_big_blocks(&self.lc, addr, tip, n).await;
        for _ in 0..2 {
            let request = recv(&mut remote.blockfetch).await;
            assert_eq!(request[..2], [0x83, 0x00], "MsgRequestRange");
        }
    }

    /// The peer is cold, and connected again after `delay` seconds plus 0.1 to 4 s: 10
    /// for an error (`repromoteErrorDelay`). 0: at once.
    #[track_caller]
    fn assert_cold(&self, addr: SocketAddr, delay: u64) {
        let peer = self.pm.inner.get_peer(&addr).unwrap();
        assert_eq!(peer.state, PeerState::Cold);
        let wait = peer
            .next_connect_after
            .map(|at| at.saturating_duration_since(Instant::now()).as_secs());
        if delay > 0 {
            let range = delay - 5..=delay + 4;
            assert!(wait.is_some_and(|w| range.contains(&w)), "{wait:?}");
        } else {
            assert_eq!(wait.unwrap_or(0), 0);
        }
    }

    /// The governor promotes the peer again, over the connection it has with us.
    async fn promote_again(&mut self, addr: SocketAddr) {
        let connections = self.lc.connection_count();
        self.lc.promote_to_warm(addr, &mut self.pm).await.unwrap();
        self.lc.promote_to_hot(addr, &mut self.pm).await.unwrap();
        assert_eq!(self.lc.connection_count(), connections, "not dialled");
    }

    fn failures_of(&self, addr: SocketAddr) -> u32 {
        self.pm.inner.get_peer(&addr).unwrap().failure_count
    }

    async fn demote(&mut self, addr: SocketAddr) {
        self.lc
            .handle_governor_action(GovernorAction::DemoteToWarm(addr), &mut self.pm)
            .await;
    }

    fn state(&self, addr: SocketAddr) -> PeerState {
        self.pm.inner.get_peer(&addr).unwrap().state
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
        self.refuse_from_here().await;
    }

    async fn refuse_from_here(&mut self) {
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

    /// Agree on our block `n`, with a chain of our blocks up to `tip`.
    async fn intersect_at(&mut self, n: u64, tip: u64) {
        self.send_chainsync(ChainSyncMessage::MsgIntersectFound {
            point: point(n),
            tip_slot: slot(tip),
            tip_hash: *hash(tip).as_bytes(),
            tip_block_number: tip,
        })
        .await;
    }

    async fn roll_back_to(&mut self, n: u64, tip: u64) {
        self.send_chainsync(ChainSyncMessage::MsgRollBackward {
            point: point(n),
            tip_slot: slot(tip),
            tip_hash: *hash(tip).as_bytes(),
            tip_block_number: tip,
        })
        .await;
    }

    /// The requests our client sends now.
    async fn count_requests(&mut self) -> usize {
        let mut n = 0;
        while let Ok(msg) =
            tokio::time::timeout(Duration::from_millis(300), self.chainsync.recv()).await
        {
            let msg = decode_message(&msg.unwrap()).unwrap();
            assert!(matches!(msg, ChainSyncMessage::MsgRequestNext), "{msg:?}");
            n += 1;
        }
        n
    }

    /// Follow our chain to a tip `ahead` of ours and roll back to the
    /// intersection, our tip. Returns how many requests are unanswered.
    async fn stream_from_our_tip(&mut self, ahead: u64) -> usize {
        self.expect_find_intersect().await;
        self.intersect_at(OUR_LEN, OUR_LEN + ahead).await;
        assert_eq!(self.count_requests().await, 1);
        self.roll_back_to(OUR_LEN, OUR_LEN + ahead).await;
        self.count_requests().await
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

/// A peer without any of our last k blocks is `ForkTooDeep`, a peer on a chain
/// anchored at genesis too: Haskell offers no such point. One that claims an
/// intersection there has failed (`InvalidIntersection`), and its connection is
/// closed.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_shares_only_genesis_with_us_is_left_warm() {
    let mut us = Us::new();
    let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
    let offered = remote.expect_find_intersect().await;
    assert!(!offered.contains(&Point::Origin), "{offered:?}");
    remote.refuse_from_here().await;
    remote.expect_the_others_done().await;
    us.settle(addr).await;
    us.assert_warm_on_the_same_connection(addr, &remote);
    // It is not our governor that demoted it.
    assert!(!us.pm.inner.get_peer(&addr).unwrap().is_tepid());
    assert!(!us.promotes_after(addr, Duration::from_secs(115)));
    assert!(
        !has_candidate(&us.lc, addr).await,
        "nothing to select a chain anchored at genesis from"
    );

    let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
    remote.expect_find_intersect().await;
    remote
        .send_chainsync(ChainSyncMessage::MsgIntersectFound {
            point: Point::Origin,
            tip_slot: 500,
            tip_hash: [0x77; 32],
            tip_block_number: 500,
        })
        .await;
    us.settle(addr).await;
    assert!(!us.lc.has_connection(&addr), "the connection is closed");
    assert_eq!(us.failures_of(addr), 1);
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
        remote.refuse_every_point().await;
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
            db.shown().flush_to_immutable_batch_retain(K, 60).unwrap();
            // Lookups by slot do not see the chunk that is being written (#1966).
            // This call goes away with that defect.
            db.persist().unwrap();
            assert_eq!(db.get_immutable_tip().block_number, BlockNo(60));
        }
        let (_, mut remote) = us.hot_peer(Opened::ByThem).await;
        let mut sync = remote.conn.chainsync_client_channel.take().unwrap();
        let point = match n {
            0 => Point::Origin,
            _ => point(n),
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
    let point = point(OUR_LEN);
    let (tip_slot, tip_hash) = (slot(OUR_LEN), *hash(OUR_LEN).as_bytes());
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
    let mut us = Us::with_chain(K - 1, 0);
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

/// A peer below our immutable tip, whatever the mode: we offer only our last k
/// blocks, as Haskell does, so it finds no intersection. The client used to
/// offer older points, and took the rollback to one of them, with which every
/// server starts, for a failure.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_below_our_immutable_tip_is_left_warm() {
    let mut us = Us::with_chain(OUR_LEN, 50);
    let (addr, mut remote) = us.hot_peer(Opened::ByThem).await;
    let offered = remote.expect_find_intersect().await;
    let oldest = slot(OUR_LEN - K);
    assert!(
        offered
            .iter()
            .all(|p| matches!(p, Point::Specific(s, _) if *s >= oldest)),
        "{offered:?}"
    );
    remote.refuse_from_here().await;
    remote.expect_the_others_done().await;
    us.settle(addr).await;
    us.assert_warm_on_the_same_connection(addr, &remote);
    assert!(!us.promotes_after(addr, Duration::from_secs(115)));
    assert!(us.promotes_after(addr, Duration::from_secs(131)));
}

/// `RolledBackPastIntersection`: below our immutable tip, and more than k blocks
/// back. The client collects every outstanding reply before `MsgDone`
/// (`terminateAfterDrain`), and the peer waits 180 s. Meanwhile it is no
/// candidate, neither for chain selection nor for the Genesis rules or CSJ.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_past_the_intersection_leaves_the_peer_warm_for_three_minutes() {
    for (immutable, back_to) in [(50, 30), (0, 10)] {
        let mut us = Us::with_chain(OUR_LEN, immutable);
        let csj = crate::csj::CsjRegistry::new(true, 1000);
        // One block per slot: more than 2k slots back is too far.
        set_active_slots_and_csj(&mut us.lc, (1, 1), csj.clone());
        let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
        let outstanding = remote.stream_from_our_tip(10).await;
        assert!(outstanding > 2, "test setup: requests in flight");
        assert!(has_candidate(&us.lc, addr).await);
        assert!(us.registry.get(&addr).is_some());
        assert!(csj.role_of(&addr).is_some());

        remote.roll_back_to(back_to, OUR_LEN + 10).await;
        for _ in 0..outstanding - 2 {
            remote.roll_back_to(OUR_LEN, OUR_LEN + 10).await;
        }
        assert_eq!(remote.count_requests().await, 0, "one reply is missing");
        us.sweep().await;
        assert_eq!(us.state(addr), PeerState::Hot, "until the client returns");
        assert!(!has_candidate(&us.lc, addr).await);
        assert!(us.registry.get(&addr).is_none());
        assert!(csj.role_of(&addr).is_none());

        remote.roll_back_to(OUR_LEN, OUR_LEN + 10).await;
        remote.expect_chainsync_done().await;
        remote.expect_the_others_done().await;
        us.settle(addr).await;
        us.assert_warm_on_the_same_connection(addr, &remote);
        assert!(!us.promotes_after(addr, Duration::from_secs(175)));
        assert!(us.promotes_after(addr, Duration::from_secs(191)));
    }
}

/// Our immutable tip passes the intersection before the server's first rollback
/// to it. The rollback ends nothing; the next header has our client look for a
/// new intersection in the same session. A peer that has none of the new points
/// is left warm: `NoMoreIntersection`, with a delay of 120 s
/// (`rollForward`, ouroboros-consensus 5.5.0.0 `ChainSync/Client.hs` L1493-1514).
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_with_no_new_intersection_after_our_immutable_tip_passed_it_is_left_warm() {
    let mut us = Us::new();
    let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
    remote.expect_find_intersect().await;
    remote.intersect_at(70, OUR_LEN).await;
    assert_eq!(remote.count_requests().await, 1);
    let immutable = {
        let mut db = us.chain.write().await;
        db.shown()
            .flush_to_immutable_batch_retain(20, 1_000)
            .unwrap();
        db.get_immutable_tip_point().unwrap()
    };
    assert_eq!(immutable.slot(), Some(SlotNo(slot(80))), "test setup");
    remote.roll_back_to(70, OUR_LEN).await;
    let unanswered = remote.count_requests().await;
    assert!(unanswered >= 1, "the session goes on");

    remote
        .send_chainsync(ChainSyncMessage::MsgRollForward {
            header: header_at(71, slot(71), Some(*hash(70).as_bytes())).0,
            tip_slot: slot(OUR_LEN),
            tip_hash: *hash(OUR_LEN).as_bytes(),
            tip_block_number: OUR_LEN,
        })
        .await;
    // Our client asks again once it has an answer to every request.
    for _ in 1..unanswered {
        remote.roll_back_to(70, OUR_LEN).await;
    }
    remote.refuse_every_point().await;
    remote.expect_the_others_done().await;
    us.settle(addr).await;
    us.assert_warm_on_the_same_connection(addr, &remote);
    assert!(!us.promotes_after(addr, Duration::from_secs(115)));
    assert!(us.promotes_after(addr, Duration::from_secs(131)));
}

/// Several hot peers roll back past the intersection at once, as after a long
/// fork of our own. Those that answer are warm at once, and those that keep
/// silent lose their connection after 10 s, the limit for a reply in Haskell
/// (`timeLimitsChainSync`, `shortWait`). Either way the governor fills their
/// places with others.
#[tokio::test(flavor = "multi_thread")]
async fn other_peers_take_the_places_of_those_that_rolled_back_too_far() {
    for silent in [false, true] {
        let mut us = Us::with_chain(OUR_LEN, 50);
        let (a, mut remote_a) = us.hot_peer(Opened::ByUs).await;
        let (b, mut remote_b) = us.hot_peer(Opened::ByUs).await;
        let (c, mut remote_c) = us.hot_peer(Opened::ByUs).await;
        assert_eq!(remote_c.stream_from_our_tip(0).await, 1);
        // Without this answer it would lose its connection after 10 s too.
        remote_c
            .send_chainsync(ChainSyncMessage::MsgAwaitReply)
            .await;
        us.pm.inner.demote_to_warm(&c);
        let promoted = |us: &Us| us.promoted_of(&[a, b, c], 2, Duration::ZERO);
        assert!(promoted(&us).is_empty(), "test setup: a and b are hot");

        let mut unanswered = Vec::new();
        for remote in [&mut remote_a, &mut remote_b] {
            unanswered.push(remote.stream_from_our_tip(10).await - 1);
            remote.roll_back_to(30, OUR_LEN + 10).await;
        }
        let start = Instant::now();
        if !silent {
            for (remote, n) in [&mut remote_a, &mut remote_b].into_iter().zip(unanswered) {
                for _ in 0..n {
                    remote.roll_back_to(OUR_LEN, OUR_LEN + 10).await;
                }
                remote.expect_chainsync_done().await;
            }
        }
        while promoted(&us) != [c] || silent && [a, b].iter().any(|addr| us.lc.has_connection(addr))
        {
            assert!(
                start.elapsed() < Duration::from_secs(if silent { 13 } else { 5 }),
                "the places of a and b are not filled"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
            us.sweep().await;
        }
        for addr in [a, b] {
            assert_eq!(us.lc.has_connection(&addr), !silent);
            let failures = us.pm.inner.get_peer(&addr).unwrap().failure_count;
            assert_eq!(failures, u32::from(silent));
        }
        if silent {
            assert!(start.elapsed() > Duration::from_secs(9), "not at once");
        }
    }
}

/// A demotion by the governor waits for the answer a peer at the tip owes us,
/// which comes with its next block. The peer is warm on the same connection,
/// also when the peer opened it, and needs no delay.
#[tokio::test(flavor = "multi_thread")]
async fn a_governor_demotion_waits_for_the_peer_at_the_tip() {
    for opened in [Opened::ByUs, Opened::ByThem] {
        let mut us = Us::new();
        let (addr, mut remote) = us.hot_peer(opened).await;
        assert_eq!(remote.stream_from_our_tip(0).await, 1);
        remote.send_chainsync(ChainSyncMessage::MsgAwaitReply).await;
        us.demote(addr).await;
        remote.expect_the_others_done().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        us.sweep().await;
        us.assert_warm_on_the_same_connection(addr, &remote);
        assert!(us.pm.inner.get_peer(&addr).unwrap().is_tepid());
        assert!(!has_candidate(&us.lc, addr).await);
        // Nothing may be started on it yet, and trying does no harm.
        assert!(!us.promotes_after(addr, Duration::from_secs(1000)));
        us.lc
            .handle_governor_action(GovernorAction::PromoteToHot(addr), &mut us.pm)
            .await;
        us.assert_warm_on_the_same_connection(addr, &remote);

        remote.roll_back_to(OUR_LEN, OUR_LEN).await;
        remote.expect_chainsync_done().await;
        us.settle(addr).await;
        us.assert_warm_on_the_same_connection(addr, &remote);
        assert!(us.promotes_after(addr, Duration::ZERO));
        us.lc.promote_to_hot(addr, &mut us.pm).await.unwrap();
        remote.expect_find_intersect().await;
    }
}

/// A demotion by the governor that fails makes the peer cold, and counts no
/// failure against it (`Governor/ActivePeers.hs` `jobDemoteActivePeer`).
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_governor_demotion_counts_no_failure() {
    for how in [
        "bad TxSubmission2",
        "bad ChainSync",
        "MsgAwaitReply twice",
        "silent",
    ] {
        let mut us = Us::new();
        let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
        assert_eq!(remote.stream_from_our_tip(0).await, 1);
        if how == "MsgAwaitReply twice" {
            remote.send_chainsync(ChainSyncMessage::MsgAwaitReply).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        us.demote(addr).await;
        us.assert_warm_on_the_same_connection(addr, &remote);
        match how {
            "bad TxSubmission2" => {
                // Undecodable, where a request may come.
                remote.tx.send(vec![0x81, 0x18, 0x63]).await.unwrap();
                remote.roll_back_to(OUR_LEN, OUR_LEN).await;
            }
            // The client's message, where it waits for a reply.
            "bad ChainSync" => remote.send_chainsync(ChainSyncMessage::MsgDone).await,
            "MsgAwaitReply twice" => remote.send_chainsync(ChainSyncMessage::MsgAwaitReply).await,
            _ => use_up_the_deactivate_timeout(&mut us.lc, addr),
        }
        us.settle(addr).await;
        assert!(!us.lc.has_connection(&addr), "the connection is gone");
        assert!(!matches!(us.state(addr), PeerState::Warm | PeerState::Hot));
        let failures = us.pm.inner.get_peer(&addr).unwrap().failure_count;
        assert_eq!(failures, 0, "{how}");
    }
}

/// Nor does a peer that hangs up while it is demoted, or whose protocols fail one
/// after the other: that is one death, and only its first report finds the
/// demotion in progress.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_lost_during_a_governor_demotion_counts_no_failure() {
    for in_flight in [false, true] {
        for hangs_up in [true, false] {
            let mut us = Us::new();
            let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
            assert_eq!(remote.stream_from_our_tip(0).await, 1);
            if in_flight {
                us.two_ranges_in_flight(addr, &mut remote, 2).await;
            }
            us.demote(addr).await;
            us.assert_warm_on_the_same_connection(addr, &remote);
            if hangs_up {
                remote.conn.shutdown().await;
            } else {
                // Undecodable: each protocol that reads it reports a failure.
                let bad = vec![0x81, 0x18, 0x63];
                remote.chainsync.send(bad.clone()).await.unwrap();
                if in_flight {
                    remote.blockfetch.send(bad).await.unwrap();
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            us.settle(addr).await;
            // Whatever is reported after the connection is gone.
            tokio::time::sleep(Duration::from_millis(200)).await;
            us.sweep().await;
            assert!(!us.lc.has_connection(&addr), "the connection is gone");
            let case = format!("in flight {in_flight}, hangs up {hangs_up}");
            assert!(
                !matches!(us.state(addr), PeerState::Warm | PeerState::Hot),
                "{case}"
            );
            assert_eq!(us.failures_of(addr), 0, "{case}");
        }
    }
}

/// The sweep finds the dead connection before the report of a bad block that came
/// on it is read.
#[tokio::test(flavor = "multi_thread")]
async fn a_report_after_the_sweep_of_a_peer_lost_in_a_demotion_counts_no_failure() {
    let mut us = Us::new();
    let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
    assert_eq!(remote.stream_from_our_tip(0).await, 1);
    let number = us.lc.connection_numbers(addr)[0];
    us.demote(addr).await;
    remote.conn.shutdown().await;
    let start = Instant::now();
    while us.lc.has_connection(&addr) {
        assert!(start.elapsed() < Duration::from_secs(5), "it is swept");
        us.lc.cleanup_dead_connections(&mut us.pm).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    us.lc
        .peer_reported(addr, PeerFailureKind::ProtocolFault(number), &mut us.pm)
        .await;
    us.sweep().await;
    assert_eq!(us.failures_of(addr), 0);
}

/// The density rule's verdict is about the connection whose headers it saw. A peer
/// that has connected again before the verdict is read keeps its new connection, and
/// the end of the old one stays its only failure.
#[tokio::test(flavor = "multi_thread")]
async fn a_verdict_on_the_density_is_about_a_connection_that_lives() {
    let mut us = Us::new();
    let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
    assert_eq!(remote.stream_from_our_tip(0).await, 1);
    let judged = us.registry.get(&addr).unwrap().connection();
    assert_eq!(us.lc.connection_numbers(addr), [judged]);

    remote.conn.shutdown().await;
    us.settle(addr).await;
    us.sweep().await;
    assert!(!us.lc.has_connection(&addr));
    let ((_, new), (_, ours)) = Us::connect().await;
    us.lc
        .register_inbound_connection(addr, ours, 1.0, &mut us.pm)
        .await
        .unwrap();
    let failures = us.failures_of(addr);
    assert!(!us.lc.fail_connection(addr, judged, &mut us.pm).await);
    assert!(new.is_alive() && us.lc.has_connection(&addr));
    assert_eq!(us.failures_of(addr), failures);

    let number = us.lc.connection_numbers(addr)[0];
    assert!(us.lc.fail_connection(addr, number, &mut us.pm).await);
    assert!(!us.lc.has_connection(&addr));
}

/// The same loss without a demotion is one failure.
#[tokio::test(flavor = "multi_thread")]
async fn a_hot_peer_that_hangs_up_counts_one_failure() {
    let mut us = Us::new();
    let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
    assert_eq!(remote.stream_from_our_tip(0).await, 1);
    remote.conn.shutdown().await;
    us.settle(addr).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    us.sweep().await;
    assert!(!us.lc.has_connection(&addr));
    assert_eq!(us.failures_of(addr), 1);
}

/// Two connections with one peer, ours and theirs. The one with the hot
/// protocols dies while they stop, and the other lives: the peer is cold, and can be
/// promoted again over it, after ChainSync's delay unless the governor was demoting it.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_loses_the_stopping_connection_of_two_can_be_promoted() {
    for by_governor in [true, false] {
        let mut us = Us::new();
        let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
        let other = us.pair_with(addr).await;
        if by_governor {
            assert_eq!(remote.stream_from_our_tip(0).await, 1);
            us.demote(addr).await;
        } else {
            remote.refuse_every_point().await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            us.sweep().await;
        }
        assert_eq!(us.state(addr), PeerState::Warm);
        assert!(!us.promotes_after(addr, Duration::from_secs(1000)));

        remote.conn.shutdown().await;
        // Not `settle`: a cold peer is not promoted to hot, and the other connection is
        // closed when it has been idle for 5 s.
        let start = Instant::now();
        while us.lc.connection_count() == 2 {
            assert!(start.elapsed() < Duration::from_secs(4), "not swept");
            tokio::time::sleep(Duration::from_millis(20)).await;
            us.sweep().await;
        }
        assert_eq!(us.lc.connection_count(), 1, "the other connection is kept");
        assert!(other.is_alive());
        assert_eq!(us.failures_of(addr), u32::from(!by_governor));
        us.assert_cold(addr, if by_governor { 0 } else { 120 });
        us.promote_again(addr).await;
        assert_eq!(us.state(addr), PeerState::Hot);
    }
}

/// A peer whose chain is of no use to us cannot shorten the delay by hanging up, neither
/// while the protocols stop nor when they have stopped, and it is warm.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_hangs_up_after_its_chain_was_refused_waits_as_long() {
    for stopped in [false, true] {
        let mut us = Us::new();
        let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
        remote.refuse_every_point().await;
        if stopped {
            remote.expect_the_others_done().await;
            us.settle(addr).await;
        } else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            us.sweep().await;
        }
        assert_eq!(us.state(addr), PeerState::Warm);
        assert_eq!(us.failures_of(addr), 0);

        remote.conn.shutdown().await;
        let start = Instant::now();
        while us.lc.connection_count() > 0 {
            assert!(start.elapsed() < Duration::from_secs(5), "not swept");
            tokio::time::sleep(Duration::from_millis(20)).await;
            us.sweep().await;
        }
        assert_eq!(us.failures_of(addr), 1);
        us.assert_cold(addr, 120);
    }
}

/// The hot connection of two dies though nobody asked it to stop, while headers
/// stream or while the server waits for its next block. The peer is cold, nothing of
/// the dead client is left, and the other connection takes the next run, after the
/// delay of an error.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_loses_the_hot_connection_of_two_is_cold_and_keeps_the_other() {
    for at_tip in [false, true] {
        let mut us = Us::new();
        let csj = crate::csj::CsjRegistry::new(true, 1000);
        set_active_slots_and_csj(&mut us.lc, (1, 20), csj.clone());
        let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
        let mut other = us.pair_with(addr).await;
        if at_tip {
            assert_eq!(remote.stream_from_our_tip(0).await, 1);
            remote.send_chainsync(ChainSyncMessage::MsgAwaitReply).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        } else {
            assert!(remote.stream_from_our_tip(10).await > 1);
            assert!(csj.role_of(&addr).is_some(), "test setup");
        }
        assert!(has_candidate(&us.lc, addr).await, "test setup");
        assert!(us.registry.get(&addr).is_some(), "test setup");
        assert_eq!(us.pm.hot_peer_count(), 1, "test setup");

        remote.conn.shutdown().await;
        let start = Instant::now();
        while us.lc.connection_count() == 2 {
            assert!(start.elapsed() < Duration::from_secs(5), "not swept");
            tokio::time::sleep(Duration::from_millis(20)).await;
            us.lc.cleanup_dead_connections(&mut us.pm).await;
        }
        us.assert_cold(addr, 10);
        assert_eq!(us.failures_of(addr), 1, "at tip: {at_tip}");
        assert_eq!(us.pm.hot_peer_count(), 0);
        assert!(!has_candidate(&us.lc, addr).await);
        us.client_is_gone(addr, &csj).await;

        // The governor waits for the 10 to 14 s, though the peer is still connected.
        assert_eq!(us.lc.connection_count(), 1, "the peer's own");
        assert!(!us.takes_again_after(addr, Duration::from_secs(5)));
        assert!(us.takes_again_after(addr, Duration::from_secs(15)));
        us.promote_again(addr).await;
        assert_eq!(us.pm.hot_peer_count(), 1);
        let mut chainsync = other.chainsync_server_channel.take().unwrap();
        let find = decode_message(&recv(&mut chainsync).await).unwrap();
        assert!(matches!(find, ChainSyncMessage::MsgFindIntersect(_)));
    }
}

/// As above, but the hot connection dies of an error of a client or of a panic in
/// it. The delay is the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_whose_hot_connection_of_two_fails_waits_on_the_other() {
    for panics in [true, false] {
        let mut us = Us::new();
        let (addr, remote) = us.hot_peer(Opened::ByUs).await;
        let other = us.pair_with(addr).await;
        if panics {
            us.lc.a_hot_client_panics(addr);
        } else {
            // Undecodable.
            let bad = vec![0x81, 0x18, 0x63];
            remote.chainsync.send(bad).await.unwrap();
        }
        let start = Instant::now();
        while us.lc.connection_count() == 2 {
            assert!(start.elapsed() < Duration::from_secs(5), "not swept");
            tokio::time::sleep(Duration::from_millis(20)).await;
            us.sweep().await;
        }
        assert!(
            other.is_alive(),
            "only the connection that failed is closed"
        );
        us.sweep().await;
        assert_eq!(us.failures_of(addr), 1, "one failure for one death");
        us.assert_cold(addr, 10);
    }
}

/// The peer's hot connection dies again and again, and each time it has another one.
/// cardano-node forgets a peer that is not a root at the sixth failure in a row
/// (`KnownPeers.reportFailures`); the connection it still has stays its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_with_two_connections_is_forgotten_after_too_many_failures() {
    for (source, failures, forgotten) in [
        (PeerSource::Ledger, 4, false),
        (PeerSource::Ledger, 5, true),
        (PeerSource::Topology, 5, false),
    ] {
        let mut us = Us::new();
        let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
        let _other = us.pair_with(addr).await;
        let peer = us.pm.inner.get_peer_mut(&addr).unwrap();
        peer.source = source;
        peer.failure_count = failures;
        us.pm.add_big_ledger_peer(addr);

        remote.conn.shutdown().await;
        let start = Instant::now();
        while us.lc.connection_count() == 2 {
            assert!(start.elapsed() < Duration::from_secs(5), "not swept");
            tokio::time::sleep(Duration::from_millis(20)).await;
            us.sweep().await;
        }
        // The Honest Availability Assumption and the limit on eagerness do not count it.
        assert_eq!(us.pm.active_big_ledger_peer_count(), 0);
        let known = us.pm.inner.get_peer(&addr).is_some();
        assert_eq!(known, !forgotten, "{source:?} after {failures} failures");
        assert_eq!(us.lc.connection_count(), 1);
        assert_eq!(us.pm.big_ledger_peers().contains(&addr), !forgotten);
        if !forgotten {
            assert_eq!(us.failures_of(addr), failures + 1);
            assert_eq!(us.state(addr), PeerState::Cold);
        }
    }
}

/// How many peers count as outbound and as inbound.
fn directions(us: &Us) -> (usize, usize) {
    (us.pm.outbound_peer_count(), us.pm.inbound_peer_count())
}

/// The direction of a peer is that of its connections, whichever came first and
/// whichever is lost.
#[tokio::test(flavor = "multi_thread")]
async fn the_direction_of_a_peer_is_that_of_its_connections() {
    for first in [Opened::ByUs, Opened::ByThem] {
        for lost in [Opened::ByUs, Opened::ByThem] {
            let mut us = Us::new();
            let (addr, mut one) = us.warm_peer(first).await;
            let mut two = match first {
                Opened::ByUs => {
                    assert_eq!(directions(&us), (1, 0));
                    us.pair_with(addr).await
                }
                Opened::ByThem => {
                    assert_eq!(directions(&us), (1, 1), "our governor has taken it");
                    let ((_, ours), (_, theirs)) = Us::connect().await;
                    us.lc
                        .register_warm_connection(addr, ours, 1.0, &mut us.pm)
                        .await
                        .unwrap();
                    theirs
                }
            };
            let case = format!("{first:?} first, {lost:?} lost");
            assert_eq!(directions(&us), (1, 1), "{case}");
            assert_eq!(us.pm.fresh_inbound_count(), 0, "we dialled it: {case}");

            let (dies, lives) = if first == lost {
                (&mut one, &two)
            } else {
                (&mut two, &one)
            };
            dies.shutdown().await;
            let start = Instant::now();
            while us.lc.connection_count() == 2 {
                assert!(start.elapsed() < Duration::from_secs(5), "not swept");
                tokio::time::sleep(Duration::from_millis(20)).await;
                us.sweep().await;
            }
            assert!(lives.is_alive());
            let left = match (first, lost) {
                // Our governor had not taken the peer's own.
                (Opened::ByUs, Opened::ByUs) => (0, 1),
                (Opened::ByThem, Opened::ByUs) => (1, 1),
                (_, Opened::ByThem) => (1, 0),
            };
            assert_eq!(directions(&us), left, "{case}");
        }
    }
}

/// The same when we close the idle one of the two.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_whose_idle_connection_we_close_is_outbound() {
    let mut us = Us::new();
    let (addr, _one) = us.warm_peer(Opened::ByUs).await;
    let _two = us.pair_with(addr).await;
    assert_eq!(directions(&us), (1, 1));
    us.lc.set_idle_timeout(Duration::ZERO);
    us.sweep().await;
    assert_eq!(us.lc.connection_count(), 1, "ours is in use");
    assert_eq!(directions(&us), (1, 0));
}

/// While only trusted peers may be promoted, the others are refused by a rule of
/// our own. That is no failure of the peer.
#[tokio::test(flavor = "multi_thread")]
async fn a_promotion_that_our_policy_refuses_is_no_failure() {
    let mut us = Us::new();
    let (addr, conn) = us.warm_peer(Opened::ByUs).await;
    us.lc.store_sync_trusted_clamp(Some(Default::default()));
    us.lc
        .handle_governor_action(GovernorAction::PromoteToHot(addr), &mut us.pm)
        .await;
    assert!(us.lc.has_connection(&addr), "the connection is kept");
    assert!(conn.is_alive());
    assert_eq!(us.state(addr), PeerState::Warm);
    assert_eq!(us.failures_of(addr), 0);

    us.lc.store_sync_trusted_clamp(None);
    us.lc
        .handle_governor_action(GovernorAction::PromoteToHot(addr), &mut us.pm)
        .await;
    assert_eq!(us.state(addr), PeerState::Hot);

    // Nor is it one of a cold peer.
    let cold: SocketAddr = "127.0.0.1:9".parse().unwrap();
    us.pm.inner.add_peer(cold, PeerSource::Ledger);
    us.lc.store_sync_trusted_clamp(Some(Default::default()));
    us.lc
        .handle_governor_action(GovernorAction::PromoteToWarm(cold), &mut us.pm)
        .await;
    assert_eq!(us.failures_of(cold), 0);
}

impl Us {
    /// The peer is a local root that is not `trustable`.
    fn make_untrusted_root(&mut self, addr: SocketAddr) {
        self.pm.add_local_root_group(LocalRootGroupInfo {
            name: "relay".into(),
            addrs: vec![addr],
            hot_valency: 1,
            warm_valency: 1,
            diffusion_mode: None,
            behind_firewall: false,
            trustable: false,
        });
    }

    /// What `Node::run` does at a tick while only trusted peers are allowed.
    async fn clamp_tick(&mut self) {
        for addr in self.pm.untrusted_established_outbound() {
            self.lc
                .handle_governor_action(GovernorAction::DemoteToCold(addr), &mut self.pm)
                .await;
        }
        self.sweep().await;
    }
}

/// While only trusted peers are allowed, we stop following a relay that is not
/// one, and it goes on following us on the same connection, whoever opened it
/// (`ConnectionManager/Core.hs` L1968-1986: `DuplexState` to `InboundState
/// Duplex`). It is no established peer of ours then, until it is promoted again.
#[tokio::test(flavor = "multi_thread")]
async fn a_relay_that_the_clamp_refuses_goes_on_following_us() {
    let both = [Opened::ByThem, Opened::ByUs];
    // Nor does it matter whether it is a local root.
    for (opened, root) in both.into_iter().flat_map(|o| [(o, true), (o, false)]) {
        let mut us = Us::new();
        let (addr, conn) = us.warm_peer(opened).await;
        if root {
            us.make_untrusted_root(addr);
        }
        let mut remote = us.promote(addr, conn).await;
        super::idle_inbound_tests::answer_pings(&mut remote.conn);
        let mut sync = remote.conn.chainsync_client_channel.take().unwrap();
        let find = ChainSyncMessage::MsgFindIntersect(vec![Point::Origin]);
        sync.send(encode_message(&find)).await.unwrap();
        let found = decode_message(&recv(&mut sync).await).unwrap();
        assert!(matches!(found, ChainSyncMessage::MsgIntersectFound { .. }));
        assert_eq!(first_rollback(&mut sync).await, Point::Origin);
        assert_eq!(us.pm.untrusted_established_outbound(), [addr], "{opened:?}");

        us.lc.store_sync_trusted_clamp(Some(Default::default()));
        us.clamp_tick().await;
        us.assert_warm_on_the_same_connection(addr, &remote);
        assert_eq!(next_header(&mut sync).await, 1, "while our clients stop");
        remote.refuse_every_point().await;
        remote.expect_the_others_done().await;
        let start = Instant::now();
        while !us.pm.untrusted_established_outbound().is_empty() {
            assert!(start.elapsed() < Duration::from_secs(5), "{opened:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
            us.clamp_tick().await;
        }
        us.clamp_tick().await;
        assert!(us.lc.has_connection(&addr) && remote.conn.is_alive());
        assert_eq!(us.state(addr), PeerState::Cold);
        assert_eq!(us.failures_of(addr), 0);
        assert_eq!(directions(&us), (0, 1), "{opened:?}");
        for n in 2..=OUR_LEN {
            assert_eq!(next_header(&mut sync).await, n);
        }

        us.lc.store_sync_trusted_clamp(None);
        us.lc.promote_to_warm(addr, &mut us.pm).await.unwrap();
        us.lc.promote_to_hot(addr, &mut us.pm).await.unwrap();
        assert_eq!(us.lc.connection_count(), 1, "not dialled");
        remote.expect_find_intersect().await;
        assert_eq!(us.pm.untrusted_established_outbound(), [addr], "{opened:?}");
    }
}

/// Of a peer that does not use us, the clamp closes the connection that we
/// opened. One that the peer opened is closed when it has been idle, though the
/// peer is a local root.
#[tokio::test(flavor = "multi_thread")]
async fn the_clamp_closes_what_the_peer_does_not_use() {
    let mut us = Us::new();
    let (addr, ours) = us.warm_peer(Opened::ByUs).await;
    us.make_untrusted_root(addr);
    let _ours = us.promote(addr, ours).await;
    let _theirs = us.pair_with(addr).await;
    us.lc.store_sync_trusted_clamp(Some(Default::default()));
    us.lc.set_idle_timeout(Duration::from_secs(1000));
    us.clamp_tick().await;
    assert_eq!(
        us.lc.connection_count(),
        1,
        "the one that we opened is closed"
    );
    assert_eq!(us.lc.inbound_connection_count(), 1);
    assert_eq!(us.state(addr), PeerState::Cold);
    assert_eq!(directions(&us), (0, 1));
    assert!(us.pm.untrusted_established_outbound().is_empty());

    us.lc.set_idle_timeout(Duration::ZERO);
    us.clamp_tick().await;
    assert!(!us.lc.has_connection(&addr), "idle");

    let mut us = Us::new();
    let (addr, conn) = us.warm_peer(Opened::ByUs).await;
    us.make_untrusted_root(addr);
    let _remote = us.promote(addr, conn).await;
    us.lc.store_sync_trusted_clamp(Some(Default::default()));
    us.clamp_tick().await;
    assert!(!us.lc.has_connection(&addr), "nobody uses it");
    assert_eq!(us.failures_of(addr), 0);
}

/// The candidate of a connection that was closed is gone, and its client does not
/// put it back: nobody would remove it again. Neither with the next header nor
/// with the answer to its first message.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_does_not_put_back_the_candidate_that_was_removed() {
    let mut us = Us::new();
    let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
    remote.expect_find_intersect().await;
    remove_candidate(&us.lc, addr).await;
    remote.intersect_at(OUR_LEN, OUR_LEN + 10).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!has_candidate(&us.lc, addr).await);

    let mut us = Us::new();
    let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
    remote.stream_from_our_tip(10).await;
    remove_candidate(&us.lc, addr).await;
    let next = slot(OUR_LEN) + 1;
    remote
        .send_chainsync(ChainSyncMessage::MsgRollForward {
            header: header_at(OUR_LEN + 1, next, Some(*hash(OUR_LEN).as_bytes())).0,
            tip_slot: next + 9,
            tip_hash: [0x77; 32],
            tip_block_number: OUR_LEN + 10,
        })
        .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!has_candidate(&us.lc, addr).await);
}

/// A block carries the number of its connection, by which block apply reports it. The
/// peer has two when it is promoted, and the client runs on the one that we opened.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetched_block_names_its_connection() {
    let mut us = Us::new();
    let mut fetched = take_fetched_blocks(&mut us.lc);
    let cbor = super::block_no_tests::preprod_byron_era().pop().unwrap();
    let block = dugite_serialization::decode_block_with_byron_epoch_length(&cbor, 21_600).unwrap();
    let (addr, conn) = us.warm_peer(Opened::ByUs).await;
    let number = us.lc.connection_numbers(addr)[0];
    let _other = us.pair_with(addr).await;
    let mut remote = us.promote(addr, conn).await;
    remote.stream_from_our_tip(10).await;
    announce_block(&us.lc, addr, *hash(OUR_LEN).as_bytes(), &block).await;
    let request = recv(&mut remote.blockfetch).await;
    assert_eq!(request[..2], [0x83, 0x00], "MsgRequestRange");

    let mut deliver = minicbor::Encoder::new(Vec::new());
    deliver.array(2).unwrap().u8(4).unwrap();
    deliver.tag(minicbor::data::Tag::new(24)).unwrap();
    deliver.bytes(&cbor).unwrap();
    // MsgStartBatch, MsgBlock, MsgBatchDone.
    for msg in [vec![0x81, 0x02], deliver.into_writer(), vec![0x81, 0x05]] {
        remote.blockfetch.send(msg).await.unwrap();
    }
    let delivered = tokio::time::timeout(Duration::from_secs(5), fetched.recv())
        .await
        .expect("the block is delivered")
        .unwrap();
    let delivered = delivered.fetched();
    assert_eq!(delivered.block.hash(), block.hash());
    assert_eq!(delivered.connection, number);
    let scores = {
        let peers = us.lc.peer_manager_for_servers();
        let peers = peers.read().await;
        peers.inner.metrics().deadline_scores()
    };
    assert_eq!(scores[&addr].0, 1, "the peer had this block first");
    us.lc
        .peer_reported(
            addr,
            PeerFailureKind::ProtocolFault(delivered.connection),
            &mut us.pm,
        )
        .await;
    let left = us.lc.connection_numbers(addr);
    assert!(
        left.len() == 1 && left[0] != number,
        "the report is about a live one, and closes that one"
    );
    assert_eq!(us.failures_of(addr), 1);
}

/// The connection dies before its ChainSync client has run at all.
#[tokio::test]
async fn a_client_of_a_dead_connection_leaves_no_candidate() {
    let mut us = Us::new();
    let (addr, mut conn) = us.warm_peer(Opened::ByUs).await;
    conn.shutdown().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    // No await that lets the client run between these two.
    us.lc.promote_to_hot(addr, &mut us.pm).await.unwrap();
    us.lc.cleanup_dead_connections(&mut us.pm).await;
    assert!(!us.lc.has_connection(&addr));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!has_candidate(&us.lc, addr).await);
}

/// The connection is closed before its ChainSync client has run at all, and is still
/// up. The client is cancelled before the candidate is removed, not when the close gets
/// to it: it would start, and leave a candidate that nobody removes.
#[tokio::test]
async fn a_client_of_a_closed_connection_leaves_no_candidate() {
    let mut us = Us::new();
    let (addr, _remote) = us.hot_peer(Opened::ByUs).await;
    // No await that lets the client run between these two.
    let report = PeerFailureKind::ProtocolFault(us.lc.connection_numbers(addr)[0]);
    us.lc.peer_reported(addr, report, &mut us.pm).await;
    assert!(!us.lc.has_connection(&addr));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!has_candidate(&us.lc, addr).await);
}

/// The connection that a peer opened itself, when our dial to it completes.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Theirs {
    Hot,
    /// Its hot protocols are stopping.
    Stopping,
    /// It has died, and we have not swept it yet.
    Dead,
}

/// `Node::run` promotes after every dial. A peer that is hot on its own
/// connection gets no second ChainSync client, and when that connection is swept
/// it can be promoted on ours: after the delay of an error, unless the governor
/// was demoting it.
#[tokio::test(flavor = "multi_thread")]
async fn a_dial_that_completes_late_starts_no_second_client() {
    for theirs in [Theirs::Hot, Theirs::Stopping, Theirs::Dead] {
        let mut us = Us::new();
        let (addr, mut remote) = us.hot_peer(Opened::ByThem).await;
        assert_eq!(remote.stream_from_our_tip(0).await, 1);
        let first = us.registry.get(&addr).expect("test setup");
        match theirs {
            Theirs::Hot => {}
            Theirs::Stopping => us.demote(addr).await,
            Theirs::Dead => {
                remote.conn.shutdown().await;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }

        let ((_, ours), (_, mut other)) = Us::connect().await;
        us.lc
            .register_warm_connection(addr, ours, 1.0, &mut us.pm)
            .await
            .unwrap();
        us.lc.promote_to_hot(addr, &mut us.pm).await.unwrap();
        assert_eq!(us.lc.connection_count(), 2);

        let mut chainsync = other.chainsync_server_channel.take().unwrap();
        let second = tokio::time::timeout(Duration::from_millis(500), chainsync.recv()).await;
        assert!(second.is_err(), "a second client: {theirs:?}");
        if theirs == Theirs::Hot {
            let now = us.registry.get(&addr).expect("the first client runs");
            assert!(Arc::ptr_eq(&first, &now));
        }
        let state = if theirs == Theirs::Stopping {
            PeerState::Warm
        } else {
            PeerState::Hot
        };
        assert_eq!(us.state(addr), state);
        assert_eq!(us.failures_of(addr), 0);

        if theirs != Theirs::Dead {
            remote.conn.shutdown().await;
        }
        let start = Instant::now();
        while us.lc.connection_count() == 2 {
            assert!(start.elapsed() < Duration::from_secs(5), "not swept");
            tokio::time::sleep(Duration::from_millis(20)).await;
            // What the clients report is lost.
            while us.failures.try_recv().is_ok() {}
            us.lc.cleanup_dead_connections(&mut us.pm).await;
        }
        assert_eq!(us.state(addr), PeerState::Warm);
        let at_once = us.promotes_after(addr, Duration::from_secs(9));
        assert_eq!(at_once, theirs == Theirs::Stopping, "{theirs:?}");
        assert!(us.promotes_after(addr, Duration::from_secs(21)));
        us.lc.promote_to_hot(addr, &mut us.pm).await.unwrap();
        let find = decode_message(&recv(&mut chainsync).await).unwrap();
        assert!(matches!(find, ChainSyncMessage::MsgFindIntersect(_)));
    }
}

/// A peer that the peer manager calls warm holds hot protocols that nobody
/// asked to stop. It could never be hot again: the governor's promotion closes
/// its connection, with a failure, and it is dialled again. If the connection is
/// dead, the promotion does nothing: the sweep removes it.
#[tokio::test(flavor = "multi_thread")]
async fn a_warm_peer_with_forgotten_hot_protocols_is_closed() {
    for dead in [false, true] {
        let mut us = Us::new();
        let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
        assert_eq!(remote.stream_from_our_tip(0).await, 1);
        assert!(us.pm.inner.demote_to_warm(&addr), "test setup");
        if dead {
            remote.conn.shutdown().await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        us.lc
            .handle_governor_action(GovernorAction::PromoteToHot(addr), &mut us.pm)
            .await;
        assert_eq!(us.lc.has_connection(&addr), dead, "dead: {dead}");
        assert_eq!(us.failures_of(addr), u32::from(!dead));
        if !dead {
            assert!(!has_candidate(&us.lc, addr).await);
            assert_eq!(us.state(addr), PeerState::Cold);
        }
    }
}

/// What a peer was when it connected again with the addresses of a connection
/// that we had not swept yet.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Was {
    Warm,
    Hot,
    /// Its hot protocols were stopping: the governor had asked them to.
    Demoted,
    /// Its hot protocols were stopping: ChainSync had ended with `ForkTooDeep`.
    ForkTooDeep,
}

/// The old connection is settled as if it had been swept: whatever the peer was,
/// it is cold, nothing of the old client is left, and the new connection takes the
/// next run of the hot protocols once our governor promotes the peer again.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_connects_again_from_the_same_port_starts_as_cold() {
    for opened in [Opened::ByUs, Opened::ByThem] {
        for was in [Was::Warm, Was::Hot, Was::Demoted, Was::ForkTooDeep] {
            let case = format!("{was:?}, opened by us: {}", opened == Opened::ByUs);
            let mut us = Us::new();
            let csj = crate::csj::CsjRegistry::new(true, 1000);
            set_active_slots_and_csj(&mut us.lc, (1, 20), csj.clone());
            let (addr, mut new) = if was == Was::Warm {
                let (addr, mut old) = us.warm_peer(opened).await;
                (addr, us.reconnect(addr, &mut old).await)
            } else {
                let (addr, mut remote) = us.hot_peer(opened).await;
                if was == Was::ForkTooDeep {
                    remote.refuse_every_point().await;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    us.sweep().await;
                } else {
                    assert_eq!(remote.stream_from_our_tip(0).await, 1);
                    assert!(has_candidate(&us.lc, addr).await, "test setup");
                }
                if was == Was::Demoted {
                    us.demote(addr).await;
                }
                assert_eq!(us.state(addr) == PeerState::Hot, was == Was::Hot);
                assert!(
                    !us.promotes_after(addr, Duration::from_secs(1000)),
                    "test setup: {case}"
                );
                (addr, us.reconnect(addr, &mut remote.conn).await)
            };

            // Also after whatever the old protocols report.
            for _ in 0..2 {
                assert_eq!(us.state(addr), PeerState::Cold, "{case}");
                assert_eq!(us.pm.hot_peer_count(), 0, "{case}");
                assert!(!has_candidate(&us.lc, addr).await, "{case}");
                us.client_is_gone(addr, &csj).await;
                assert!(us.lc.has_connection(&addr) && new.is_alive(), "{case}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                us.sweep().await;
            }
            let failures = u32::from(was != Was::Demoted);
            assert_eq!(us.failures_of(addr), failures, "as in the sweep: {case}");

            us.lc.promote_to_warm(addr, &mut us.pm).await.unwrap();
            assert!(us.promotes_after(addr, Duration::ZERO), "{case}");
            us.lc.promote_to_hot(addr, &mut us.pm).await.unwrap();
            assert_eq!(us.pm.hot_peer_count(), 1, "{case}");
            let mut chainsync = new.chainsync_server_channel.take().unwrap();
            let find = decode_message(&recv(&mut chainsync).await).unwrap();
            assert!(
                matches!(find, ChainSyncMessage::MsgFindIntersect(_)),
                "{case}"
            );
        }
    }
}

/// We dial a peer from our listening port, and hold a connection with the same
/// addresses. The kernel has one connection for one pair of addresses, so the one
/// we hold has died: the peer is on the new one, as when it dials us.
#[tokio::test(flavor = "multi_thread")]
async fn a_dial_takes_the_place_of_a_dead_connection_with_the_same_addresses() {
    for opened in [Opened::ByUs, Opened::ByThem] {
        for hot in [false, true] {
            let case = format!("opened by us: {}, hot: {hot}", opened == Opened::ByUs);
            let mut us = Us::new();
            let (addr, mut old) = us.warm_peer(opened).await;
            if hot {
                let mut remote = us.promote(addr, old).await;
                assert_eq!(remote.stream_from_our_tip(0).await, 1);
                old = remote.conn;
            }
            let dead = us.lc.connection_numbers(addr);
            old.shutdown().await;
            let ((_, mut ours), (_, mut theirs)) = Us::connect().await;
            ours.local_addr = old.addr;
            us.register_dial(addr, ours).await.expect(&case);

            assert_eq!(us.lc.connection_count(), 1, "{case}");
            assert_ne!(us.lc.connection_numbers(addr), dead, "{case}");
            assert_eq!(us.state(addr), PeerState::Warm, "{case}");
            assert_eq!(us.failures_of(addr), 1, "the death of the old one: {case}");
            assert!(!has_candidate(&us.lc, addr).await, "{case}");
            us.sweep().await;
            assert_eq!(directions(&us), (1, 0), "{case}");
            assert!(theirs.is_alive(), "{case}");
            us.lc.promote_to_hot(addr, &mut us.pm).await.unwrap();
            let mut chainsync = theirs.chainsync_server_channel.take().unwrap();
            let find = decode_message(&recv(&mut chainsync).await).unwrap();
            assert!(
                matches!(find, ChainSyncMessage::MsgFindIntersect(_)),
                "{case}"
            );
        }
    }
}

/// A connection that ended while it waited to be registered takes no one's place: the
/// one we hold with the same addresses is newer, and alive.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_that_ended_before_its_registration_is_dropped() {
    for held in [Opened::ByUs, Opened::ByThem] {
        for stale in [Opened::ByUs, Opened::ByThem] {
            let ours = |o| o == Opened::ByUs;
            let case = format!("ours: held {}, stale {}", ours(held), ours(stale));
            let mut us = Us::new();
            let (addr, remote) = us.warm_peer(held).await;
            let numbers = us.lc.connection_numbers(addr);
            let ((_, mut ended), (_, mut theirs)) = Us::connect().await;
            (ended.local_addr, ended.addr) = (remote.addr, addr);
            theirs.shutdown().await;
            tokio::time::timeout(Duration::from_secs(5), ended.mux_ended().cancelled())
                .await
                .expect(&case);

            let registered = match stale {
                Opened::ByUs => us.register_dial(addr, ended).await,
                Opened::ByThem => {
                    us.lc
                        .register_inbound_connection(addr, ended, 1.0, &mut us.pm)
                        .await
                }
            };
            assert!(
                matches!(registered, Err(LifecycleError::AlreadyClosed(a)) if a == addr),
                "{case}: {registered:?}"
            );
            assert_eq!(us.lc.connection_numbers(addr), numbers, "{case}");
            assert!(remote.is_alive(), "{case}");
            assert_eq!(us.state(addr), PeerState::Warm, "{case}");
            assert_eq!(us.failures_of(addr), 0, "{case}");
        }
    }
}

/// The death of the old connection is the peer's sixth failure in a row, which has it
/// forgotten. The new connection makes it known again, but not as a root, which would
/// never be forgotten.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_forgotten_as_we_dial_it_again_does_not_become_a_root() {
    let mut us = Us::new();
    let (addr, mut old) = us.warm_peer(Opened::ByUs).await;
    us.pm.inner.get_peer_mut(&addr).unwrap().failure_count = 5;
    old.shutdown().await;
    let ((_, mut ours), _theirs) = Us::connect().await;
    ours.local_addr = old.addr;
    us.register_dial(addr, ours).await.unwrap();
    assert_eq!(
        us.failures_of(addr),
        0,
        "control: forgotten and known again"
    );
    assert_eq!(us.state(addr), PeerState::Warm);
    let source = us.pm.inner.get_peer(&addr).unwrap().source;
    assert_eq!(source, PeerSource::PeerSharing);
}

/// The same with a second connection to the peer, which lives on.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_replaces_the_hot_connection_of_two_is_cold() {
    let mut us = Us::new();
    let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
    let other = us.pair_with(addr).await;
    assert_eq!(remote.stream_from_our_tip(0).await, 1);
    let new = us.reconnect(addr, &mut remote.conn).await;
    us.assert_cold(addr, 10);
    assert_eq!(us.pm.hot_peer_count(), 0);
    assert_eq!(us.failures_of(addr), 1);
    assert!(!has_candidate(&us.lc, addr).await);
    assert!(other.is_alive() && new.is_alive());
    us.promote_again(addr).await;
    assert_eq!(us.pm.hot_peer_count(), 1);
}

/// The loss of the other one changes nothing: the client goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_loses_the_idle_connection_of_two_stays_hot() {
    let mut us = Us::new();
    let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
    let mut other = us.pair_with(addr).await;
    assert_eq!(remote.stream_from_our_tip(0).await, 1);
    other.shutdown().await;
    let start = Instant::now();
    while us.lc.connection_count() == 2 {
        assert!(start.elapsed() < Duration::from_secs(5), "not swept");
        tokio::time::sleep(Duration::from_millis(20)).await;
        us.sweep().await;
    }
    us.sweep().await;
    assert_eq!(us.state(addr), PeerState::Hot);
    assert!(has_candidate(&us.lc, addr).await);
    remote.roll_back_to(OUR_LEN, OUR_LEN).await;
    assert_eq!(remote.count_requests().await, 1);
}

/// A bad block ends the connection on which it came and counts one failure. The peer
/// keeps the one that only it uses. It is not hot, and nothing of the client is left. A report about a connection that is gone changes nothing: the peer
/// keeps the other one.
#[tokio::test(flavor = "multi_thread")]
async fn a_report_of_a_bad_block_is_about_a_connection_that_lives() {
    for after_the_sweep in [false, true] {
        let mut us = Us::new();
        let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
        let hot = us.lc.connection_numbers(addr)[0];
        let other = us.pair_with(addr).await;
        assert!(remote.stream_from_our_tip(10).await > 1);
        let (log, _guard) = Log::capture();
        if after_the_sweep {
            remote.conn.shutdown().await;
            let start = Instant::now();
            while us.lc.connection_count() == 2 {
                assert!(start.elapsed() < Duration::from_secs(5), "not swept");
                tokio::time::sleep(Duration::from_millis(20)).await;
                us.lc.cleanup_dead_connections(&mut us.pm).await;
            }
        }
        us.lc
            .peer_reported(addr, PeerFailureKind::ProtocolFault(hot), &mut us.pm)
            .await;
        let lines = log.lines_with("lost the connection to a peer that we used");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_gives_the_wait(&lines[0], &us.pm, addr, 1);
        us.sweep().await;
        if after_the_sweep {
            assert!(other.is_alive() && us.lc.connection_count() == 1);
            assert_eq!(us.state(addr), PeerState::Cold);
            assert_eq!(us.failures_of(addr), 1, "the death, not the report");
            continue;
        }
        assert!(other.is_alive() && us.lc.connection_count() == 1);
        assert!(!us.lc.connection_numbers(addr).contains(&hot));
        assert_eq!(us.pm.hot_peer_count(), 0);
        us.assert_cold(addr, 10);
        assert_eq!(us.failures_of(addr), 1);
        assert!(!has_candidate(&us.lc, addr).await);
        // The connection of a failed peer shuts down in the background.
        let start = Instant::now();
        while us.registry.get(&addr).is_some() {
            assert!(start.elapsed() < Duration::from_secs(5), "still registered");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// Asked to stop, BlockFetch waits for the ranges it asked for and asks for no
/// more: with many announced blocks it would not end within 300 s, which costs a
/// node that syncs from us its connection.
#[tokio::test(flavor = "multi_thread")]
async fn block_fetch_asks_for_no_more_ranges_once_it_is_to_stop() {
    let mut us = Us::new();
    let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
    assert_eq!(remote.stream_from_our_tip(0).await, 1);
    us.two_ranges_in_flight(addr, &mut remote, 5).await;
    us.demote(addr).await;
    for _ in 0..2 {
        // MsgNoBlocks.
        remote.blockfetch.send(vec![0x81, 0x03]).await.unwrap();
    }
    assert_eq!(recv(&mut remote.blockfetch).await, [0x81, 0x01], "done");
}

/// The governor demotes a peer whose client has just given up on it, before and
/// while the other protocols stop. The delay of `ForkTooDeep` stands, and so
/// does the connection.
#[tokio::test(flavor = "multi_thread")]
async fn a_governor_demotion_while_the_protocols_stop_changes_nothing() {
    for seen in [false, true] {
        let mut us = Us::new();
        let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
        remote.refuse_every_point().await;
        assert_eq!(recv(&mut remote.blockfetch).await, [0x81, 0x01]);
        if seen {
            us.sweep().await;
        }
        us.demote(addr).await;
        us.sweep().await;
        us.assert_warm_on_the_same_connection(addr, &remote);
        assert!(!us.promotes_after(addr, Duration::from_secs(1000)));

        assert_eq!(recv(&mut remote.tx).await, [0x81, 0x06], "MsgInit");
        remote
            .tx
            .send(vec![0x84, 0x00, 0xf5, 0x00, 0x03])
            .await
            .unwrap();
        assert_eq!(recv(&mut remote.tx).await, [0x81, 0x04], "MsgDone");
        us.settle(addr).await;
        us.assert_warm_on_the_same_connection(addr, &remote);
        assert!(!us.promotes_after(addr, Duration::from_secs(115)));
        assert!(us.promotes_after(addr, Duration::from_secs(131)));
    }
}

/// The client finds that the peer's fork is too deep only when the governor has
/// asked it to stop. The delay of 120 s holds: promoted at once, the peer would
/// end the same way.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_too_deep_found_during_a_governor_demotion_keeps_its_delay() {
    let mut us = Us::new();
    let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
    remote.expect_find_intersect().await;
    us.demote(addr).await;
    remote.refuse_from_here().await;
    remote.expect_the_others_done().await;
    us.settle(addr).await;
    us.assert_warm_on_the_same_connection(addr, &remote);
    assert!(!us.promotes_after(addr, Duration::from_secs(115)));
    assert!(us.promotes_after(addr, Duration::from_secs(131)));
}

/// Nor does that demotion excuse the peer: it began to stop on its own, and that
/// it hangs up meanwhile is its failure.
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_while_stopping_counts_though_the_governor_demotes_the_peer() {
    let mut us = Us::new();
    let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
    remote.refuse_every_point().await;
    assert_eq!(recv(&mut remote.blockfetch).await, [0x81, 0x01]);
    us.demote(addr).await;
    remote.conn.shutdown().await;
    us.settle(addr).await;
    assert!(!us.lc.has_connection(&addr));
    assert_eq!(us.failures_of(addr), 1);
}

/// `MsgDone` is the client's message. From the server it ends the connection as
/// a failure; the ChainSync client ended and left the peer hot without one.
#[tokio::test(flavor = "multi_thread")]
async fn a_done_from_the_server_is_a_failure() {
    let mut us = Us::new();
    let (addr, mut remote) = us.hot_peer(Opened::ByUs).await;
    assert_eq!(remote.stream_from_our_tip(0).await, 1);
    remote.send_chainsync(ChainSyncMessage::MsgDone).await;
    us.settle(addr).await;
    assert!(!us.lc.has_connection(&addr));
    assert_eq!(us.pm.inner.get_peer(&addr).unwrap().failure_count, 1);
}

/// Two dugite nodes. Ours has made blocks immutable that the other does not
/// have yet, so there is no intersection within k. That is no failure, which
/// would cut off a node that is catching up from us.
#[tokio::test(flavor = "multi_thread")]
async fn a_dugite_node_far_behind_us_keeps_its_connection() {
    let mut us = Us::with_chain(OUR_LEN, 50);
    let mut them = Us::with_chain(30, 0);
    let ((addr, dialled), (peer, accepted)) = Us::connect().await;
    us.pm.inner.add_peer(addr, PeerSource::Ledger);
    us.lc
        .register_warm_connection(addr, dialled, 1.0, &mut us.pm)
        .await
        .unwrap();
    them.lc
        .register_inbound_connection(peer, accepted, 1.0, &mut them.pm)
        .await
        .unwrap();
    // The second time on the same connection.
    for _ in 0..2 {
        us.lc.promote_to_hot(addr, &mut us.pm).await.unwrap();
        us.settle_within(addr, Duration::from_secs(20)).await;
        them.sweep().await;
        assert!(us.lc.has_connection(&addr), "our end is kept");
        assert!(them.lc.has_connection(&peer), "their end is kept");
        assert_eq!(us.state(addr), PeerState::Warm);
        assert_eq!(us.pm.inner.get_peer(&addr).unwrap().failure_count, 0);
        assert!(!us.promotes_after(addr, Duration::from_secs(115)));
        assert!(us.promotes_after(addr, Duration::from_secs(131)));
    }
}

/// An address that a bootstrap peer's name no longer resolves to is trusted only while our
/// connection to it lives. It does not get the trust back, or keep it, by dialling us from
/// the same port, neither after our connection has ended nor before we have noticed that.
#[tokio::test(flavor = "multi_thread")]
async fn a_former_bootstrap_peer_that_dials_us_is_not_trusted() {
    for before_we_notice in [false, true] {
        let mut us = Us::new();
        let (addr, mut conn) = us.warm_peer(Opened::ByUs).await;
        us.pm.add_bootstrap_peer(addr);
        let resolve_elsewhere = |pm: &mut NodePeerManager| {
            pm.retain_bootstrap_peers(
                &Default::default(),
                &[addr].into_iter().collect(),
                &Default::default(),
            );
        };
        resolve_elsewhere(&mut us.pm);
        assert!(us.pm.is_bootstrap_peer(&addr), "while we are connected");

        let ((_, _theirs), (_, ours)) = Us::connect().await;
        let mut ours = Some(ours);
        if before_we_notice {
            let ours = ours.take().unwrap();
            us.lc
                .register_inbound_connection(addr, ours, 1.0, &mut us.pm)
                .await
                .unwrap();
        }
        let left = us.lc.connection_count() - 1;
        conn.shutdown().await;
        let start = Instant::now();
        while us.lc.connection_count() > left {
            assert!(start.elapsed() < Duration::from_secs(5), "not swept");
            tokio::time::sleep(Duration::from_millis(20)).await;
            us.sweep().await;
        }
        if let Some(ours) = ours {
            us.lc
                .register_inbound_connection(addr, ours, 1.0, &mut us.pm)
                .await
                .unwrap();
        }
        assert!(!us.pm.is_bootstrap_peer(&addr), "{before_we_notice}");

        us.lc.promote_to_warm(addr, &mut us.pm).await.unwrap();
        resolve_elsewhere(&mut us.pm);
        assert!(!us.pm.is_bootstrap_peer(&addr), "{before_we_notice}");
        assert_eq!(us.pm.untrusted_established_outbound(), [addr]);
    }
}
