//! Shared ChainSync / LocalChainSync serve-loop core (issue #881).
//!
//! N2N `ChainSyncServer` (`chainsync::server`) and N2C `LocalChainSyncServer`
//! (`local_chainsync::server`) are the same server and differ in how the `MsgRollForward`
//! payload is encoded:
//!
//! - N2N sends the block *header*, HFC-wrapped: `extract_header_for_chainsync`.
//! - N2C sends the *full block*, `Serialised`-wrapped: `wrap_serialised`.
//!
//! What the client gets next is not decided here. The provider's [`ChainFollower`] stands on the
//! chain and is moved with it, and the server passes its instructions on
//! (`chainSyncServerForFollower`, ouroboros-consensus 12.0.1 `MiniProtocol/ChainSync/Server.hs`).

use std::time::Duration;

use tokio::sync::watch;

use crate::codec::Point;
use crate::error::ProtocolError;
use crate::mux::channel::MuxChannel;
use crate::protocol::{recv_within, SMALL_BYTE_LIMIT};
use crate::{
    BlockLookupError, BlockProvider, ChainFollower, ChainUpdate, Intersection, ServedBlock, TipInfo,
};

use super::server::{CHAINSYNC_MUST_REPLY_TIMEOUT_MAX, CHAINSYNC_MUST_REPLY_TIMEOUT_MIN};
use super::{decode_message, encode_message, ChainSyncMessage};

/// Encodes a block's raw storage CBOR into the wire-ready `MsgRollForward`
/// payload.  A plain `fn` pointer (not a boxed closure) — the encoder is
/// always a stateless free function, so this keeps the hot per-block serve
/// path allocation- and vtable-free.
pub(crate) type PayloadEncoder = fn(&[u8]) -> Result<Vec<u8>, ProtocolError>;

/// Shared ChainSync/LocalChainSync serve-loop core. Per protocol there is only the
/// `payload_encoder`, the time limit, whether it serves clients, and the `protocol` label.
pub(crate) struct ServeCore {
    /// Per-connection `StMustReply` timeout, drawn once at construction
    /// uniformly from `[CHAINSYNC_MUST_REPLY_TIMEOUT_MIN, CHAINSYNC_MUST_REPLY_TIMEOUT_MAX]`.
    /// Mirrors Haskell's per-connection timeout draw (#701).
    must_reply_timeout: Duration,
    /// How long the client has to send its next request (`StIdle`). `None` on
    /// N2C, whose protocols have no time limits, and no byte limits either:
    /// with a time limit the request is also at most [`SMALL_BYTE_LIMIT`] long.
    pub(crate) idle_time_limit: Option<Duration>,
    /// Encodes the `MsgRollForward` payload from raw block CBOR.
    payload_encoder: PayloadEncoder,
    /// Whether it serves the blocks as [`BlockProvider::for_clients`] has them.
    pub(crate) serves_clients: bool,
    /// Mini-protocol name used in tracing spans and `ProtocolError` variants
    /// (`"ChainSync"` or `"LocalChainSync"`).
    protocol: &'static str,
}

/// Wait until the chain has changed since `changes` was last looked at. If the chain is gone the
/// node is stopping, and nothing comes any more.
async fn chain_changed(changes: &mut watch::Receiver<()>) {
    if changes.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

impl ServeCore {
    /// Create a new core with a freshly-drawn random `StMustReply` timeout.
    pub(crate) fn new(payload_encoder: PayloadEncoder, protocol: &'static str) -> Self {
        Self::new_with_timeout(Self::draw_must_reply_timeout(), payload_encoder, protocol)
    }

    /// Test/explicit-timeout constructor.
    pub(crate) fn new_with_timeout(
        must_reply_timeout: Duration,
        payload_encoder: PayloadEncoder,
        protocol: &'static str,
    ) -> Self {
        Self {
            must_reply_timeout,
            idle_time_limit: None,
            payload_encoder,
            serves_clients: false,
            protocol,
        }
    }

    /// Draw a fresh `StMustReply` timeout uniformly in
    /// `[CHAINSYNC_MUST_REPLY_TIMEOUT_MIN, CHAINSYNC_MUST_REPLY_TIMEOUT_MAX]`.
    fn draw_must_reply_timeout() -> Duration {
        use rand::Rng;
        let span = CHAINSYNC_MUST_REPLY_TIMEOUT_MAX - CHAINSYNC_MUST_REPLY_TIMEOUT_MIN;
        let span_ms = span.as_millis() as u64;
        let mut rng = rand::rng();
        let offset_ms = rng.random_range(0..=span_ms);
        CHAINSYNC_MUST_REPLY_TIMEOUT_MIN + Duration::from_millis(offset_ms)
    }

    /// Configured `StMustReply` timeout (exposed for diagnostics / tests).
    pub(crate) fn must_reply_timeout(&self) -> Duration {
        self.must_reply_timeout
    }

    /// Run the ChainSync/LocalChainSync server loop with a new follower of the provider's chain:
    /// answer `MsgFindIntersect` and `MsgRequestNext` until the client sends `MsgDone`.
    pub(crate) async fn run<B: BlockProvider>(
        &mut self,
        channel: &mut MuxChannel,
        block_provider: &B,
    ) -> Result<(), ProtocolError> {
        let protocol = self.protocol;
        // It has no use before the client asks, and stands at the origin until then.
        let mut following = None;
        let follow = || {
            let follower = block_provider.new_follower();
            let changes = follower.changes();
            (follower, changes)
        };
        tracing::debug!(protocol, "chainsync server: started");
        loop {
            let received = match self.idle_time_limit {
                Some(limit) => {
                    recv_within(channel, protocol, "StIdle", SMALL_BYTE_LIMIT, limit).await
                }
                None => channel.recv().await.map_err(ProtocolError::from),
            };
            let msg_bytes = received.inspect_err(|e| {
                tracing::debug!(protocol, error = %e, "chainsync server: no further message");
            })?;
            let msg = decode_message(&msg_bytes)
                .map_err(|reason| ProtocolError::CborDecode { protocol, reason })?;

            match msg {
                ChainSyncMessage::MsgFindIntersect(points) => {
                    let (follower, _) = following.get_or_insert_with(follow);
                    let found = self.find_intersection(&mut **follower, points)?;
                    let tip = block_provider.get_tip();
                    let (tip_slot, tip_hash) = (tip.slot, tip.hash);
                    let tip_block_number = tip.block_number;
                    let reply = match found {
                        Some(point) => ChainSyncMessage::MsgIntersectFound {
                            point,
                            tip_slot,
                            tip_hash,
                            tip_block_number,
                        },
                        None => ChainSyncMessage::MsgIntersectNotFound {
                            tip_slot,
                            tip_hash,
                            tip_block_number,
                        },
                    };
                    self.send(channel, reply).await?;
                }
                ChainSyncMessage::MsgRequestNext => {
                    let (follower, changes) = following.get_or_insert_with(follow);
                    self.next(channel, block_provider, &mut **follower, changes)
                        .await?;
                }
                ChainSyncMessage::MsgDone => {
                    tracing::debug!(protocol, "chainsync server: client sent MsgDone");
                    return Ok(());
                }
                other => {
                    return Err(ProtocolError::AgencyViolation {
                        protocol,
                        state: "StIdle".to_string(),
                        received_tag: format!("{other:?}")
                            .as_bytes()
                            .first()
                            .copied()
                            .unwrap_or(0),
                    });
                }
            }
        }
    }

    /// The first of the client's points that is on the chain, to which the follower is set. If
    /// there is none the follower stays where it is.
    fn find_intersection(
        &self,
        follower: &mut dyn ChainFollower,
        points: Vec<Point>,
    ) -> Result<Option<Point>, ProtocolError> {
        for point in points {
            let found = follower
                .follow_from(&point)
                .map_err(|e| self.unreadable("an intersection point", e))?;
            match found {
                Intersection::Found => return Ok(Some(point)),
                Intersection::NotOnChain => {}
                Intersection::InAnotherSlot(actual_slot) => crate::log_for_peer!(
                    WARN,
                    stranger = true,
                    protocol = self.protocol,
                    ?point,
                    actual_slot,
                    "chainsync server: MsgFindIntersect point claimed a slot that does not \
                     match the on-chain block's actual slot; rejecting"
                ),
            }
        }
        Ok(None)
    }

    /// Answer `MsgRequestNext` with the follower's next instruction. At the end of the chain that
    /// is `MsgAwaitReply`, once, and the instruction when there is one: the client is in
    /// `StMustReply` then and asks for nothing more, so this must not return before (#869).
    async fn next<B: BlockProvider>(
        &self,
        channel: &mut MuxChannel,
        block_provider: &B,
        follower: &mut dyn ChainFollower,
        changes: &mut watch::Receiver<()>,
    ) -> Result<(), ProtocolError> {
        let protocol = self.protocol;
        let mut awaits = false;
        loop {
            // Before the chain is looked at: a change after that wakes the wait below.
            changes.borrow_and_update();
            let started = std::time::Instant::now();
            let instruction = follower.instruction();
            let elapsed = started.elapsed();
            if elapsed.as_millis() > 50 {
                crate::log_for_peer!(
                    WARN,
                    stranger = true,
                    protocol,
                    elapsed_ms = elapsed.as_millis() as u64,
                    "chainsync server: block_provider lookup slow"
                );
            }
            match instruction.map_err(|e| self.unreadable("the next block", e))? {
                Some((ChainUpdate::RollBack(point), tip)) => {
                    tracing::debug!(protocol, to = ?point, "chainsync server: MsgRollBackward");
                    return self
                        .send(
                            channel,
                            ChainSyncMessage::MsgRollBackward {
                                point,
                                tip_slot: tip.slot,
                                tip_hash: tip.hash,
                                tip_block_number: tip.block_number,
                            },
                        )
                        .await;
                }
                Some((ChainUpdate::AddBlock(block), tip)) => {
                    return self.roll_forward(channel, block_provider, block, tip).await;
                }
                None => {}
            }
            if !awaits {
                self.send(channel, ChainSyncMessage::MsgAwaitReply).await?;
                awaits = true;
            }
            tokio::select! {
                () = chain_changed(changes) => {}
                () = tokio::time::sleep(self.must_reply_timeout) => {
                    crate::log_for_peer!(
                        WARN,
                        stranger = true,
                        protocol,
                        timeout_seconds = self.must_reply_timeout.as_secs(),
                        "chainsync server: no new block for a long time; looking again"
                    );
                }
            }
        }
    }

    async fn roll_forward<B: BlockProvider>(
        &self,
        channel: &mut MuxChannel,
        block_provider: &B,
        (slot, _, block): ServedBlock,
        tip: TipInfo,
    ) -> Result<(), ProtocolError> {
        let protocol = self.protocol;
        let block = match self.serves_clients {
            true => block_provider
                .for_clients(block)
                .map_err(|e| self.unreadable("the next block", e))?,
            false => block,
        };
        let header = (self.payload_encoder)(&block).inspect_err(|error| {
            tracing::warn!(protocol, slot, %error, "chainsync server: payload encoding failed");
        })?;
        tracing::debug!(protocol, slot, "chainsync server: MsgRollForward");
        let started = std::time::Instant::now();
        let sent = self
            .send(
                channel,
                ChainSyncMessage::MsgRollForward {
                    header,
                    tip_slot: tip.slot,
                    tip_hash: tip.hash,
                    tip_block_number: tip.block_number,
                },
            )
            .await;
        let elapsed = started.elapsed();
        if elapsed.as_millis() > 100 {
            crate::log_for_peer!(
                WARN,
                stranger = true,
                protocol,
                slot,
                send_elapsed_ms = elapsed.as_millis() as u64,
                ok = sent.is_ok(),
                "chainsync server: MsgRollForward send slow"
            );
        }
        sent
    }

    async fn send(
        &self,
        channel: &mut MuxChannel,
        message: ChainSyncMessage,
    ) -> Result<(), ProtocolError> {
        let sent = channel.send(encode_message(&message)).await;
        sent.map_err(ProtocolError::from)
    }

    /// The local chain cannot be read where the follower needs it. That ends the session, as the
    /// exceptions of cardano-node's followers do: any answer would be a wrong one.
    fn unreadable(&self, what: &str, source: BlockLookupError) -> ProtocolError {
        tracing::error!(
            protocol = self.protocol,
            error = %source,
            "chainsync server: cannot read {what} of the local chain; ending the session"
        );
        ProtocolError::LocalBlockUnreadable {
            protocol: self.protocol,
            source,
        }
    }
}

/// The chain that the tests of both servers serve.
#[cfg(test)]
pub(crate) mod test_support {
    use crate::codec::Point;
    use crate::mux::Direction;
    use crate::protocol::chainsync::{decode_message, encode_message, ChainSyncMessage};
    use crate::{
        BlockLookupError, BlockProvider, ChainFollower, ChainUpdate, Intersection, ServedBlock,
        TipInfo,
    };
    use bytes::Bytes;
    use std::sync::{Arc, Mutex};
    use tokio::sync::{mpsc, watch};

    /// The first reply after an intersection is a rollback to it.
    pub(crate) async fn expect_rollback(
        to_server: &mpsc::Sender<Bytes>,
        from_server: &mut mpsc::Receiver<(u16, Direction, Bytes)>,
        to: Point,
    ) {
        let request = encode_message(&ChainSyncMessage::MsgRequestNext);
        to_server.send(Bytes::from(request)).await.unwrap();
        let (_, _, reply) = from_server.recv().await.unwrap();
        match decode_message(&reply).unwrap() {
            ChainSyncMessage::MsgRollBackward { point, .. } => assert_eq!(point, to),
            other => panic!("expected MsgRollBackward to {to:?}, got {other:?}"),
        }
    }

    #[derive(Debug, Clone, PartialEq)]
    enum State {
        RollForwardFrom(Point),
        RollBackTo(Point),
    }

    struct Chain {
        blocks: Vec<ServedBlock>,
        /// Where each follower stands, `None` when it is gone.
        followers: Vec<Option<State>>,
        /// From now on nothing can be read.
        unreadable: bool,
    }

    /// A chain without other branches, and its followers. They do what `Follower.hs` says; that
    /// the real ones do is tested where they are, in dugite-storage.
    #[derive(Clone)]
    pub(crate) struct TestChain {
        chain: Arc<Mutex<Chain>>,
        changed: watch::Sender<()>,
    }

    fn point_of(block: &ServedBlock) -> Point {
        Point::Specific(block.0, block.1)
    }

    impl Chain {
        fn tip(&self) -> TipInfo {
            let last = self.blocks.last();
            TipInfo {
                slot: last.map_or(0, |b| b.0),
                hash: last.map_or([0; 32], |b| b.1),
                block_number: self.blocks.len() as u64,
            }
        }

        fn readable(&self) -> Result<(), BlockLookupError> {
            match self.unreadable {
                true => Err(BlockLookupError("damaged".into())),
                false => Ok(()),
            }
        }

        /// How many blocks the chain has up to `point`, `None` if it is not on the chain.
        fn up_to(&self, point: &Point) -> Option<usize> {
            if *point == Point::Origin {
                return Some(0);
            }
            let at = self.blocks.iter().position(|b| point_of(b) == *point);
            at.map(|i| i + 1)
        }
    }

    impl TestChain {
        pub(crate) fn new(blocks: Vec<ServedBlock>) -> Self {
            TestChain {
                chain: Arc::new(Mutex::new(Chain {
                    blocks,
                    followers: Vec::new(),
                    unreadable: false,
                })),
                changed: watch::Sender::new(()),
            }
        }

        /// The chain keeps its blocks up to `kept` and goes on with `blocks`.
        pub(crate) fn switch(&self, kept: Point, blocks: Vec<ServedBlock>) {
            {
                let mut chain = self.chain.lock().unwrap();
                let keep = chain.up_to(&kept).expect("on the chain");
                let dropped: Vec<Point> =
                    chain.blocks.drain(keep..).map(|b| point_of(&b)).collect();
                chain.blocks.extend(blocks);
                for state in chain.followers.iter_mut().flatten() {
                    let (State::RollForwardFrom(at) | State::RollBackTo(at)) = &*state;
                    if dropped.contains(at) {
                        *state = State::RollBackTo(kept.clone());
                    }
                }
            }
            self.wake();
        }

        pub(crate) fn push(&self, block: ServedBlock) {
            self.push_unnoticed(block);
            self.wake();
        }

        /// A block that nobody is woken for.
        pub(crate) fn push_unnoticed(&self, block: ServedBlock) {
            self.chain.lock().unwrap().blocks.push(block);
        }

        /// Wake the followers, whether or not there is anything new.
        pub(crate) fn wake(&self) {
            self.changed.send_replace(());
        }

        pub(crate) fn damage(&self) {
            self.chain.lock().unwrap().unreadable = true;
        }

        pub(crate) fn followers(&self) -> usize {
            self.chain
                .lock()
                .unwrap()
                .followers
                .iter()
                .flatten()
                .count()
        }
    }

    struct TestFollower {
        id: usize,
        of: TestChain,
    }

    impl ChainFollower for TestFollower {
        fn instruction(&mut self) -> Result<Option<(ChainUpdate, TipInfo)>, BlockLookupError> {
            let mut chain = self.of.chain.lock().unwrap();
            chain.readable()?;
            let (state, update) = match chain.followers[self.id].clone().unwrap() {
                State::RollBackTo(to) => (
                    State::RollForwardFrom(to.clone()),
                    ChainUpdate::RollBack(to),
                ),
                State::RollForwardFrom(at) => {
                    let next = chain.up_to(&at).expect("a follower is on the chain");
                    let Some(block) = chain.blocks.get(next).cloned() else {
                        return Ok(None);
                    };
                    let at = State::RollForwardFrom(point_of(&block));
                    (at, ChainUpdate::AddBlock(block))
                }
            };
            chain.followers[self.id] = Some(state);
            Ok(Some((update, chain.tip())))
        }

        fn follow_from(&mut self, point: &Point) -> Result<Intersection, BlockLookupError> {
            let mut chain = self.of.chain.lock().unwrap();
            chain.readable()?;
            if chain.up_to(point).is_some() {
                chain.followers[self.id] = Some(State::RollBackTo(point.clone()));
                return Ok(Intersection::Found);
            }
            let same = |b: &&ServedBlock| matches!(point, Point::Specific(_, h) if *h == b.1);
            let block = chain.blocks.iter().find(same);
            Ok(block.map_or(Intersection::NotOnChain, |b| {
                Intersection::InAnotherSlot(b.0)
            }))
        }

        fn changes(&self) -> watch::Receiver<()> {
            self.of.changed.subscribe()
        }
    }

    impl Drop for TestFollower {
        fn drop(&mut self) {
            self.of.chain.lock().unwrap().followers[self.id] = None;
        }
    }

    impl BlockProvider for TestChain {
        fn new_follower(&self) -> Box<dyn ChainFollower> {
            let mut chain = self.chain.lock().unwrap();
            chain.followers.push(Some(State::RollBackTo(Point::Origin)));
            Box::new(TestFollower {
                id: chain.followers.len() - 1,
                of: self.clone(),
            })
        }

        fn get_block(&self, hash: &[u8; 32]) -> Option<Vec<u8>> {
            let chain = self.chain.lock().unwrap();
            let block = chain.blocks.iter().find(|b| b.1 == *hash);
            block.map(|b| b.2.clone())
        }

        fn has_block(&self, hash: &[u8; 32]) -> bool {
            self.get_block(hash).is_some()
        }

        fn get_tip(&self) -> TipInfo {
            self.chain.lock().unwrap().tip()
        }

        fn canonical_point_slot(&self, hash: &[u8; 32]) -> Result<Option<u64>, BlockLookupError> {
            let chain = self.chain.lock().unwrap();
            chain.readable()?;
            Ok(chain.blocks.iter().find(|b| b.1 == *hash).map(|b| b.0))
        }

        fn get_next_block_after_slot(
            &self,
            slot: u64,
        ) -> Result<Option<ServedBlock>, BlockLookupError> {
            let chain = self.chain.lock().unwrap();
            chain.readable()?;
            Ok(chain.blocks.iter().find(|b| b.0 > slot).cloned())
        }

        /// Not asked for here.
        fn range(
            &self,
            _: &Point,
            _: &Point,
        ) -> Result<Option<Box<dyn crate::BlockRange>>, BlockLookupError> {
            Ok(None)
        }
    }
}
