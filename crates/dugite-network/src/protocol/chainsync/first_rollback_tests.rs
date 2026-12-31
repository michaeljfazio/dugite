//! The exact messages a client gets: at its first `MsgRequestNext`, and when the chain switches,
//! once or often, before it asks or while it waits.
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
use tokio::sync::mpsc;

use super::serve_core::test_support::TestChain;
use super::server::ChainSyncServer;
use super::{decode_message, decode_message_n2c, encode_message, ChainSyncMessage};
use crate::codec::Point;
use crate::mux::{channel::MuxChannel, Direction};
use crate::protocol::local_chainsync::server::LocalChainSyncServer;
use crate::ServedBlock;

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

/// More switches than any queue of them would hold.
const MANY: usize = 300;

fn blocks(slots: &[u64]) -> Vec<ServedBlock> {
    slots.iter().map(|s| (*s, hash(*s), cbor(*s))).collect()
}

/// A client of a server whose chain is A@30, B@40, C@50, D@60.
struct Client {
    chain: TestChain,
    to_server: mpsc::Sender<Bytes>,
    from_server: mpsc::Receiver<(u16, Direction, Bytes)>,
    wire: Wire,
}

impl Client {
    fn of(wire: Wire) -> Self {
        let chain = TestChain::new(blocks(&[30, 40, 50, 60]));
        let served = chain.clone();
        let (egress_tx, from_server) = mpsc::channel(64);
        let (to_server, ingress_rx) = mpsc::channel(64);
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
                Wire::N2N => ChainSyncServer::new().run(ch, p).await,
                Wire::N2C => LocalChainSyncServer::new().run(ch, p).await,
            }
        });
        Self {
            chain,
            to_server,
            from_server,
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

    /// The chain becomes A@30, X@35, Y@45, Z@55, W@70. The blocks it leaves are gone.
    fn switch_chain(&self) {
        self.chain.switch(at(30), blocks(&[35, 45, 55, 70]));
    }

    /// The new branch goes to 65 and back to 70, `times` times.
    fn switch_at_55(&self, times: usize) {
        for _ in 0..times {
            self.chain.switch(at(55), blocks(&[65]));
            self.chain.switch(at(55), blocks(&[70]));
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

/// The chain switches between the intersection and the first request: one rollback, to the fork.
#[tokio::test]
async fn a_switch_before_the_first_request_gives_one_rollback_to_the_fork() {
    for wire in BOTH {
        for more in [0, 1, MANY] {
            for (slot, back_to) in [(60, 30), (40, 30), (30, 30), (0, 0)] {
                let case = format!("{wire:?} from {slot}, {more} more");
                let mut client = Client::of(wire);
                client.intersects_at(slot).await;
                client.switch_chain();
                client.switch_at_55(more);
                assert_eq!(client.next().await, ("back", back_to), "{case}");
                if back_to == 0 {
                    assert_eq!(client.next().await, ("forward", 30), "{case}");
                }
                client.gets_the_new_branch(&case).await;
            }
        }
    }
}

/// A switch that is older than the client's intersection is not news to it.
#[tokio::test]
async fn an_older_switch_does_not_move_a_client_that_is_on_the_new_chain() {
    for wire in BOTH {
        let mut client = Client::of(wire);
        client.switch_chain();
        client.intersects_at(45).await;
        assert_eq!(client.next().await, ("back", 45), "{wire:?}");
        assert_eq!(client.next().await, ("forward", 55), "{wire:?}");
    }
}

/// The chain switches while the client waits at the old tip, once or often. It knows nothing of
/// the new branch, so only the common ancestor will do.
#[tokio::test]
async fn a_waiting_client_goes_back_to_a_block_it_has() {
    for wire in BOTH {
        for more in [0, 1, MANY] {
            let case = format!("{wire:?}, {more} more");
            let mut client = Client::of(wire);
            client.intersects_at(60).await;
            assert_eq!(client.next().await, ("back", 60), "{case}");
            assert_eq!(client.next().await, ("await", 0), "{case}");
            // No await point: the server runs only when all of it has happened.
            client.switch_chain();
            client.switch_at_55(more);
            assert_eq!(client.awaited().await, ("back", 30), "{case}");
            client.gets_the_new_branch(&case).await;
        }
    }
}

/// The chain is cut below the waiting client and goes on only later: it is told of the cut at
/// once, waits again, and gets the new blocks.
#[tokio::test]
async fn a_cut_is_told_before_the_new_blocks_come() {
    for wire in BOTH {
        let mut client = Client::of(wire);
        client.intersects_at(60).await;
        assert_eq!(client.next().await, ("back", 60), "{wire:?}");
        assert_eq!(client.next().await, ("await", 0), "{wire:?}");
        client.chain.switch(at(40), Vec::new());
        assert_eq!(client.awaited().await, ("back", 40), "{wire:?}");
        assert_eq!(client.next().await, ("await", 0), "{wire:?}");
        client.chain.switch(at(40), blocks(&[45, 55]));
        assert_eq!(client.awaited().await, ("forward", 45), "{wire:?}");
        assert_eq!(client.next().await, ("forward", 55), "{wire:?}");
        assert_eq!(client.next().await, ("await", 0), "{wire:?}");
    }
}

/// Two switches between two requests: the second leaves the new branch, which the client never
/// saw, below or above the first fork.
#[tokio::test]
async fn a_second_switch_does_not_hide_the_first() {
    for wire in BOTH {
        for (second, then) in [(45, 30), (30, 30), (0, 0)] {
            let case = format!("{wire:?}, second at {second}");
            let mut client = Client::of(wire);
            client.intersects_at(50).await;
            assert_eq!(client.next().await, ("back", 50), "{case}");
            assert_eq!(client.next().await, ("forward", 60), "{case}");
            client.switch_chain();
            client.chain.switch(at(second), blocks(&[80]));
            assert_eq!(client.next().await, ("back", then), "{case}");
            for slot in [35, 45, 80] {
                if slot == 80 || slot <= second {
                    assert_eq!(client.next().await, ("forward", slot), "{case}");
                }
            }
            assert_eq!(client.next().await, ("await", 0), "{case}");
        }
    }
}

/// The chain switches while the client asks nothing, and the server has seen it or not.
#[tokio::test]
async fn an_idle_client_is_moved_when_the_chain_switches() {
    for wire in BOTH {
        for (slot, back_to) in [(60, 30), (40, 30), (30, 30)] {
            for served_first in [false, true] {
                for more in [0, 1, MANY] {
                    let case = format!("{wire:?} at {slot}, served {served_first}, {more} more");
                    let mut client = Client::of(wire);
                    client.intersects_at(slot).await;
                    if served_first {
                        assert_eq!(client.next().await, ("back", slot), "{case}");
                    }
                    client.switch_chain();
                    client.let_the_server_run().await;
                    client.switch_at_55(more);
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

/// A branch that leaves the chain at genesis is rolled back to genesis.
#[tokio::test]
async fn genesis_is_the_answer_when_it_is_the_intersection() {
    for wire in BOTH {
        let mut client = Client::of(wire);
        client.intersects_at(60).await;
        client.chain.switch(Point::Origin, blocks(&[25]));
        assert_eq!(client.next().await, ("back", 0), "{wire:?}");
        assert_eq!(client.next().await, ("forward", 25), "{wire:?}");
    }
}
