//! What a ChainSync follower is told about a block the ledger refuses after it was served.
//!
//! A block is on the selected chain, and so served, from its storage until the ledger's verdict.
//! Haskell (ouroboros-consensus 5.5.0.0) shows a follower at most a tentative header, and takes
//! it back at once: `switchFork` (Follower.hs L543-564) sets every follower on the dropped suffix
//! to `RollBackTo` the intersection, called when the chain changes (ChainSel.hs L957) and when a
//! tentative header's block is refused (L1216-1223). A rollback to anything the peer did not get
//! from us (Origin, here) makes a Haskell peer disconnect with `RolledBackPastIntersection`.
//!
//! The followers are real: `ChainSyncServer` on the node's `ChainDBBlockProvider`, over a mux on
//! a socket pair. The ledger is held (a read guard) between the block's storage and its verdict,
//! which is when the follower is served it.

use std::time::Duration;

use dugite_network::protocol::chainsync::server::ChainSyncServer;
use dugite_network::protocol::chainsync::{decode_message, encode_message, ChainSyncMessage};
use dugite_network::protocol::PROTOCOL_N2N_CHAINSYNC;
use dugite_network::{
    codec::Point as WirePoint, BlockAnnouncement, BlockLookupError, BlockProvider, Direction, Mux,
    MuxChannel, ServedBlock, TipInfo,
};
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use tokio::sync::broadcast;

use super::announce_order_tests::pool_a_refused_block;
use super::body_binding_tests::{forge_with, missing_input_spend, point};
use super::era_tag_tests::{pool_credentials_with_counter, retag, Harness, EPOCH_LENGTH};
use super::rollback_window_tests::restart;
use super::serve::ChainDBBlockProvider;
use super::startup_replay_tests::{extend, lsm_storage};

/// The node's announcement channels, as `Node::run` sets them up.
struct Channels {
    blocks: broadcast::Sender<BlockAnnouncement>,
    rollbacks: broadcast::Sender<dugite_network::RollbackAnnouncement>,
}

fn open_channels(h: &mut Harness) -> Channels {
    let (blocks, _) = broadcast::channel(64);
    let (rollbacks, _) = broadcast::channel(64);
    h.node.block_announcement_tx = Some(blocks.clone());
    h.node.rollback_announcement_tx = Some(rollbacks.clone());
    Channels { blocks, rollbacks }
}

#[derive(Debug, PartialEq)]
enum Reply {
    /// Rolled forward to the server's tip, or to a block below it.
    Forward {
        to_tip: bool,
        tip: [u8; 32],
    },
    Back(WirePoint),
    Await,
}

/// A downstream peer that has intersected at the parent, and the server it has at our node.
struct Follower(
    MuxChannel,
    tokio::task::JoinHandle<Result<(), dugite_network::error::ProtocolError>>,
);

impl Follower {
    async fn at(h: &Harness, ch: &Channels, at: (u64, Hash32)) -> Self {
        let chain_db = h.node.chain_db.clone();
        Self::of(ChainDBBlockProvider { chain_db }, ch, at).await
    }

    async fn of(provider: impl BlockProvider, ch: &Channels, at: (u64, Hash32)) -> Self {
        let (ours, theirs) = tokio::net::UnixStream::pair().expect("socket pair");
        let mut server_mux = Mux::new(dugite_network::UnixBearer::new(ours), false);
        let mut server_ch =
            server_mux.subscribe(PROTOCOL_N2N_CHAINSYNC, Direction::ResponderDir, 1 << 20);
        let mut client_mux = Mux::new(dugite_network::UnixBearer::new(theirs), true);
        let client_ch =
            client_mux.subscribe(PROTOCOL_N2N_CHAINSYNC, Direction::InitiatorDir, 1 << 20);
        let (blocks, rollbacks) = (ch.blocks.subscribe(), ch.rollbacks.subscribe());
        tokio::spawn(async move { server_mux.run().await });
        tokio::spawn(async move { client_mux.run().await });
        let server = tokio::spawn(async move {
            ChainSyncServer::new()
                .run(&mut server_ch, &provider, blocks, rollbacks)
                .await
        });
        let mut follower = Follower(client_ch, server);
        let points = vec![wire(at)];
        follower
            .send(ChainSyncMessage::MsgFindIntersect(points))
            .await;
        assert!(matches!(
            follower.recv().await,
            ChainSyncMessage::MsgIntersectFound { .. }
        ));
        // The first reply after an intersection is a rollback to it.
        assert_eq!(follower.next().await, Reply::Back(wire(at)));
        follower
    }

    async fn send(&mut self, msg: ChainSyncMessage) {
        self.0.send(encode_message(&msg)).await.expect("send");
    }

    async fn recv(&mut self) -> ChainSyncMessage {
        let bytes = tokio::time::timeout(Duration::from_secs(5), self.0.recv())
            .await
            .expect("the server answers promptly")
            .expect("open");
        decode_message(&bytes).expect("decodes")
    }

    /// The next reply, whether or not `MsgAwaitReply` came before it.
    async fn reply(&mut self) -> Reply {
        match self.recv().await {
            ChainSyncMessage::MsgRollForward {
                header, tip_hash, ..
            } => Reply::Forward {
                to_tip: header_hash(&header) == tip_hash,
                tip: tip_hash,
            },
            ChainSyncMessage::MsgRollBackward { point, .. } => Reply::Back(point),
            ChainSyncMessage::MsgAwaitReply => Reply::Await,
            other => panic!("unexpected {other:?}"),
        }
    }

    async fn next(&mut self) -> Reply {
        self.send(ChainSyncMessage::MsgRequestNext).await;
        self.reply().await
    }
}

/// The hash of an N2N header, `[era, #6.24(bstr(header))]`.
fn header_hash(wrapped: &[u8]) -> [u8; 32] {
    let mut d = minicbor::Decoder::new(wrapped);
    d.array().expect("the HFC wrapper");
    d.u32().expect("the era");
    d.tag().expect("tag 24");
    let header = d.bytes().expect("the header");
    *dugite_primitives::hash::blake2b_256(header).as_bytes()
}

fn wire(p: (u64, Hash32)) -> WirePoint {
    WirePoint::Specific(p.0, *p.1.as_bytes())
}

fn forward_to(p: (u64, Hash32)) -> Reply {
    Reply::Forward {
        to_tip: true,
        tip: *p.1.as_bytes(),
    }
}

type Store = dugite_storage::SharedChainDb;

/// Run `work` until the store's tip is another block than `old`, whose verdict the ledger then
/// still owes. `None` if `work` ends first.
async fn until_stored_on<T>(
    db: &Store,
    old: (u64, Hash32),
    work: &mut std::pin::Pin<Box<impl std::future::Future<Output = T>>>,
) -> Option<(u64, Hash32)> {
    let stored = async {
        loop {
            let tip = store_tip(db).await;
            if tip != old {
                return tip;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let either = async {
        tokio::select! {
            biased;
            _ = work => None,
            tip = stored => Some(tip),
        }
    };
    tokio::time::timeout(Duration::from_secs(60), either)
        .await
        .expect("the block is stored, or there is none")
}

async fn store_tip(db: &Store) -> (u64, Hash32) {
    match db.read().await.get_tip().point {
        Point::Specific(s, h) => (s.0, h),
        Point::Origin => panic!("the store has a tip"),
    }
}

/// Forge up to the first slot the node leads, whose block the ledger refuses, with the ledger
/// held until the followers have been served that block. `served[0]` then asks for more and is
/// left waiting; the others do not ask. Returns the refused block.
async fn forge_a_refused_block(
    h: &mut Harness,
    parent: (u64, Hash32),
    served: &mut [Follower],
) -> (u64, Hash32) {
    let (ledger, db) = (h.node.ledger_state.clone(), h.node.chain_db.clone());
    let held = ledger.read().await;
    for slot in parent.0 + 1..EPOCH_LENGTH - 1 {
        let mut forge = Box::pin(h.node.try_forge_block_at(SlotNo(slot)));
        if let Some(refused) = until_stored_on(&db, parent, &mut forge).await {
            be_served(served, refused).await;
            drop(held);
            forge.await;
            return refused;
        }
    }
    panic!("the node leads a slot");
}

async fn be_served(served: &mut [Follower], block: (u64, Hash32)) {
    for f in served.iter_mut() {
        assert_eq!(f.next().await, forward_to(block));
    }
    if let Some(waiting) = served.first_mut() {
        assert_eq!(waiting.next().await, Reply::Await);
    }
}

/// Our own block, refused by the ledger after two followers were served it. The one that waits
/// for more is sent back to the parent at once. The one that asks only after the chain has grown
/// by two blocks and lost the second again is sent to the parent too: it knows no later block.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn followers_of_a_refused_forged_block_go_back_to_its_parent() {
    let mut h = Harness::new(9).await;
    let parent = h.bootstrap(Era::Conway, 9).await;
    let ch = open_channels(&mut h);
    pool_a_refused_block(&mut h).await;
    let mut f = vec![
        Follower::at(&h, &ch, parent).await,
        Follower::at(&h, &ch, parent).await,
    ];

    let refused = forge_a_refused_block(&mut h, parent, &mut f).await;
    assert_eq!(store_tip(&h.node.chain_db).await, parent);
    assert_eq!(f[0].reply().await, Reply::Back(wire(parent)));
    // Nor does a reopened store have it (its parent is volatile here).
    let reopened = dugite_storage::VolatileDB::open(
        &h.dir.path().join("db").join("volatile"),
        dugite_storage::Durability::NoImmutableStore,
    )
    .expect("reopen");
    assert!(reopened.has_block(&parent.1) && !reopened.has_block(&refused.1));
    drop(reopened);

    let n1 = h
        .forge_first_block_in(refused.0 + 1, EPOCH_LENGTH - 1)
        .await
        .expect("the node forges on the parent");
    h.forge_first_block_in(n1.0 + 1, EPOCH_LENGTH - 1)
        .await
        .expect("and on that block");
    h.node.truncate_selected_chain(&point(n1)).await;
    assert_eq!(f[1].next().await, Reply::Back(wire(parent)));
    for f in &mut f {
        assert_eq!(f.next().await, forward_to(n1));
    }
}

/// A peer's block whose stored copy is discarded (a wrong era tag the node's own checks let
/// through): same for the followers it was served to, and they then get the honest copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn followers_of_a_discarded_copy_go_back_to_its_parent() {
    let mut h = Harness::new(10).await;
    let parent = h.bootstrap(Era::Conway, 10).await;
    let ch = open_channels(&mut h);
    let (slot, honest) = h
        .honest_leader_block(Era::Conway, 10, parent.0 + 1, parent.0 + 100, 2, parent.1)
        .await;
    let block = (slot, *h.decode(&honest).unwrap().hash());
    let mut f = vec![Follower::at(&h, &ch, parent).await];

    h.node.skip_era_checks_for_test = true;
    let ledger = h.node.ledger_state.clone();
    let db = h.node.chain_db.clone();
    let held = ledger.read().await;
    let bad = retag(&honest, 6);
    let mut deliver = Box::pin(h.deliver(&bad));
    assert_eq!(
        until_stored_on(&db, parent, &mut deliver).await,
        Some(block),
        "the verdict waits for the ledger"
    );
    be_served(&mut f, block).await;
    drop(held);
    deliver.await;
    h.node.skip_era_checks_for_test = false;

    assert_eq!(store_tip(&db).await, parent);
    assert_eq!(f[0].reply().await, Reply::Back(wire(parent)));
    h.deliver(&honest).await;
    assert_eq!(f[0].next().await, forward_to(block));
}

/// A peer's block with a wrong era tag that extends the tip never gets onto the chain followers
/// are served from. Such a stay may be too short for a follower to notice, but leaving the chain
/// is always announced: with the era checks off (the control) it is, with them on it is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_with_a_wrong_era_tag_is_never_on_the_chain_followers_see() {
    for checks_off in [true, false] {
        let mut h = Harness::new(10).await;
        let parent = h.bootstrap(Era::Conway, 10).await;
        let ch = open_channels(&mut h);
        let mut cuts = ch.rollbacks.subscribe();
        let (slot, honest) = h
            .honest_leader_block(Era::Conway, 10, parent.0 + 1, parent.0 + 100, 2, parent.1)
            .await;
        let block = (slot, *h.decode(&honest).unwrap().hash());

        h.node.skip_era_checks_for_test = checks_off;
        h.deliver(&retag(&honest, 6)).await;
        h.node.skip_era_checks_for_test = false;
        assert_eq!(store_tip(&h.node.chain_db).await, parent);
        let left: Vec<[u8; 32]> = cuts
            .try_recv()
            .map(|cut| cut.dropped.to_vec())
            .unwrap_or_default();
        if checks_off {
            assert_eq!(left, [*block.1.as_bytes()], "control: it was on the chain");
            continue;
        }
        assert!(left.is_empty(), "the wrongly tagged copy was on the chain");

        let mut follower = Follower::at(&h, &ch, parent).await;
        assert_eq!(follower.next().await, Reply::Await);
        h.deliver(&honest).await;
        assert_eq!(follower.reply().await, forward_to(block));
    }
}

/// The node's block provider, which also says when a server is about to look its cursor up.
struct Watched {
    inner: ChainDBBlockProvider,
    looking: tokio::sync::mpsc::UnboundedSender<()>,
    /// While it is set, the look-up waits.
    held: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl BlockProvider for Watched {
    fn get_block(&self, hash: &[u8; 32]) -> Option<Vec<u8>> {
        self.inner.get_block(hash)
    }
    fn has_block(&self, hash: &[u8; 32]) -> bool {
        self.inner.has_block(hash)
    }
    fn get_tip(&self) -> TipInfo {
        self.inner.get_tip()
    }
    fn get_next_block_after_slot(
        &self,
        slot: u64,
    ) -> Result<Option<ServedBlock>, BlockLookupError> {
        self.inner.get_next_block_after_slot(slot)
    }
    fn is_on_chain(&self, hash: &[u8; 32]) -> bool {
        let _ = self.looking.send(());
        while self.held.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(2));
        }
        self.inner.is_on_chain(hash)
    }
    fn canonical_point_slot(&self, hash: &[u8; 32]) -> Result<Option<u64>, BlockLookupError> {
        self.inner.canonical_point_slot(hash)
    }
    fn find_chain_ancestor(&self, hash: &[u8; 32]) -> Option<(u64, [u8; 32], u64)> {
        self.inner.find_chain_ancestor(hash)
    }
}

/// The follower asks for more while its block is being removed: the server has read its queue
/// (empty) and waits for the store. When it gets the store the block is gone, with no ancestor
/// to find, and the notice sent in between says where to go. Not Origin.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_follower_that_asks_during_the_removal_goes_back_to_the_parent() {
    let mut h = Harness::new(10).await;
    let parent = h.bootstrap(Era::Conway, 10).await;
    let ch = open_channels(&mut h);
    let (looking, mut looks) = tokio::sync::mpsc::unbounded_channel();
    let inner = ChainDBBlockProvider {
        chain_db: h.node.chain_db.clone(),
    };
    let held = Default::default();
    let watched = Watched {
        inner,
        looking,
        held,
    };
    let mut f = Follower::of(watched, &ch, parent).await;
    let block = extend(&mut h, parent.0 + 1, 2, parent.1).await;
    assert_eq!(f.next().await, forward_to(block));

    let db = h.node.chain_db.clone();
    let held = db.write().await;
    let parent_point = point(parent);
    let mut removal = Box::pin(h.node.unstore_block(block.1, &parent_point));
    tokio::select! {
        biased;
        _ = &mut removal => panic!("the store is held"),
        _ = std::future::ready(()) => {} // the removal is now first in line for the store
    }
    while looks.try_recv().is_ok() {}
    f.send(ChainSyncMessage::MsgRequestNext).await;
    looks.recv().await.expect("the server looks its cursor up");
    drop(held);
    removal.await;

    assert_eq!(f.reply().await, Reply::Back(wire(parent)));
}

/// The node takes more blocks off its chain than the queue of notices holds, while the server of
/// a follower is busy. The notices that name the follower's block are lost; the one that is left
/// names another. While the store has the follower's block it goes back to the last block it has
/// that is still on the chain, and on from there. If the block was removed, nothing tells where
/// that is, and the session ends: the follower is not sent to Origin.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_follower_whose_notices_were_lost_goes_back_to_the_chain() {
    for removed in [false, true] {
        lose_the_notices(removed).await;
    }
}

async fn lose_the_notices(removed: bool) {
    use std::sync::atomic::Ordering::SeqCst;
    let mut h = Harness::new(10).await;
    let parent = h.bootstrap(Era::Conway, 10).await;
    let mut ch = open_channels(&mut h);
    ch.rollbacks = broadcast::channel(1).0;
    h.node.rollback_announcement_tx = Some(ch.rollbacks.clone());
    let (looking, mut looks) = tokio::sync::mpsc::unbounded_channel();
    let held = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watched = Watched {
        inner: ChainDBBlockProvider {
            chain_db: h.node.chain_db.clone(),
        },
        looking,
        held: held.clone(),
    };
    let mut f = Follower::of(watched, &ch, parent).await;
    let b = extend(&mut h, parent.0 + 1, 2, parent.1).await;
    assert_eq!(f.next().await, forward_to(b));
    let c = extend(&mut h, b.0 + 1, 3, b.1).await;
    assert_eq!(f.next().await, forward_to(c));

    let mut cuts = ch.rollbacks.subscribe();
    while looks.try_recv().is_ok() {}
    held.store(true, SeqCst);
    f.send(ChainSyncMessage::MsgRequestNext).await;
    looks.recv().await.expect("the server looks its cursor up");
    for (block, before) in [(c, b), (b, parent)] {
        if removed {
            h.node.unstore_block(block.1, &point(before)).await;
        } else {
            h.node.truncate_selected_chain(&point(before)).await;
        }
    }
    // The ledger goes with the chain, as after a refused block.
    assert!(h.node.handle_ledger_rollback(&point(parent)).await);
    let d = extend(&mut h, c.0 + 1, 2, parent.1).await;
    h.node.unstore_block(d.1, &point(parent)).await;
    assert!(h.node.handle_ledger_rollback(&point(parent)).await);
    let e = extend(&mut h, d.0 + 1, 2, parent.1).await;
    assert!(
        matches!(
            cuts.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(2))
        ),
        "control: notices were lost"
    );
    assert_eq!(
        cuts.try_recv().unwrap().dropped.to_vec(),
        [*d.1.as_bytes()],
        "control: the last one names a block the follower never had"
    );
    held.store(false, SeqCst);

    if removed {
        let end = tokio::time::timeout(Duration::from_secs(5), f.1).await;
        let end = end.expect("the session ends at once").expect("no panic");
        assert!(
            matches!(
                end,
                Err(dugite_network::error::ProtocolError::PositionLost { slot, .. }) if slot == c.0
            ),
            "{end:?}"
        );
        return;
    }
    assert_eq!(f.reply().await, Reply::Back(wire(parent)));
    assert_eq!(f.next().await, forward_to(e));
}

/// A competing fork's first block is refused, and the node goes back to the chain it had. The
/// followers on that chain never had a block that was dropped: they hear nothing of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn followers_of_the_current_chain_hear_nothing_of_a_refused_fork() {
    let mut h = Harness::new_with(10, 40, dugite_storage::StorageConfig::default()).await;
    let ch = open_channels(&mut h);
    let a = h.bootstrap(Era::Conway, 10).await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;
    let mut f = Follower::at(&h, &ch, x).await;
    assert_eq!(f.next().await, Reply::Await);
    let mut cuts = ch.rollbacks.subscribe();

    let (bad_slot, _) = h
        .honest_leader_block(Era::Conway, 10, x.0 + 20, x.0 + 300, 2, a.1)
        .await;
    let bad = forge_with(&mut h, bad_slot, 2, a.1, vec![missing_input_spend()]).await;
    let bad = h.deliver(&bad).await;
    let (_, better) = h
        .honest_leader_block(
            Era::Conway,
            10,
            bad_slot + 1,
            bad_slot + 200,
            3,
            *bad.hash(),
        )
        .await;
    h.deliver(&better).await;
    assert!(h.is_marked_invalid(bad.hash()).await, "the fork was tried");
    assert!(cuts.try_recv().is_ok(), "and cut off again");
    assert_eq!(h.ledger_tip_point().await, point(x));

    let y = extend(&mut h, x.0 + 1, 3, x.1).await;
    assert_eq!(f.reply().await, forward_to(y));
}

/// Two blocks, both in the ImmutableDB. Returns the second.
async fn bootstrap_immutable(h: &mut Harness) -> (u64, Hash32) {
    let first = h.bootstrap(Era::Conway, 9).await;
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, 9, first.0 + 1, first.0 + 200, 2, first.1)
        .await;
    let tip = (slot, *h.deliver(&cbor).await.hash());
    let mut db = h.node.chain_db.write().await;
    db.flush_to_immutable_batch_retain(0, 10).expect("flush");
    assert_eq!(db.get_immutable_tip_point(), Some(point(tip)));
    assert_eq!(db.volatile_block_count(), 0);
    tip
}

/// The refused block's parent is the immutable tip, so the volatile part of the chain is empty
/// once the block is off it: the store's tip and the followers' rollback are still the parent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_block_on_the_immutable_tip_leaves_the_chain_there() {
    let mut h = Harness::new(9).await;
    let ch = open_channels(&mut h);
    let parent = bootstrap_immutable(&mut h).await;
    pool_a_refused_block(&mut h).await;
    let mut f = vec![Follower::at(&h, &ch, parent).await];

    let refused = forge_a_refused_block(&mut h, parent, &mut f).await;
    assert_eq!(store_tip(&h.node.chain_db).await, parent);
    assert_eq!(h.ledger_tip_point().await, point(parent));
    assert_eq!(f[0].reply().await, Reply::Back(wire(parent)));
    let next = h
        .forge_first_block_in(refused.0 + 1, EPOCH_LENGTH - 1)
        .await
        .expect("the node forges on the immutable tip");
    assert_eq!(f[0].next().await, forward_to(next));
}

/// A refused block does not come back when the node restarts. (The parent is immutable, so that
/// the snapshot is final enough for the node to start from: the test pool's stake is not in the
/// genesis.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_block_is_not_on_the_chain_after_a_restart() {
    let storage = lsm_storage();
    let mut h = Harness::new_with(9, 40, storage.clone()).await;
    let parent = bootstrap_immutable(&mut h).await;
    h.node.save_ledger_snapshot().await;
    pool_a_refused_block(&mut h).await;
    let refused = forge_a_refused_block(&mut h, parent, &mut []).await;

    let (h, _) = restart(h, &storage).await;
    assert_eq!(store_tip(&h.node.chain_db).await, parent);
    assert_eq!(h.ledger_tip_point().await, point(parent));
    assert!(!h.node.chain_db.read().await.has_block(&refused.1));
}

/// Nor does one of our own whose certificate the chain does not take.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_with_a_wrong_certificate_is_not_on_the_chain_after_a_restart() {
    let storage = lsm_storage();
    let mut h = Harness::new_with(9, 40, storage.clone()).await;
    let parent = bootstrap_immutable(&mut h).await;
    h.node.save_ledger_snapshot().await;
    h.enable_forging().await;
    let two_ahead = pool_credentials_with_counter(2).0;
    h.node.forging.replace(Some(two_ahead)).await;
    h.node.consensus.set_strict_verification(true);
    let failures = |h: &Harness| {
        let failed = &h.node.metrics.forge_failures;
        failed.load(std::sync::atomic::Ordering::Relaxed)
    };
    let mut slot = parent.0 + 1;
    while failures(&h) == 0 {
        assert!(slot < EPOCH_LENGTH - 1, "the node leads a slot");
        h.node.try_forge_block_at(SlotNo(slot)).await;
        slot += 1;
    }
    assert_eq!(store_tip(&h.node.chain_db).await, parent);

    let (h, _) = restart(h, &storage).await;
    assert_eq!(store_tip(&h.node.chain_db).await, parent);
    assert_eq!(h.ledger_tip_point().await, point(parent));
    assert_eq!(h.node.chain_db.read().await.volatile_block_count(), 0);
}
