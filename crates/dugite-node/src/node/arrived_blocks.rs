//! The blocks of a BlockFetch batch, from their `MsgBlock` to the run loop.
//!
//! Haskell's client gives each block to the ChainDB before it reads the next message
//! (`addFetchedBlock`, ouroboros-network 2.1.1.0 `BlockFetch/Client.hs` L239-293), so
//! what a peer has delivered counts, however its range ends. Here the client's callback
//! cannot wait for the run loop. It puts the block into this queue, and the worker
//! hands it on while it receives the next ones.
//!
//! The queue holds the blocks of one range at most: the worker reads the answer to the
//! next request once the queue is empty.

use super::connection_lifecycle::FetchedBlock;
use super::forge_task::ToApply;
use std::future::Future;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Why the worker does not go on.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Interrupted {
    /// It was told to stop.
    Stopped,
    RunLoopEnded,
}

/// The worker's end of the queue. Dropped with blocks in it, because the worker was
/// told to stop, it still hands on those that the run loop has room for.
pub(super) struct ArrivedBlocks {
    waiting: mpsc::UnboundedReceiver<FetchedBlock>,
    next: Option<FetchedBlock>,
    to_node: mpsc::Sender<ToApply>,
}

impl ArrivedBlocks {
    pub(super) fn new(
        to_node: mpsc::Sender<ToApply>,
    ) -> (mpsc::UnboundedSender<FetchedBlock>, Self) {
        let (arrived, waiting) = mpsc::unbounded_channel();
        let next = None;
        let queue = Self {
            waiting,
            next,
            to_node,
        };
        (arrived, queue)
    }

    /// Hand on the oldest block, once there is one and the run loop has room for it.
    /// No block is lost if this is given up.
    async fn hand_on_one(&mut self) -> Result<(), Interrupted> {
        if self.next.is_none() {
            self.next = self.waiting.recv().await;
        }
        if self.next.is_none() {
            // The callback is gone, and with it the source of blocks.
            return std::future::pending().await;
        }
        let room = self.to_node.reserve().await;
        let room = room.map_err(|_| Interrupted::RunLoopEnded)?;
        if let Some(block) = self.next.take() {
            room.send(ToApply::Fetched(block));
        }
        Ok(())
    }

    /// Hand on all blocks that have arrived, however long the run loop has no room.
    /// Those before a failure of the peer too: they are good, and Haskell has added them.
    pub(super) async fn hand_on_all(
        &mut self,
        stop: &CancellationToken,
    ) -> Result<(), Interrupted> {
        while self.has_one() {
            tokio::select! {
                biased;
                () = stop.cancelled() => return Err(Interrupted::Stopped),
                handed_on = self.hand_on_one() => handed_on?,
            }
        }
        Ok(())
    }

    /// Do `work`, and hand on the blocks that arrive meanwhile. `look` is called after
    /// each of them and at least at each `interval`, until it returns false.
    pub(super) async fn hand_on_while<T>(
        &mut self,
        stop: &CancellationToken,
        interval: Duration,
        mut look: impl FnMut() -> bool,
        work: impl Future<Output = T>,
    ) -> Result<T, Interrupted> {
        tokio::pin!(work);
        let mut looking = true;
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => return Err(Interrupted::Stopped),
                // Before the work: messages can come without a pause, and would keep
                // these blocks waiting.
                handed_on = self.hand_on_one() => handed_on?,
                done = &mut work => return Ok(done),
                () = tokio::time::sleep(interval), if looking => {}
            }
            looking = looking && look();
        }
    }

    fn has_one(&mut self) -> bool {
        if self.next.is_none() {
            self.next = self.waiting.try_recv().ok();
        }
        self.next.is_some()
    }
}

impl Drop for ArrivedBlocks {
    fn drop(&mut self) {
        while self.has_one() {
            let Ok(room) = self.to_node.try_reserve() else {
                return;
            };
            if let Some(block) = self.next.take() {
                room.send(ToApply::Fetched(block));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::fetch_test_net::{chain, US};
    use crate::node::peer_connection::ConnectionNumber;
    use futures::FutureExt;

    fn blocks(count: u64) -> Vec<FetchedBlock> {
        let decode = crate::node::connection_lifecycle::decode_fetched_block;
        let fetched = |cbor: &[u8]| FetchedBlock {
            peer: ([192, 0, 2, 17], 3001).into(),
            connection: ConnectionNumber::NONE,
            block: decode(cbor, 21_600).unwrap(),
            tip_slot: 0,
            tip_hash: [0; 32],
            tip_block_number: 0,
            on_its_way: Default::default(),
        };
        chain(None, count, US)
            .iter()
            .map(|b| fetched(&b.cbor))
            .collect()
    }

    fn slots(node: &mut mpsc::Receiver<ToApply>) -> Vec<u64> {
        std::iter::from_fn(|| node.try_recv().ok())
            .map(|fetched| fetched.fetched().block.slot().0)
            .collect()
    }

    #[tokio::test]
    async fn the_blocks_keep_their_order_and_wait_for_room() {
        let (to_node, mut node) = mpsc::channel(2);
        let (arrived, mut queue) = ArrivedBlocks::new(to_node);
        let stop = CancellationToken::new();
        assert!(queue.hand_on_one().now_or_never().is_none(), "none came");
        for block in blocks(5) {
            arrived.send(block).unwrap();
        }
        // Given up twice while the run loop has no room.
        for _ in 0..2 {
            assert!(queue.hand_on_all(&stop).now_or_never().is_none(), "no room");
        }
        assert_eq!(slots(&mut node), [20, 40]);
        assert!(queue.hand_on_all(&stop).now_or_never().is_none(), "no room");
        assert_eq!(slots(&mut node), [60, 80]);
        assert_eq!(queue.hand_on_all(&stop).await, Ok(()));
        assert_eq!(slots(&mut node), [100]);
    }

    /// A worker that is told to stop does not wait. What the run loop has no room for is
    /// done with then, so that another peer is asked for it.
    #[tokio::test]
    async fn a_worker_that_stops_hands_on_what_there_is_room_for() {
        let (to_node, mut node) = mpsc::channel(2);
        let (arrived, mut queue) = ArrivedBlocks::new(to_node);
        let on_the_way = crate::node::fetched_hashes::OnTheWay::default();
        for (n, block) in (0..).zip(blocks(4)) {
            on_the_way.insert([n; 32], block.on_its_way.follow());
            arrived.send(block).unwrap();
        }
        assert_eq!(queue.hand_on_one().await, Ok(()));
        drop(queue);
        assert_eq!(on_the_way.hashes(), [[0; 32], [1; 32]].into());
        assert_eq!(slots(&mut node), [20, 40]);
    }

    #[tokio::test]
    async fn the_worker_learns_that_the_run_loop_has_ended() {
        let (to_node, node) = mpsc::channel(2);
        let (arrived, mut queue) = ArrivedBlocks::new(to_node);
        arrived.send(blocks(1).remove(0)).unwrap();
        drop(node);
        let stop = CancellationToken::new();
        let ended = Err(Interrupted::RunLoopEnded);
        assert_eq!(queue.hand_on_all(&stop).await, ended);
    }

    /// Whatever the worker waits for, the blocks go on, and it stops when it is told to,
    /// also when there is no room for them.
    #[tokio::test(start_paused = true)]
    async fn the_blocks_go_on_while_the_worker_waits() {
        const TICK: Duration = Duration::from_millis(40);
        let (to_node, mut node) = mpsc::channel(2);
        let (arrived, mut queue) = ArrivedBlocks::new(to_node);
        let stop = CancellationToken::new();
        for block in blocks(3) {
            arrived.send(block).unwrap();
        }
        let mut looks = 0;
        let look = || {
            looks += 1;
            looks < 5
        };
        let work = tokio::time::sleep(TICK * 100);
        assert_eq!(queue.hand_on_while(&stop, TICK, look, work).await, Ok(()));
        assert_eq!(
            looks, 5,
            "twice for a block, then three times for the interval"
        );
        assert_eq!(slots(&mut node), [20, 40]);

        let never = std::future::pending::<()>();
        let waits = queue.hand_on_while(&stop, TICK, || true, never);
        let stops = async {
            tokio::time::sleep(TICK * 5).await;
            assert_eq!(slots(&mut node), [60]);
            stop.cancel();
        };
        let (waited, ()) = tokio::join!(waits, stops);
        assert_eq!(waited, Err(Interrupted::Stopped));
        for block in blocks(3) {
            arrived.send(block).unwrap();
        }
        assert_eq!(queue.hand_on_all(&stop).await, Err(Interrupted::Stopped));
    }
}
