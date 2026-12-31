//! What peers and local clients see of a block that the ledger has still to judge: nothing.
//!
//! Haskell validates a candidate before it becomes the current chain (`validateCandidate` before
//! `switchTo`, ouroboros-consensus 12.0.1 `ChainDB/Impl/ChainSel.hs`), and followers, iterators
//! and local clients read the current chain only. Here the selected chain is moved first, so
//! each test holds the ledger (a read guard) between a block's storage and its verdict, and asks
//! in every way there is: ChainSync of both kinds, BlockFetch, and gRPC.
//!
//! The servers are the real ones on the node's `ChainDBBlockProvider`, over a mux on a socket
//! pair.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use dugite_network::codec::Point as WirePoint;
use dugite_network::protocol::blockfetch::server::BlockFetchServer;
use dugite_network::protocol::blockfetch::{self, BlockFetchMessage};
use dugite_network::protocol::chainsync::server::ChainSyncServer;
use dugite_network::protocol::chainsync::{
    decode_message, decode_message_n2c, encode_message, ChainSyncMessage,
};
use dugite_network::protocol::local_chainsync::server::LocalChainSyncServer;
use dugite_network::protocol::{
    PROTOCOL_N2C_CHAINSYNC, PROTOCOL_N2N_BLOCKFETCH, PROTOCOL_N2N_CHAINSYNC,
};
use dugite_network::{BlockProvider, Direction, Mux, MuxChannel, UnixBearer};
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_rpc::LedgerContext;
use dugite_storage::SharedChainDb;

use super::announce_order_tests::pool_a_refused_block;
use super::body_binding_tests::{forge_with, missing_input_spend, point};
use super::deferred_phase2_tests::{deferring_harness, deliver_deferred, poison, utxo};
use super::era_tag_tests::{pool_credentials_with_counter, retag, Harness, EPOCH_LENGTH};
use super::rollback_window_tests::restart;
use super::serve::ChainDBBlockProvider;
use super::startup_replay_tests::{extend, lsm_storage};

type At = (u64, Hash32);

#[derive(Debug, PartialEq, Clone)]
enum Reply {
    Forward { block: Hash32, tip: Hash32 },
    Back(WirePoint),
    Await,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Wire {
    N2n,
    N2c,
}

fn wire(p: At) -> WirePoint {
    WirePoint::Specific(p.0, *p.1.as_bytes())
}

/// The two ends of a mini-protocol: ours, and the client's.
fn channels(protocol: u16) -> (MuxChannel, MuxChannel) {
    let (ours, theirs) = tokio::net::UnixStream::pair().expect("socket pair");
    let mut server = Mux::new(UnixBearer::new(ours), false);
    let server_ch = server.subscribe(protocol, Direction::ResponderDir, 1 << 20);
    let mut client = Mux::new(UnixBearer::new(theirs), true);
    let client_ch = client.subscribe(protocol, Direction::InitiatorDir, 1 << 20);
    tokio::spawn(async move { server.run().await });
    tokio::spawn(async move { client.run().await });
    (server_ch, client_ch)
}

/// A client of one of the ChainSync servers.
struct Follower {
    wire: Wire,
    ch: MuxChannel,
    /// Our tip, as the last answer to an intersection had it.
    tip: Option<Hash32>,
}

impl Follower {
    fn new(chain_db: &Arc<SharedChainDb>, wire: Wire) -> Self {
        let chain_db = chain_db.clone();
        let provider = ChainDBBlockProvider { chain_db };
        let protocol = match wire {
            Wire::N2n => PROTOCOL_N2N_CHAINSYNC,
            Wire::N2c => PROTOCOL_N2C_CHAINSYNC,
        };
        let (mut ours, ch) = channels(protocol);
        tokio::spawn(async move {
            match wire {
                Wire::N2n => ChainSyncServer::new().run(&mut ours, &provider).await,
                Wire::N2c => LocalChainSyncServer::new().run(&mut ours, &provider).await,
            }
        });
        let tip = None;
        Self { wire, ch, tip }
    }

    /// Intersected at `at`, and sent back to it.
    async fn at(chain_db: &Arc<SharedChainDb>, wire: Wire, at: At) -> Self {
        let mut follower = Self::new(chain_db, wire);
        assert!(follower.intersects(at).await);
        // The first reply after an intersection is a rollback to it.
        assert_eq!(follower.next().await, Reply::Back(self::wire(at)));
        follower
    }

    async fn intersects(&mut self, at: At) -> bool {
        self.send(ChainSyncMessage::MsgFindIntersect(vec![wire(at)]))
            .await;
        let (found, tip) = match self.recv().await {
            ChainSyncMessage::MsgIntersectFound { tip_hash, .. } => (true, tip_hash),
            ChainSyncMessage::MsgIntersectNotFound { tip_hash, .. } => (false, tip_hash),
            other => panic!("unexpected {other:?}"),
        };
        self.tip = Some(Hash32::from_bytes(tip));
        found
    }

    async fn send(&mut self, msg: ChainSyncMessage) {
        self.ch.send(encode_message(&msg)).await.expect("send");
    }

    async fn recv(&mut self) -> ChainSyncMessage {
        let bytes = tokio::time::timeout(Duration::from_secs(5), self.ch.recv())
            .await
            .expect("the server answers promptly")
            .expect("open");
        match self.wire {
            Wire::N2n => decode_message(&bytes),
            Wire::N2c => decode_message_n2c(&bytes),
        }
        .expect("decodes")
    }

    /// The hash of the block in a `MsgRollForward`: `[era, #6.24(header)]` or `#6.24(block)`.
    fn hash_in(&self, payload: &[u8]) -> Hash32 {
        let mut d = minicbor::Decoder::new(payload);
        if self.wire == Wire::N2n {
            d.array().expect("the HFC wrapper");
            d.u32().expect("the era");
        }
        d.tag().expect("tag 24");
        let bytes = d.bytes().expect("bytes");
        match self.wire {
            Wire::N2n => dugite_primitives::hash::blake2b_256(bytes),
            Wire::N2c => *dugite_serialization::decode_block(bytes).unwrap().hash(),
        }
    }

    /// The next reply, whether or not `MsgAwaitReply` came before it.
    async fn reply(&mut self) -> Reply {
        match self.recv().await {
            ChainSyncMessage::MsgRollForward {
                header, tip_hash, ..
            } => Reply::Forward {
                block: self.hash_in(&header),
                tip: Hash32::from_bytes(tip_hash),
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

/// `blocks` in one go: the chain has moved to the last one before the first is announced.
fn forward(blocks: &[At]) -> Vec<Reply> {
    let tip = blocks[blocks.len() - 1].1;
    let reply = |b: &At| Reply::Forward { block: b.1, tip };
    blocks.iter().map(reply).collect()
}

fn rpc_of(node: &super::Node) -> crate::rpc_adapter::NodeRpcAdapter {
    let validator = Arc::new(node.ledger_tx_validator());
    let slots = validator.slot_config;
    crate::rpc_adapter::NodeRpcAdapter::new(
        node.chain_db.clone(),
        node.ledger_state.clone(),
        node.mempool.clone(),
        validator,
        slots,
        None,
        node.era_history.clone(),
    )
}

/// Whoever can ask the node for its chain.
struct Clients {
    chain_db: Arc<SharedChainDb>,
    rpc: crate::rpc_adapter::NodeRpcAdapter,
    /// One of each kind that has all blocks, and waits.
    waiting: Vec<Follower>,
}

impl Clients {
    async fn at(h: &Harness, at: At) -> Self {
        let chain_db = h.node.chain_db.clone();
        let mut waiting = vec![];
        for wire in [Wire::N2n, Wire::N2c] {
            let mut follower = Follower::at(&chain_db, wire, at).await;
            assert_eq!(follower.next().await, Reply::Await);
            waiting.push(follower);
        }
        Self {
            chain_db,
            rpc: rpc_of(&h.node),
            waiting,
        }
    }

    /// The chain ends at `tip` for everybody who asks now, and has none of `blocks`.
    async fn nobody_sees(&self, blocks: &[At], tip: At) {
        for wire in [Wire::N2n, Wire::N2c] {
            let mut follower = Follower::new(&self.chain_db, wire);
            for block in blocks {
                assert!(!follower.intersects(*block).await, "{wire:?}: {block:?}");
                assert_eq!(follower.tip, Some(tip.1), "{wire:?}: our tip");
            }
            let mut follower = Follower::at(&self.chain_db, wire, tip).await;
            assert_eq!(follower.tip, Some(tip.1), "{wire:?}: our tip");
            assert_eq!(follower.next().await, Reply::Await, "{wire:?}");
        }
        let chain_db = self.chain_db.clone();
        let provider = ChainDBBlockProvider { chain_db };
        for block in blocks {
            assert!(provider.get_block(block.1.as_bytes()).is_none());
            assert!(!provider.has_block(block.1.as_bytes()));
            assert!(!self.fetches(*block, *block).await, "BlockFetch");
            assert!(!self.fetches(tip, *block).await, "BlockFetch, a range");
            let by_hash = self.rpc.block_by_hash(&block.1).await.unwrap();
            assert!(by_hash.is_none(), "gRPC, by hash");
            let at_slot = self.rpc.block_at_slot(block.0).await.unwrap();
            let at_slot = at_slot.is_some_and(|b| b.hash == *block.1.as_bytes());
            assert!(!at_slot, "gRPC, at its slot");
            let found = self.rpc.intersect(&[point(*block)]).await.unwrap();
            assert_eq!(found, None, "gRPC, intersection");
        }
        assert!(self.fetches(tip, tip).await, "control");
        assert!(provider.get_block(tip.1.as_bytes()).is_some(), "control");
        assert_eq!(self.rpc.tip().await.unwrap().hash, *tip.1.as_bytes());
        assert!(self.rpc.block_after(tip.0).await.unwrap().is_none());
        let range = self.rpc.blocks_range(tip.0, u64::MAX, 100).await.unwrap();
        assert_eq!(range.len(), 1, "gRPC, a range");
    }

    async fn fetches(&self, from: At, to: At) -> bool {
        let (mut ours, mut ch) = channels(PROTOCOL_N2N_BLOCKFETCH);
        let chain_db = self.chain_db.clone();
        let provider = ChainDBBlockProvider { chain_db };
        tokio::spawn(async move { BlockFetchServer::run(&mut ours, &provider).await });
        let (from, to) = (wire(from), wire(to));
        let ask = BlockFetchMessage::MsgRequestRange { from, to };
        ch.send(blockfetch::encode_message(&ask)).await.unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(5), ch.recv()).await;
        match blockfetch::decode_message(&answer.unwrap().unwrap()).unwrap() {
            BlockFetchMessage::MsgStartBatch => true,
            BlockFetchMessage::MsgNoBlocks => false,
            other => panic!("unexpected {other:?}"),
        }
    }

    /// Everything that the waiting followers have been told since: `replies`, in this order, and
    /// no more. They wait again.
    async fn were_told(&mut self, replies: &[Reply]) {
        assert!(!replies.is_empty(), "a waiting follower cannot be asked");
        for follower in &mut self.waiting {
            for (n, wanted) in replies.iter().enumerate() {
                let got = match n {
                    0 => follower.reply().await,
                    _ => follower.next().await,
                };
                assert_eq!(got, *wanted, "{:?}, reply {n}", follower.wire);
            }
            assert_eq!(follower.next().await, Reply::Await, "{:?}", follower.wire);
        }
    }
}

type Work<'a> = Pin<Box<dyn Future<Output = ()> + 'a>>;

/// Run `work` until the store's tip is another block than `old`, whose verdict the ledger then
/// still owes. `None` if `work` ends first.
async fn until_stored_on(db: &SharedChainDb, old: At, work: &mut Work<'_>) -> Option<At> {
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

/// Run `check` while `work` waits for the ledger. It has to be polled all the while: it can be the
/// next one to get the ChainDB, and nobody else gets that until it has had its turn.
async fn meanwhile(work: &mut Work<'_>, check: impl Future<Output = ()>) {
    tokio::select! {
        () = work => panic!("it waits for the ledger"),
        () = check => {}
    }
}

async fn store_tip(db: &SharedChainDb) -> At {
    match db.read().await.get_tip().point {
        Point::Specific(s, h) => (s.0, h),
        Point::Origin => panic!("the store has a tip"),
    }
}

/// Deliver `cbor` with the ledger held: `blocks`, which are selected by it, are not to be seen.
async fn deliver_unseen(h: &mut Harness, clients: &Clients, cbor: &[u8], blocks: &[At], old: At) {
    let (ledger, db) = (h.node.ledger_state.clone(), h.node.chain_db.clone());
    let held = ledger.read().await;
    let mut deliver: Work = Box::pin(async {
        h.deliver(cbor).await;
    });
    let stored = until_stored_on(&db, old, &mut deliver).await;
    assert_eq!(stored, blocks.last().copied(), "waits for the ledger");
    meanwhile(&mut deliver, clients.nobody_sees(blocks, old)).await;
    drop(held);
    deliver.await;
}

/// Forge up to the first slot the node leads, whose block the ledger refuses, and hold the ledger
/// while the block is on the selected chain. Returns the refused block.
async fn forge_a_refused_block(h: &mut Harness, parent: At, clients: Option<&Clients>) -> At {
    let (ledger, db) = (h.node.ledger_state.clone(), h.node.chain_db.clone());
    let held = ledger.read().await;
    for slot in parent.0 + 1..EPOCH_LENGTH - 1 {
        let mut forge: Work = Box::pin(async {
            h.node.try_forge_block_at(SlotNo(slot)).await;
        });
        if let Some(refused) = until_stored_on(&db, parent, &mut forge).await {
            if let Some(clients) = clients {
                meanwhile(&mut forge, clients.nobody_sees(&[refused], parent)).await;
            }
            drop(held);
            forge.await;
            return refused;
        }
    }
    panic!("the node leads a slot");
}

/// Our own block, refused by the ledger. The next one is all that a waiting client hears of.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_forged_block_is_never_seen() {
    let mut h = Harness::new(9).await;
    let parent = h.bootstrap(Era::Conway, 9).await;
    pool_a_refused_block(&mut h).await;
    let mut clients = Clients::at(&h, parent).await;

    let refused = forge_a_refused_block(&mut h, parent, Some(&clients)).await;
    assert_eq!(store_tip(&h.node.chain_db).await, parent);
    // Nor does a reopened store have it (its parent is volatile here).
    let reopened = dugite_storage::VolatileDB::open(
        &h.dir.path().join("db").join("volatile"),
        dugite_storage::Durability::NoImmutableStore,
    )
    .expect("reopen");
    assert!(reopened.has_block(&parent.1) && !reopened.has_block(&refused.1));
    drop(reopened);
    clients.nobody_sees(&[refused], parent).await;

    let next = h
        .forge_first_block_in(refused.0 + 1, EPOCH_LENGTH - 1)
        .await
        .expect("the node forges on the parent");
    clients.were_told(&forward(&[next])).await;
}

/// A peer's block whose stored copy is discarded (a wrong era tag the node's own checks let
/// through). The honest copy of the same block is seen.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_discarded_copy_is_never_seen() {
    let mut h = Harness::new(10).await;
    let parent = h.bootstrap(Era::Conway, 10).await;
    let (slot, honest) = h
        .honest_leader_block(Era::Conway, 10, parent.0 + 1, parent.0 + 100, 2, parent.1)
        .await;
    let block = (slot, *h.decode(&honest).unwrap().hash());
    let mut clients = Clients::at(&h, parent).await;

    h.node.skip_era_checks_for_test = true;
    deliver_unseen(&mut h, &clients, &retag(&honest, 6), &[block], parent).await;
    h.node.skip_era_checks_for_test = false;

    assert_eq!(store_tip(&h.node.chain_db).await, parent);
    clients.nobody_sees(&[block], parent).await;
    h.deliver(&honest).await;
    clients.were_told(&forward(&[block])).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_with_an_invalid_body_is_never_seen() {
    let mut h = Harness::new_with(10, 40, dugite_storage::StorageConfig::default()).await;
    let parent = h.bootstrap(Era::Conway, 10).await;
    let (slot, _) = h
        .honest_leader_block(Era::Conway, 10, parent.0 + 1, parent.0 + 200, 2, parent.1)
        .await;
    let bad = forge_with(&mut h, slot, 2, parent.1, vec![missing_input_spend()]).await;
    let block = (slot, *h.decode(&bad).unwrap().hash());
    let mut clients = Clients::at(&h, parent).await;

    deliver_unseen(&mut h, &clients, &bad, &[block], parent).await;
    assert!(h.is_marked_invalid(&block.1).await, "control");
    clients.nobody_sees(&[block], parent).await;
    let next = extend(&mut h, slot + 1, 2, parent.1).await;
    clients.were_told(&forward(&[next])).await;
}

/// A fork of three blocks against our one. Refused at its first, middle or last block, only what
/// the node settles on is seen; taken whole, it is one roll back and then each block once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fork_is_seen_when_the_switch_has_settled() {
    for refused in [Some(0), Some(1), Some(2), None] {
        let mut h = Harness::new_with(10, 40, dugite_storage::StorageConfig::default()).await;
        let a = h.bootstrap(Era::Conway, 10).await;
        let ours = extend(&mut h, a.0 + 1, 2, a.1).await;
        let mut clients = Clients::at(&h, ours).await;

        let (mut from, mut parent) = (ours.0 + 20, a.1);
        let (mut fork, mut last) = (vec![], vec![]);
        for n in 0..3 {
            let number = 2 + n as u64;
            let (slot, good) = h
                .honest_leader_block(Era::Conway, 10, from, from + 300, number, parent)
                .await;
            let cbor = match refused == Some(n) {
                true => forge_with(&mut h, slot, number, parent, vec![missing_input_spend()]).await,
                false => good,
            };
            let block = h.decode(&cbor).unwrap();
            if n < 2 {
                // Stored without a selection.
                let (at, no) = (block.slot(), block.block_number());
                let mut db = h.node.chain_db.write().await;
                let add = db.add_block(*block.hash(), at, no, *block.prev_hash(), cbor.clone());
                add.unwrap();
            }
            (from, parent, last) = (slot + 1, *block.hash(), cbor);
            fork.push((slot, parent));
        }
        deliver_unseen(&mut h, &clients, &last, &fork, ours).await;

        let back = Reply::Back(wire(a));
        let (end, number) = match refused {
            None => (fork[2], 5),
            // The valid part of the fork is longer than our chain.
            Some(2) => (fork[1], 4),
            // Two blocks each, and ours was there first.
            Some(_) => (ours, 3),
        };
        assert_eq!(h.ledger_tip_point().await, point(end), "{refused:?}");
        if end == ours {
            clients.nobody_sees(&fork, ours).await;
        } else {
            let to = fork.iter().position(|b| *b == end).unwrap();
            let told = [vec![back], forward(&fork[..=to])].concat();
            clients.were_told(&told).await;
            clients.nobody_sees(&fork[to + 1..], end).await;
        }
        let next = extend(&mut h, fork[2].0 + 1, number, end.1).await;
        clients.were_told(&forward(&[next])).await;
    }
}

/// Deferred blocks are applied, and are seen once their scripts have run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_is_not_seen_before_its_scripts_have_run() {
    let (mut h, a) = deferring_harness().await;
    let mut clients = Clients::at(&h, a).await;
    let b = deliver_deferred(&mut h, a, 2, None).await;
    let b = (b.slot().0, *b.hash());
    let c = deliver_deferred(&mut h, b, 3, Some(utxo(0x46))).await;
    let c = (c.slot().0, *c.hash());
    assert_eq!(h.ledger_tip_point().await, point(c), "control");
    clients.nobody_sees(&[b, c], a).await;
    poison(&mut h, 1);
    h.node.flush_pending_phase2(false, None).await;
    clients.were_told(&forward(&[b])).await;
    clients.nobody_sees(&[c], b).await;
}

/// A visible block that is refused after all, as a script failure found late can do: whoever
/// has it goes back to its parent, whoever has not hears nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn followers_of_a_block_that_is_taken_off_go_back_to_its_parent() {
    let mut h = Harness::new_with(10, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, 10).await;
    let b = extend(&mut h, a.0 + 1, 2, a.1).await;
    let c = extend(&mut h, b.0 + 1, 3, b.1).await;
    let mut clients = Clients::at(&h, c).await;
    let mut behind = Follower::at(&clients.chain_db, Wire::N2n, a).await;
    let cause = dugite_storage::InvalidCause::Block;
    h.node
        .mark_block_invalid((SlotNo(b.0), b.1), "test", cause)
        .await;
    clients.were_told(&[Reply::Back(wire(a))]).await;
    assert_eq!(behind.next().await, Reply::Await);
}

/// The node takes one block after another off its chain while a follower asks for nothing. It has
/// missed nothing afterwards: it goes back to the last block it has that is still on the chain,
/// and on from there, also when its own blocks are not stored any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_follower_that_was_busy_goes_back_to_the_chain() {
    for removed in [false, true] {
        let mut h = Harness::new_with(10, 40, dugite_storage::StorageConfig::default()).await;
        let a = h.bootstrap(Era::Conway, 10).await;
        let b = extend(&mut h, a.0 + 1, 2, a.1).await;
        let c = extend(&mut h, b.0 + 1, 3, b.1).await;
        let chain_db = h.node.chain_db.clone();
        let mut busy = [
            Follower::at(&chain_db, Wire::N2n, c).await,
            Follower::at(&chain_db, Wire::N2c, c).await,
        ];
        take_off(&h, removed, c, b).await;
        take_off(&h, removed, b, a).await;
        let d = extend(&mut h, c.0 + 1, 2, a.1).await;
        take_off(&h, removed, d, a).await;
        let e = extend(&mut h, d.0 + 1, 2, a.1).await;
        assert_eq!(chain_db.read().await.has_block(&c.1), !removed, "control");
        for follower in &mut busy {
            assert_eq!(follower.next().await, Reply::Back(wire(a)));
            assert_eq!(follower.next().await, forward(&[e])[0]);
            assert_eq!(follower.next().await, Reply::Await);
        }
    }
}

/// The last block leaves the chain: it is refused, or it is `removed` from the store.
async fn take_off(h: &Harness, removed: bool, block: At, before: At) {
    if removed {
        h.node.unstore_block(block.1, &point(before)).await;
        assert!(h.node.handle_ledger_rollback(&point(before)).await);
    } else {
        let cause = dugite_storage::InvalidCause::Block;
        let block = (SlotNo(block.0), block.1);
        let before = point(before);
        h.node
            .abandon_failed_fork(block, "test", &before, cause)
            .await;
    }
    assert_eq!(h.ledger_tip_point().await, point(before), "control");
}

/// Two blocks, both in the ImmutableDB. Returns the second.
async fn bootstrap_immutable(h: &mut Harness) -> At {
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
/// once the block is off it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_block_on_the_immutable_tip_leaves_the_chain_there() {
    let mut h = Harness::new(9).await;
    let parent = bootstrap_immutable(&mut h).await;
    pool_a_refused_block(&mut h).await;
    let mut clients = Clients::at(&h, parent).await;

    let refused = forge_a_refused_block(&mut h, parent, Some(&clients)).await;
    assert_eq!(store_tip(&h.node.chain_db).await, parent);
    assert_eq!(h.ledger_tip_point().await, point(parent));
    let next = h
        .forge_first_block_in(refused.0 + 1, EPOCH_LENGTH - 1)
        .await
        .expect("the node forges on the immutable tip");
    clients.were_told(&forward(&[next])).await;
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
    let refused = forge_a_refused_block(&mut h, parent, None).await;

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

/// From the adoption of a block to its header at a peer that waits for it, over a socket, while a
/// chain grows to 10,000 blocks and is copied to the ImmutableDB as on a running node.
/// `cargo test --release -- --ignored --nocapture the_time_to_a_waiting_peer`
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement"]
async fn the_time_to_a_waiting_peer() {
    let long_epoch = |genesis: String| {
        let (short, long) = (format!("{EPOCH_LENGTH},"), "1000000,");
        genesis.replace(
            &format!("\"epochLength\": {short}"),
            &format!("\"epochLength\": {long}"),
        )
    };
    let storage = dugite_storage::StorageConfig::default();
    let mut h = Harness::new_with_genesis(10, 2_160, storage, long_epoch).await;
    let mut tip = h.bootstrap(Era::Conway, 10).await;
    let mut peer = Follower::at(&h.node.chain_db, Wire::N2n, tip).await;
    let mut times = vec![];
    for number in 2..=10_000 {
        peer.send(ChainSyncMessage::MsgRequestNext).await;
        assert_eq!(peer.reply().await, Reply::Await);
        let waits = tokio::spawn(async move {
            let reply = peer.reply().await;
            (std::time::Instant::now(), reply, peer)
        });
        h.node.visible_chain.times.lock().clear();
        tip = extend(&mut h, tip.0 + 1, number, tip.1).await;
        let (got, reply, back) = waits.await.unwrap();
        assert!(matches!(reply, Reply::Forward { .. }));
        times.push(got - h.node.visible_chain.times.lock()[0].0);
        peer = back;
        if number % 256 == 0 {
            h.node.run_background_maintenance().await;
        }
        if number % 1_000 == 0 {
            times.sort();
            let of = |part| times[(times.len() - 1) * part / 100];
            let (median, late, worst) = (of(50), of(95), of(100));
            println!(
                "adoption to header at a peer, up to block {number}: median {median:?}, \
                 95% {late:?}, worst {worst:?}"
            );
            times.clear();
        }
    }
    let db = h.node.chain_db.read().await;
    let immutable = db.get_immutable_tip().block_number.0;
    assert!(
        immutable >= 7_000,
        "control: copied up to block {immutable}"
    );
}
