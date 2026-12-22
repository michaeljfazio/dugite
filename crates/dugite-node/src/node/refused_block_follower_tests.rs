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

use std::sync::Arc;
use std::time::Duration;

use dugite_network::protocol::chainsync::server::ChainSyncServer;
use dugite_network::protocol::chainsync::{decode_message, encode_message, ChainSyncMessage};
use dugite_network::protocol::PROTOCOL_N2N_CHAINSYNC;
use dugite_network::{codec::Point as WirePoint, BlockAnnouncement, Direction, Mux, MuxChannel};
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use tokio::sync::broadcast;

use super::announce_order_tests::pool_a_refused_block;
use super::body_binding_tests::point;
use super::era_tag_tests::{retag, Harness, EPOCH_LENGTH};
use super::rollback_window_tests::restart;
use super::serve::ChainDBBlockProvider;
use super::startup_replay_tests::lsm_storage;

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

/// A downstream peer that has intersected at the parent.
struct Follower(MuxChannel);

impl Follower {
    async fn at(h: &Harness, ch: &Channels, at: (u64, Hash32)) -> Self {
        let (ours, theirs) = tokio::net::UnixStream::pair().expect("socket pair");
        let mut server_mux = Mux::new(dugite_network::UnixBearer::new(ours), false);
        let mut server_ch =
            server_mux.subscribe(PROTOCOL_N2N_CHAINSYNC, Direction::ResponderDir, 1 << 20);
        let mut client_mux = Mux::new(dugite_network::UnixBearer::new(theirs), true);
        let client_ch =
            client_mux.subscribe(PROTOCOL_N2N_CHAINSYNC, Direction::InitiatorDir, 1 << 20);
        let provider = Arc::new(ChainDBBlockProvider {
            chain_db: h.node.chain_db.clone(),
        });
        let (blocks, rollbacks) = (ch.blocks.subscribe(), ch.rollbacks.subscribe());
        tokio::spawn(async move { server_mux.run().await });
        tokio::spawn(async move { client_mux.run().await });
        tokio::spawn(async move {
            ChainSyncServer::new()
                .run(&mut server_ch, provider.as_ref(), blocks, rollbacks)
                .await
        });
        let mut follower = Follower(client_ch);
        let points = vec![wire(at)];
        follower
            .send(ChainSyncMessage::MsgFindIntersect(points))
            .await;
        assert!(matches!(
            follower.recv().await,
            ChainSyncMessage::MsgIntersectFound { .. }
        ));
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

async fn store_tip(db: &tokio::sync::RwLock<dugite_storage::ChainDB>) -> (u64, Hash32) {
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
        let verdict_pending = tokio::time::timeout(Duration::from_millis(1000), &mut forge)
            .await
            .is_err();
        if verdict_pending {
            let refused = store_tip(&db).await;
            assert_ne!(refused, parent, "the block is on the selected chain");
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
    assert!(
        tokio::time::timeout(Duration::from_millis(1000), &mut deliver)
            .await
            .is_err(),
        "the verdict waits for the ledger"
    );
    assert_eq!(store_tip(&db).await, block);
    be_served(&mut f, block).await;
    drop(held);
    deliver.await;
    h.node.skip_era_checks_for_test = false;

    assert_eq!(store_tip(&db).await, parent);
    assert_eq!(f[0].reply().await, Reply::Back(wire(parent)));
    h.deliver(&honest).await;
    assert_eq!(f[0].next().await, forward_to(block));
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
