//! Where the server rolls a client back to: at its first `MsgRequestNext`, and
//! when notices of chain switches are late, several, or lost.
//!
//! ouroboros-consensus 5.5.0.0 `ChainDB/Impl/Follower.hs`: a new follower
//! starts at `RollBackTo GenesisPoint` (L245-246) and `followerForward` sets
//! `RollBackTo pt` for the point it finds (L455-538). `ChainSync/Server.hs`
//! L150-151 sends that as `MsgRollBackward`. `switchFork` (L545-569) moves a
//! follower to the fork's intersection only when its point is on the part of
//! the old chain that was left.
//!
//! Every case runs over the N2N and the N2C server.

use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::{broadcast, mpsc};

use super::serve_core::test_support::ForkAwareMockProvider;
use super::server::{BlockAnnouncement, ChainSyncServer, RollbackAnnouncement};
use super::{decode_message, decode_message_n2c, encode_message, ChainSyncMessage};
use crate::codec::Point;
use crate::mux::{channel::MuxChannel, Direction};
use crate::protocol::local_chainsync::server::LocalChainSyncServer;

#[derive(Clone, Copy, Debug)]
enum Wire {
    N2N,
    N2C,
}
const BOTH: [Wire; 2] = [Wire::N2N, Wire::N2C];

fn hash(slot: u64) -> [u8; 32] {
    [slot as u8; 32]
}

fn at(slot: u64) -> Point {
    match slot {
        0 => Point::Origin,
        _ => Point::Specific(slot, hash(slot)),
    }
}

/// `[7, [[slot], [], [], {}, []]]`.
fn cbor(slot: u64) -> Vec<u8> {
    vec![
        0x82, 0x07, 0x85, 0x81, 0x18, slot as u8, 0x80, 0x80, 0xa0, 0x80,
    ]
}

/// How many notices the server's channel holds.
const NOTICES: usize = 16;

/// A client of a server whose chain is A@30, B@40, C@50, D@60.
struct Client {
    chain: ForkAwareMockProvider,
    to_server: mpsc::Sender<Bytes>,
    from_server: mpsc::Receiver<(u16, Direction, Bytes)>,
    rollbacks: broadcast::Sender<RollbackAnnouncement>,
    blocks: broadcast::Sender<BlockAnnouncement>,
    wire: Wire,
}

impl Client {
    fn of(wire: Wire) -> Self {
        let chain = ForkAwareMockProvider::new();
        for (n, slot) in [30, 40, 50, 60].into_iter().enumerate() {
            let prev = if n == 0 { [0; 32] } else { hash(slot - 10) };
            chain.push_on_chain(slot, hash(slot), prev, n as u64 + 1, cbor(slot));
        }
        let served = ForkAwareMockProvider {
            chain: chain.chain.clone(),
            store: chain.store.clone(),
        };
        let (egress_tx, from_server) = mpsc::channel(64);
        let (to_server, ingress_rx) = mpsc::channel(64);
        let (blocks, blocks_rx) = broadcast::channel(16);
        let (rollbacks, rollbacks_rx) = broadcast::channel(NOTICES);
        let mut channel = MuxChannel::new(
            2,
            Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            1_000_000,
            Arc::new(AtomicUsize::new(0)),
        );
        tokio::spawn(async move {
            let (ch, p) = (&mut channel, &served);
            match wire {
                Wire::N2N => {
                    let mut server = ChainSyncServer::new();
                    server.run(ch, p, blocks_rx, rollbacks_rx).await
                }
                Wire::N2C => {
                    let mut server = LocalChainSyncServer::new();
                    server.run(ch, p, blocks_rx, rollbacks_rx).await
                }
            }
        });
        Self {
            chain,
            to_server,
            from_server,
            rollbacks,
            blocks,
            wire,
        }
    }

    async fn ask(&mut self, msg: ChainSyncMessage) -> ChainSyncMessage {
        let bytes = Bytes::from(encode_message(&msg));
        self.to_server.send(bytes).await.unwrap();
        self.reply().await
    }

    async fn reply(&mut self) -> ChainSyncMessage {
        let reply = tokio::time::timeout(Duration::from_secs(5), self.from_server.recv())
            .await
            .expect("no reply")
            .expect("the server ended");
        match self.wire {
            Wire::N2N => decode_message(&reply.2).unwrap(),
            Wire::N2C => decode_message_n2c(&reply.2).unwrap(),
        }
    }

    /// The next request is not answered: the server ends the session.
    async fn is_dropped(&mut self) -> bool {
        let request = Bytes::from(encode_message(&ChainSyncMessage::MsgRequestNext));
        // The server may have ended before the request.
        let _ = self.to_server.send(request).await;
        let reply = tokio::time::timeout(Duration::from_secs(5), self.from_server.recv());
        reply.await.expect("neither a reply nor an end").is_none()
    }

    /// The new chain's tip is announced, and the server sees it while its client
    /// asks nothing.
    async fn announce_the_new_tip(&self) {
        let tip = BlockAnnouncement {
            slot: 70,
            hash: hash(70),
            block_number: 5,
        };
        self.blocks.send(tip).unwrap();
        self.let_the_server_run().await;
    }

    async fn let_the_server_run(&self) {
        // One thread: the server runs whenever the test yields.
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    async fn intersects_at(&mut self, slot: u64) {
        let find = ChainSyncMessage::MsgFindIntersect(vec![at(slot)]);
        match self.ask(find).await {
            ChainSyncMessage::MsgIntersectFound { point, .. } => assert_eq!(point, at(slot)),
            other => panic!("expected MsgIntersectFound, got {other:?}"),
        }
    }

    async fn finds_no_intersection(&mut self) {
        let find = ChainSyncMessage::MsgFindIntersect(vec![Point::Specific(7, [0xEE; 32])]);
        let reply = self.ask(find).await;
        assert!(
            matches!(reply, ChainSyncMessage::MsgIntersectNotFound { .. }),
            "{reply:?}"
        );
    }

    /// The next reply, as `("back" | "forward" | "await", slot)`.
    async fn next(&mut self) -> (&'static str, u64) {
        let reply = self.ask(ChainSyncMessage::MsgRequestNext).await;
        Self::read(reply)
    }

    /// The reply to a request that was answered with `MsgAwaitReply`.
    async fn awaited(&mut self) -> (&'static str, u64) {
        let reply = self.reply().await;
        Self::read(reply)
    }

    fn read(reply: ChainSyncMessage) -> (&'static str, u64) {
        match reply {
            ChainSyncMessage::MsgRollBackward { point, .. } => match point {
                Point::Origin => ("back", 0),
                Point::Specific(slot, h) => {
                    assert_eq!(h, hash(slot));
                    ("back", slot)
                }
            },
            ChainSyncMessage::MsgRollForward { header, .. } => {
                // Both payloads hold the header `[slot]`: 0x81 0x18 slot.
                let i = header.windows(2).position(|w| w == [0x81, 0x18]).unwrap();
                ("forward", u64::from(header[i + 2]))
            }
            ChainSyncMessage::MsgAwaitReply => ("await", 0),
            other => panic!("unexpected {other:?}"),
        }
    }

    /// The chain becomes A@30, X@35, Y@45, Z@55, W@70.
    fn switch_chain(&self) {
        let fork = [35, 45, 55, 70];
        let mut prev = 30;
        for (n, slot) in fork.into_iter().enumerate() {
            let no = n as u64 + 2;
            self.chain
                .put_fork(slot, hash(slot), hash(prev), no, cbor(slot));
            prev = slot;
        }
        self.chain
            .replace_chain([30, 35, 45, 55, 70].map(hash).to_vec());
    }

    fn announce_the_switch(&self) {
        self.announce_a_cut(30, &[40, 50, 60]);
    }

    /// The new branch had a block at 65 for a while.
    fn announce_a_cut_at_55(&self) {
        self.announce_a_cut(55, &[65]);
    }

    fn announce_a_cut(&self, slot: u64, dropped: &[u64]) {
        self.rollbacks
            .send(RollbackAnnouncement {
                slot,
                hash: hash(slot),
                dropped: dropped.iter().map(|slot| hash(*slot)).collect(),
            })
            .unwrap();
    }

    /// The blocks that the first switch left are deleted from the VolatileDB.
    fn delete_the_old_branch(&self) {
        let mut store = self.chain.store.lock().unwrap();
        for slot in [40, 50, 60] {
            store.remove(&hash(slot)).unwrap();
        }
    }

    async fn gets_the_new_branch(&mut self, case: &str) {
        for slot in [35, 45, 55, 70] {
            assert_eq!(self.next().await, ("forward", slot), "{case}");
        }
        assert_eq!(self.next().await, ("await", 0), "{case}");
    }
}

#[tokio::test]
async fn the_first_reply_after_an_intersection_is_a_rollback_to_it() {
    for wire in BOTH {
        let after = [
            (0, ("forward", 30)),
            (30, ("forward", 40)),
            (50, ("forward", 60)),
            (60, ("await", 0)),
        ];
        for (slot, then) in after {
            let mut client = Client::of(wire);
            client.intersects_at(slot).await;
            assert_eq!(client.next().await, ("back", slot), "{wire:?}");
            assert_eq!(client.next().await, then, "{wire:?} after {slot}");
        }
    }
}

#[tokio::test]
async fn a_second_intersection_is_followed_by_its_own_rollback() {
    for wire in BOTH {
        let mut client = Client::of(wire);
        client.intersects_at(30).await;
        assert_eq!(client.next().await, ("back", 30), "{wire:?}");
        assert_eq!(client.next().await, ("forward", 40), "{wire:?}");
        // To the point that the server is at already, back, and to genesis.
        for (slot, then) in [(40, 50), (30, 40), (0, 30)] {
            client.intersects_at(slot).await;
            assert_eq!(client.next().await, ("back", slot), "{wire:?}");
            assert_eq!(client.next().await, ("forward", then), "{wire:?}");
        }
        // Only the last of two intersections counts.
        client.intersects_at(30).await;
        client.intersects_at(50).await;
        assert_eq!(client.next().await, ("back", 50), "{wire:?}");
        assert_eq!(client.next().await, ("forward", 60), "{wire:?}");
    }
}

#[tokio::test]
async fn a_client_without_an_intersection_starts_with_a_rollback_to_genesis() {
    for wire in BOTH {
        for asks_first in [false, true] {
            let mut client = Client::of(wire);
            if asks_first {
                client.finds_no_intersection().await;
            }
            assert_eq!(client.next().await, ("back", 0), "{wire:?}");
            assert_eq!(client.next().await, ("forward", 30), "{wire:?}");
            assert_eq!(client.next().await, ("forward", 40), "{wire:?}");
        }
    }
}

#[tokio::test]
async fn a_failed_intersection_changes_nothing() {
    for wire in BOTH {
        let mut client = Client::of(wire);
        client.intersects_at(40).await;
        client.finds_no_intersection().await;
        assert_eq!(client.next().await, ("back", 40), "{wire:?}");
        assert_eq!(client.next().await, ("forward", 50), "{wire:?}");
        client.finds_no_intersection().await;
        assert_eq!(client.next().await, ("forward", 60), "{wire:?}");
    }
}

/// The chain switches between the intersection and the first request. The
/// announcement of the switch is sent only after the ledger has followed, so
/// the server may have rolled the client back from the chain by then.
#[tokio::test]
async fn a_switch_before_the_first_request_gives_one_rollback_to_the_fork() {
    #[derive(Clone, Copy, Debug)]
    enum Announced {
        BeforeTheFirstRequest,
        AfterTheRollback,
        AfterABlock,
    }
    use Announced::*;
    for wire in BOTH {
        for announced in [BeforeTheFirstRequest, AfterTheRollback, AfterABlock] {
            for (slot, back_to) in [(60, 30), (40, 30), (30, 30), (0, 0)] {
                let case = format!("{wire:?} {announced:?} from {slot}");
                let mut client = Client::of(wire);
                client.intersects_at(slot).await;
                client.switch_chain();
                if matches!(announced, BeforeTheFirstRequest) {
                    client.announce_the_switch();
                }
                assert_eq!(client.next().await, ("back", back_to), "{case}");
                if matches!(announced, AfterTheRollback) {
                    client.announce_the_switch();
                }
                if back_to == 0 {
                    assert_eq!(client.next().await, ("forward", 30), "{case}");
                }
                assert_eq!(client.next().await, ("forward", 35), "{case}");
                if matches!(announced, AfterABlock) {
                    client.announce_the_switch();
                }
                for next in [45, 55, 70] {
                    assert_eq!(client.next().await, ("forward", next), "{case}");
                }
            }
        }
    }
}

/// A switch that is announced after the client intersected on the new chain
/// is not news to that client.
#[tokio::test]
async fn an_older_switch_does_not_move_a_client_that_is_on_the_new_chain() {
    for wire in BOTH {
        let mut client = Client::of(wire);
        client.switch_chain();
        client.intersects_at(45).await;
        client.announce_the_switch();
        assert_eq!(client.next().await, ("back", 45), "{wire:?}");
        assert_eq!(client.next().await, ("forward", 55), "{wire:?}");
    }
}

/// More notices than the channel holds are sent while the client waits at the
/// old tip. It knows nothing of the new branch, so only the common ancestor
/// will do: not our tip, and not a point from one of the notices left.
#[tokio::test]
async fn lost_notices_do_not_send_a_waiting_client_to_a_block_it_never_saw() {
    for wire in BOTH {
        let mut client = Client::of(wire);
        client.intersects_at(60).await;
        assert_eq!(client.next().await, ("back", 60), "{wire:?}");
        assert_eq!(client.next().await, ("await", 0), "{wire:?}");
        // No await point: the server runs only when all of it has happened.
        client.switch_chain();
        client.announce_the_switch();
        for _ in 0..NOTICES + 4 {
            client.announce_a_cut_at_55();
        }
        assert_eq!(client.awaited().await, ("back", 30), "{wire:?}");
        client.gets_the_new_branch(&format!("{wire:?}")).await;
    }
}

/// The same between two requests, with and without a loss: the chain left the
/// client's branch at 30 and then switched again at 55.
#[tokio::test]
async fn a_second_switch_does_not_hide_the_first() {
    for wire in BOTH {
        for more in [1, NOTICES + 4] {
            let case = format!("{wire:?}, {more} more");
            let mut client = Client::of(wire);
            client.intersects_at(50).await;
            assert_eq!(client.next().await, ("back", 50), "{case}");
            assert_eq!(client.next().await, ("forward", 60), "{case}");
            client.switch_chain();
            client.announce_the_switch();
            for _ in 0..more {
                client.announce_a_cut_at_55();
            }
            assert_eq!(client.next().await, ("back", 30), "{case}");
            client.gets_the_new_branch(&case).await;
        }
    }
}

/// The client asks nothing for so long that its block is deleted from the
/// VolatileDB: its ancestors cannot be walked any more and the notices are the
/// only record of the fork. If the one for its block is lost too, the session
/// ends: a rollback to genesis would make a local client throw away all it has.
#[tokio::test]
async fn a_deleted_block_is_rolled_back_by_the_notices() {
    for wire in BOTH {
        for served_first in [false, true] {
            for (more, back_to) in [(0, Some(30)), (1, Some(30)), (NOTICES + 4, None)] {
                let case = format!("{wire:?}, served {served_first}, {more} more");
                let mut client = Client::of(wire);
                client.intersects_at(60).await;
                if served_first {
                    assert_eq!(client.next().await, ("back", 60), "{case}");
                }
                client.switch_chain();
                client.delete_the_old_branch();
                client.announce_the_switch();
                for _ in 0..more {
                    client.announce_a_cut_at_55();
                }
                let Some(back_to) = back_to else {
                    assert!(client.is_dropped().await, "{case}");
                    continue;
                };
                assert_eq!(client.next().await, ("back", back_to), "{case}");
                client.gets_the_new_branch(&case).await;
            }
        }
    }
}

/// The chain switches while the client asks nothing, and the old branch is deleted
/// before it asks again. A switch in the store sends no notice, so the server has
/// to look when the new tip is announced, as Haskell's `switchFork` moves a
/// follower when the chain changes. Notices that come later, or too many, change
/// nothing.
#[tokio::test]
async fn an_idle_client_is_moved_when_the_chain_switches() {
    for wire in BOTH {
        for (slot, back_to) in [(60, 30), (40, 30), (30, 30)] {
            for served_first in [false, true] {
                for notices in [0, 1, NOTICES + 4] {
                    let case =
                        format!("{wire:?} at {slot}, served {served_first}, {notices} notices");
                    let mut client = Client::of(wire);
                    client.intersects_at(slot).await;
                    if served_first {
                        assert_eq!(client.next().await, ("back", slot), "{case}");
                    }
                    client.switch_chain();
                    client.announce_the_new_tip().await;
                    client.delete_the_old_branch();
                    for _ in 0..notices {
                        client.announce_a_cut_at_55();
                    }
                    client.let_the_server_run().await;
                    // Served up to 30 and still on the chain: no rollback is due.
                    if !(served_first && slot == back_to) {
                        assert_eq!(client.next().await, ("back", back_to), "{case}");
                    }
                    client.gets_the_new_branch(&case).await;
                }
            }
        }
    }
}

/// A notice moves an idle client at once, before more of them push it out of the
/// queue. The old branch is gone from the store by then.
#[tokio::test]
async fn an_idle_client_is_moved_by_a_notice() {
    for wire in BOTH {
        let mut client = Client::of(wire);
        client.intersects_at(50).await;
        assert_eq!(client.next().await, ("back", 50), "{wire:?}");
        client.switch_chain();
        client.delete_the_old_branch();
        client.announce_the_switch();
        client.let_the_server_run().await;
        for _ in 0..NOTICES + 4 {
            client.announce_a_cut_at_55();
        }
        assert_eq!(client.next().await, ("back", 30), "{wire:?}");
        client.gets_the_new_branch(&format!("{wire:?}")).await;
    }
}

/// A branch that leaves the chain at genesis is rolled back to genesis, while its
/// blocks are stored and after they were deleted, with a notice that says so.
#[tokio::test]
async fn genesis_is_the_answer_when_it_is_the_intersection() {
    for wire in BOTH {
        for noticed in [false, true] {
            let case = format!("{wire:?}, noticed {noticed}");
            let mut client = Client::of(wire);
            client.intersects_at(60).await;
            client.chain.put_fork(25, hash(25), [0; 32], 1, cbor(25));
            client.chain.replace_chain(vec![hash(25)]);
            if noticed {
                client.delete_the_old_branch();
                client.announce_a_cut(0, &[30, 40, 50, 60]);
            }
            assert_eq!(client.next().await, ("back", 0), "{case}");
            assert_eq!(client.next().await, ("forward", 25), "{case}");
        }
    }
}
