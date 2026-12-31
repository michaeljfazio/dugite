//! LocalChainSync server — serves full blocks to N2C clients.
//!
//! Uses the same ChainSync message wire format (tags 0-7) but wraps block data
//! in `Serialised` encoding: `tag(24)(bytes(block_cbor))` (CBOR-in-CBOR).
//! This matches the Haskell `SerialiseNodeToClient` encoding for `Serialised blk`.
//!
//! Delegates all protocol logic to the shared `ServeCore` (issue #881) —
//! see `crate::protocol::chainsync::serve_core` for the state machine.  This
//! server differs from N2N `ChainSyncServer` in exactly one respect: the
//! `MsgRollForward` payload is the full `Serialised`-wrapped block
//! ([`wrap_serialised`]) rather than an HFC-wrapped header.

use std::time::Duration;

use minicbor::Encoder;

use crate::error::ProtocolError;
use crate::mux::channel::MuxChannel;
use crate::protocol::chainsync::serve_core::ServeCore;
use crate::BlockProvider;

#[cfg(test)]
use crate::codec::Point;

/// Wrap raw block CBOR in `Serialised` encoding: `tag(24)(bytes(block_cbor))`.
///
/// N2C LocalChainSync sends blocks as `Serialised (HardForkBlock xs)` which
/// uses CBOR-in-CBOR wrapping. The inner bytes are the full multi-era block
/// CBOR (including era tag) as stored in ChainDB.
fn wrap_serialised(block_cbor: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(block_cbor.len() + 10);
    let mut enc = Encoder::new(&mut buf);
    enc.tag(minicbor::data::Tag::new(24)).expect("infallible");
    enc.bytes(block_cbor).expect("infallible");
    buf
}

/// Encode the `MsgRollForward` payload for N2C LocalChainSync: wrap the full
/// block CBOR in `Serialised` encoding.  Infallible — no parsing required —
/// matching the `PayloadEncoder` signature used by the shared serve core.
fn n2c_payload_encoder(block_cbor: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    Ok(wrap_serialised(block_cbor))
}

/// LocalChainSync server that serves full blocks to N2C clients.
///
/// A thin wrapper around the shared `ServeCore` (issue #881) — all protocol
/// logic lives in the shared core.
/// This type only supplies the N2C-specific payload encoder
/// ([`n2c_payload_encoder`]: full `Serialised`-wrapped block, not just the
/// header) and the `"LocalChainSync"` protocol label.
pub struct LocalChainSyncServer {
    core: ServeCore,
}

impl LocalChainSyncServer {
    /// Create a new server.
    ///
    /// Draws a per-connection `StMustReply` timeout uniformly at random in
    /// `[601 s, 911 s]`, matching N2N ChainSync and Haskell's
    /// `ouroboros-network` ChainSync codec timeout policy.
    pub fn new() -> Self {
        Self::with_core(ServeCore::new(n2c_payload_encoder, "LocalChainSync"))
    }

    /// Test/explicit-timeout constructor.  Production code should call
    /// [`Self::new`] to get the random per-connection draw; tests use this to
    /// pin the timeout to a known small value.
    #[doc(hidden)]
    pub fn new_with_timeout(must_reply_timeout: Duration) -> Self {
        Self::with_core(ServeCore::new_with_timeout(
            must_reply_timeout,
            n2c_payload_encoder,
            "LocalChainSync",
        ))
    }

    fn with_core(mut core: ServeCore) -> Self {
        core.serves_clients = true;
        Self { core }
    }

    /// Configured `StMustReply` timeout (exposed for diagnostics / tests).
    pub fn must_reply_timeout(&self) -> Duration {
        self.core.must_reply_timeout()
    }

    /// Run the LocalChainSync server loop with a new follower of `block_provider`'s chain.
    pub async fn run<B: BlockProvider>(
        &mut self,
        channel: &mut MuxChannel,
        block_provider: &B,
    ) -> Result<(), ProtocolError> {
        self.core.run(channel, block_provider).await
    }
}

impl Default for LocalChainSyncServer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::chainsync::serve_core::test_support::{expect_rollback, TestChain};
    use crate::protocol::chainsync::{
        decode_message_n2c as decode_message, encode_message, ChainSyncMessage,
    };
    use crate::{BlockLookupError, ChainFollower, ServedBlock, TipInfo};
    use bytes::Bytes;
    use minicbor::Encoder;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    // ─── Test infrastructure ─────────────────────────────────────────────────

    /// Create block CBOR as a CBOR bstr so the ChainSync codec decoder
    /// recognises the `header` field (which expects Array or Bytes CBOR type).
    ///
    /// LocalChainSync sends raw block CBOR in MsgRollForward.header. When
    /// decoded by `decode_message`, it must be a valid CBOR type (Array or
    /// Bytes). Using a bstr ensures the roundtrip works.
    fn make_block_cbor(payload: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.bytes(payload).unwrap();
        buf
    }

    /// Create a test MuxChannel with egress receiver and ingress sender.
    fn make_test_channel() -> (
        crate::mux::channel::MuxChannel,
        mpsc::Receiver<(u16, crate::mux::Direction, Bytes)>,
        mpsc::Sender<Bytes>,
    ) {
        let (egress_tx, egress_rx) = mpsc::channel(64);
        let (ingress_tx, ingress_rx) = mpsc::channel(64);
        let channel = crate::mux::channel::MuxChannel::new(
            5, // LocalChainSync protocol ID
            crate::mux::Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            1_000_000,
            Arc::new(AtomicUsize::new(0)),
        );
        (channel, egress_rx, ingress_tx)
    }

    /// Helper: spawn server, returning the join handle.
    fn spawn_server(
        mut channel: MuxChannel,
        provider: impl BlockProvider + 'static,
    ) -> tokio::task::JoinHandle<Result<(), ProtocolError>> {
        tokio::spawn(async move {
            let mut server = LocalChainSyncServer::new();
            server.run(&mut channel, &provider).await
        })
    }

    /// Helper: decode egress message, stripping the mux header tuple.
    async fn recv_msg(
        egress_rx: &mut mpsc::Receiver<(u16, crate::mux::Direction, Bytes)>,
    ) -> ChainSyncMessage {
        let (_, _, bytes) = egress_rx.recv().await.expect("egress channel closed");
        decode_message(&bytes).expect("failed to decode ChainSync message")
    }

    /// Helper: send a ChainSync message through the ingress channel.
    async fn send_msg(ingress_tx: &mpsc::Sender<Bytes>, msg: &ChainSyncMessage) {
        let encoded = encode_message(msg);
        ingress_tx
            .send(Bytes::from(encoded))
            .await
            .expect("ingress channel closed");
    }

    // ─── FindIntersect tests ─────────────────────────────────────────────────

    #[tokio::test]
    async fn find_intersect_origin() {
        // Finding intersection at Origin should always succeed.
        let (channel, mut egress_rx, ingress_tx) = make_test_channel();

        let provider = TestChain::new(vec![(100, [0xAA; 32], make_block_cbor(&[0x01, 0x02]))]);

        let handle = spawn_server(channel, provider);

        send_msg(
            &ingress_tx,
            &ChainSyncMessage::MsgFindIntersect(vec![Point::Origin]),
        )
        .await;

        let msg = recv_msg(&mut egress_rx).await;
        match msg {
            ChainSyncMessage::MsgIntersectFound {
                point,
                tip_slot,
                tip_hash,
                tip_block_number,
            } => {
                assert_eq!(point, Point::Origin);
                assert_eq!(tip_slot, 100);
                assert_eq!(tip_hash, [0xAA; 32]);
                assert_eq!(tip_block_number, 1);
            }
            other => panic!("expected MsgIntersectFound, got {other:?}"),
        }

        send_msg(&ingress_tx, &ChainSyncMessage::MsgDone).await;
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn find_intersect_specific_block() {
        // Finding intersection at a known specific block.
        let (channel, mut egress_rx, ingress_tx) = make_test_channel();

        let provider = TestChain::new(vec![
            (10, [0x01; 32], make_block_cbor(&[0xAA])),
            (20, [0x02; 32], make_block_cbor(&[0xBB])),
            (30, [0x03; 32], make_block_cbor(&[0xCC])),
        ]);

        let handle = spawn_server(channel, provider);

        // Request intersection at the second block.
        send_msg(
            &ingress_tx,
            &ChainSyncMessage::MsgFindIntersect(vec![Point::Specific(20, [0x02; 32])]),
        )
        .await;

        let msg = recv_msg(&mut egress_rx).await;
        match msg {
            ChainSyncMessage::MsgIntersectFound {
                point,
                tip_slot,
                tip_hash,
                ..
            } => {
                assert_eq!(point, Point::Specific(20, [0x02; 32]));
                assert_eq!(tip_slot, 30);
                assert_eq!(tip_hash, [0x03; 32]);
            }
            other => panic!("expected MsgIntersectFound, got {other:?}"),
        }

        send_msg(&ingress_tx, &ChainSyncMessage::MsgDone).await;
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn find_intersect_not_found() {
        // When no requested points exist, server responds with MsgIntersectNotFound.
        let (channel, mut egress_rx, ingress_tx) = make_test_channel();

        let provider = TestChain::new(vec![(10, [0x01; 32], make_block_cbor(&[0xAA]))]);

        let handle = spawn_server(channel, provider);

        // Request intersection at a nonexistent block.
        send_msg(
            &ingress_tx,
            &ChainSyncMessage::MsgFindIntersect(vec![Point::Specific(999, [0xFF; 32])]),
        )
        .await;

        let msg = recv_msg(&mut egress_rx).await;
        match msg {
            ChainSyncMessage::MsgIntersectNotFound {
                tip_slot, tip_hash, ..
            } => {
                assert_eq!(tip_slot, 10);
                assert_eq!(tip_hash, [0x01; 32]);
            }
            other => panic!("expected MsgIntersectNotFound, got {other:?}"),
        }

        send_msg(&ingress_tx, &ChainSyncMessage::MsgDone).await;
        handle.await.unwrap().unwrap();
    }

    /// Clients get the blocks as the provider has them for clients, and a block that it does not
    /// have so ends the session.
    #[tokio::test]
    async fn a_client_gets_a_block_as_it_is_for_clients() {
        struct Inlines(TestChain);
        impl BlockProvider for Inlines {
            fn new_follower(&self) -> Box<dyn ChainFollower> {
                self.0.new_follower()
            }
            fn get_block(&self, hash: &[u8; 32]) -> Option<Vec<u8>> {
                self.0.get_block(hash)
            }
            fn for_clients(&self, block: Vec<u8>) -> Result<Vec<u8>, BlockLookupError> {
                match block == make_block_cbor(&[0xBB]) {
                    true => Err(BlockLookupError("no endorser block".into())),
                    false => Ok([block, vec![0xEB]].concat()),
                }
            }
            fn has_block(&self, hash: &[u8; 32]) -> bool {
                self.0.has_block(hash)
            }
            fn canonical_point_slot(
                &self,
                hash: &[u8; 32],
            ) -> Result<Option<u64>, BlockLookupError> {
                self.0.canonical_point_slot(hash)
            }
            fn get_tip(&self) -> TipInfo {
                self.0.get_tip()
            }
            fn get_next_block_after_slot(
                &self,
                slot: u64,
            ) -> Result<Option<ServedBlock>, BlockLookupError> {
                self.0.get_next_block_after_slot(slot)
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
        let (channel, mut egress_rx, ingress_tx) = make_test_channel();
        let provider = Inlines(TestChain::new(vec![
            (10, [0x01; 32], make_block_cbor(&[0xAA])),
            (20, [0x02; 32], make_block_cbor(&[0xBB])),
        ]));
        let handle = spawn_server(channel, provider);
        for _ in 0..3 {
            send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
        }
        let first = recv_msg(&mut egress_rx).await;
        let rollback = matches!(first, ChainSyncMessage::MsgRollBackward { .. });
        assert!(rollback, "{first:?}");
        let ChainSyncMessage::MsgRollForward { header, .. } = recv_msg(&mut egress_rx).await else {
            panic!("expected MsgRollForward");
        };
        let whole = [make_block_cbor(&[0xAA]), vec![0xEB]].concat();
        assert_eq!(header, wrap_serialised(&whole));
        let end = handle.await.unwrap().unwrap_err();
        assert!(end.to_string().contains("no endorser block"), "{end}");
    }

    #[tokio::test]
    async fn find_intersect_multiple_points_returns_first_match() {
        // When multiple points are provided, the server returns the first one that
        // exists in the chain (matching Haskell findIntersect behavior — clients
        // send points in reverse order, so the first match is the best intersection).
        let (channel, mut egress_rx, ingress_tx) = make_test_channel();

        let provider = TestChain::new(vec![
            (10, [0x01; 32], make_block_cbor(&[0xAA])),
            (20, [0x02; 32], make_block_cbor(&[0xBB])),
            (30, [0x03; 32], make_block_cbor(&[0xCC])),
        ]);

        let handle = spawn_server(channel, provider);

        // Client sends points in reverse slot order (typical behavior).
        // First point (slot 30) exists, so it should be returned.
        send_msg(
            &ingress_tx,
            &ChainSyncMessage::MsgFindIntersect(vec![
                Point::Specific(30, [0x03; 32]),
                Point::Specific(10, [0x01; 32]),
                Point::Origin,
            ]),
        )
        .await;

        let msg = recv_msg(&mut egress_rx).await;
        match msg {
            ChainSyncMessage::MsgIntersectFound { point, .. } => {
                assert_eq!(
                    point,
                    Point::Specific(30, [0x03; 32]),
                    "should return the first matching point"
                );
            }
            other => panic!("expected MsgIntersectFound, got {other:?}"),
        }

        send_msg(&ingress_tx, &ChainSyncMessage::MsgDone).await;
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn find_intersect_falls_through_to_later_point() {
        // When the first point doesn't exist but a later one does, use the later one.
        let (channel, mut egress_rx, ingress_tx) = make_test_channel();

        let provider = TestChain::new(vec![
            (10, [0x01; 32], make_block_cbor(&[0xAA])),
            (20, [0x02; 32], make_block_cbor(&[0xBB])),
        ]);

        let handle = spawn_server(channel, provider);

        // First point doesn't exist, second does.
        send_msg(
            &ingress_tx,
            &ChainSyncMessage::MsgFindIntersect(vec![
                Point::Specific(99, [0xFF; 32]),
                Point::Specific(10, [0x01; 32]),
            ]),
        )
        .await;

        let msg = recv_msg(&mut egress_rx).await;
        match msg {
            ChainSyncMessage::MsgIntersectFound { point, .. } => {
                assert_eq!(point, Point::Specific(10, [0x01; 32]));
            }
            other => panic!("expected MsgIntersectFound, got {other:?}"),
        }

        send_msg(&ingress_tx, &ChainSyncMessage::MsgDone).await;
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn find_intersect_empty_chain() {
        // With an empty chain, only Origin should match.
        let (channel, mut egress_rx, ingress_tx) = make_test_channel();

        let provider = TestChain::new(vec![]);

        let handle = spawn_server(channel, provider);

        // Specific point on empty chain → not found.
        send_msg(
            &ingress_tx,
            &ChainSyncMessage::MsgFindIntersect(vec![Point::Specific(10, [0x01; 32])]),
        )
        .await;

        let msg = recv_msg(&mut egress_rx).await;
        assert!(
            matches!(msg, ChainSyncMessage::MsgIntersectNotFound { .. }),
            "specific point on empty chain should not be found"
        );

        send_msg(&ingress_tx, &ChainSyncMessage::MsgDone).await;
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn find_intersect_sets_cursor_for_subsequent_request_next() {
        // After FindIntersect, RequestNext should serve the block AFTER the
        // intersection point (not the intersection block itself).
        let (channel, mut egress_rx, ingress_tx) = make_test_channel();

        let block_b_cbor = make_block_cbor(&[0xBB, 0xCC, 0xDD]);
        let provider = TestChain::new(vec![
            (10, [0x01; 32], vec![0xAA]),
            (20, [0x02; 32], block_b_cbor.clone()),
            (30, [0x03; 32], make_block_cbor(&[0xEE])),
        ]);

        let handle = spawn_server(channel, provider);

        // Set intersection at slot 10.
        send_msg(
            &ingress_tx,
            &ChainSyncMessage::MsgFindIntersect(vec![Point::Specific(10, [0x01; 32])]),
        )
        .await;
        let _ = recv_msg(&mut egress_rx).await; // MsgIntersectFound

        expect_rollback(&ingress_tx, &mut egress_rx, Point::Specific(10, [0x01; 32])).await;

        // RequestNext should serve block at slot 20 (next after cursor slot 10).
        send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
        let msg = recv_msg(&mut egress_rx).await;
        match msg {
            ChainSyncMessage::MsgRollForward { header, .. } => {
                // LocalChainSync wraps blocks in Serialised encoding: tag(24)(bytes(cbor)).
                assert_eq!(header, wrap_serialised(&block_b_cbor));
            }
            other => panic!("expected MsgRollForward, got {other:?}"),
        }

        send_msg(&ingress_tx, &ChainSyncMessage::MsgDone).await;
        handle.await.unwrap().unwrap();
    }

    // ─── RequestNext tests ───────────────────────────────────────────────────

    #[tokio::test]
    async fn request_next_serves_sequential_blocks() {
        // After intersecting at Origin, RequestNext should serve blocks in order.
        let (channel, mut egress_rx, ingress_tx) = make_test_channel();

        let provider = TestChain::new(vec![
            (10, [0x01; 32], make_block_cbor(&[0x10])),
            (20, [0x02; 32], make_block_cbor(&[0x20])),
            (30, [0x03; 32], make_block_cbor(&[0x30])),
        ]);

        let handle = spawn_server(channel, provider);

        // Intersect at Origin.
        send_msg(
            &ingress_tx,
            &ChainSyncMessage::MsgFindIntersect(vec![Point::Origin]),
        )
        .await;
        let _ = recv_msg(&mut egress_rx).await;

        expect_rollback(&ingress_tx, &mut egress_rx, Point::Origin).await;

        // Serve all 3 blocks in order.
        let expected_cbor = [
            make_block_cbor(&[0x10]),
            make_block_cbor(&[0x20]),
            make_block_cbor(&[0x30]),
        ];
        for expected in &expected_cbor {
            send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
            let msg = recv_msg(&mut egress_rx).await;
            match msg {
                ChainSyncMessage::MsgRollForward { header, .. } => {
                    assert_eq!(header, wrap_serialised(expected));
                }
                other => panic!("expected MsgRollForward, got {other:?}"),
            }
        }

        send_msg(&ingress_tx, &ChainSyncMessage::MsgDone).await;
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn request_next_sends_full_block_not_header() {
        // LocalChainSync (N2C) must send full block CBOR, not just the header.
        // This is the key difference from N2N ChainSync.
        let (channel, mut egress_rx, ingress_tx) = make_test_channel();

        let full_block = make_block_cbor(&[0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE]);
        let provider = TestChain::new(vec![(10, [0x01; 32], full_block.clone())]);

        let handle = spawn_server(channel, provider);

        send_msg(
            &ingress_tx,
            &ChainSyncMessage::MsgFindIntersect(vec![Point::Origin]),
        )
        .await;
        let _ = recv_msg(&mut egress_rx).await;

        expect_rollback(&ingress_tx, &mut egress_rx, Point::Origin).await;

        send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
        let msg = recv_msg(&mut egress_rx).await;
        match msg {
            ChainSyncMessage::MsgRollForward { header, .. } => {
                assert_eq!(
                    header,
                    wrap_serialised(&full_block),
                    "LocalChainSync must send Serialised-wrapped full block CBOR"
                );
            }
            other => panic!("expected MsgRollForward, got {other:?}"),
        }

        send_msg(&ingress_tx, &ChainSyncMessage::MsgDone).await;
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn request_next_tip_info_matches_provider() {
        // The tip info in MsgRollForward must match the provider's current tip.
        let (channel, mut egress_rx, ingress_tx) = make_test_channel();

        let provider = TestChain::new(vec![
            (10, [0x01; 32], make_block_cbor(&[0xAA])),
            (20, [0x02; 32], make_block_cbor(&[0xBB])),
        ]);

        let handle = spawn_server(channel, provider);

        send_msg(
            &ingress_tx,
            &ChainSyncMessage::MsgFindIntersect(vec![Point::Origin]),
        )
        .await;
        let _ = recv_msg(&mut egress_rx).await;

        expect_rollback(&ingress_tx, &mut egress_rx, Point::Origin).await;

        send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
        let msg = recv_msg(&mut egress_rx).await;
        match msg {
            ChainSyncMessage::MsgRollForward {
                tip_slot,
                tip_hash,
                tip_block_number,
                ..
            } => {
                assert_eq!(tip_slot, 20);
                assert_eq!(tip_hash, [0x02; 32]);
                assert_eq!(tip_block_number, 2);
            }
            other => panic!("expected MsgRollForward, got {other:?}"),
        }

        send_msg(&ingress_tx, &ChainSyncMessage::MsgDone).await;
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn request_next_at_tip_sends_await_reply() {
        // When there are no more blocks to serve, the server sends MsgAwaitReply,
        // then waits for the chain to change.
        let (channel, mut egress_rx, ingress_tx) = make_test_channel();

        let provider = TestChain::new(vec![(10, [0x01; 32], make_block_cbor(&[0xAA]))]);

        let chain = provider.clone();
        let handle = spawn_server(channel, provider);

        send_msg(
            &ingress_tx,
            &ChainSyncMessage::MsgFindIntersect(vec![Point::Origin]),
        )
        .await;
        let _ = recv_msg(&mut egress_rx).await;

        expect_rollback(&ingress_tx, &mut egress_rx, Point::Origin).await;

        // Serve the only block.
        send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
        let _ = recv_msg(&mut egress_rx).await; // MsgRollForward

        // Next request — at tip, should get MsgAwaitReply.
        send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
        let msg = recv_msg(&mut egress_rx).await;
        assert!(
            matches!(msg, ChainSyncMessage::MsgAwaitReply),
            "expected MsgAwaitReply at tip, got {msg:?}"
        );

        // A SPURIOUS wake: nothing new is on the chain. The client is in StMustReply and will
        // not ask again, so the server must neither answer nor return (#869).
        chain.wake();

        assert!(
            tokio::time::timeout(Duration::from_millis(200), egress_rx.recv())
                .await
                .is_err(),
            "server must not send anything on a spurious wake with nothing new to serve"
        );

        handle.abort();
    }

    #[tokio::test]
    async fn request_next_serves_a_block_that_comes_while_it_waits() {
        // When waiting at the tip and the chain gets a block, the server sends
        // MsgRollForward.

        let provider = TestChain::new(vec![(10, [0x01; 32], make_block_cbor(&[0xAA]))]);
        let chain = provider.clone();

        let (egress_tx, mut egress_rx) = mpsc::channel(64);
        let (ingress_tx, ingress_rx) = mpsc::channel(64);
        let mut channel = crate::mux::channel::MuxChannel::new(
            5,
            crate::mux::Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            1_000_000,
            Arc::new(AtomicUsize::new(0)),
        );

        let handle = tokio::spawn(async move {
            let mut server = LocalChainSyncServer::new();
            server.run(&mut channel, &provider).await
        });

        // Intersect at Origin.
        send_msg(
            &ingress_tx,
            &ChainSyncMessage::MsgFindIntersect(vec![Point::Origin]),
        )
        .await;
        let _ = recv_msg(&mut egress_rx).await;

        expect_rollback(&ingress_tx, &mut egress_rx, Point::Origin).await;

        // Serve the initial block.
        send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
        let _ = recv_msg(&mut egress_rx).await;

        // Request next at tip — triggers MsgAwaitReply.
        send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
        let msg = recv_msg(&mut egress_rx).await;
        assert!(matches!(msg, ChainSyncMessage::MsgAwaitReply));

        // Add a new block.
        let new_block_cbor = make_block_cbor(&[0xBB, 0xCC]);
        chain.push((20, [0x02; 32], new_block_cbor.clone()));

        // Server should respond with MsgRollForward for the new block.
        let msg = recv_msg(&mut egress_rx).await;
        match msg {
            ChainSyncMessage::MsgRollForward { header, .. } => {
                assert_eq!(header, wrap_serialised(&new_block_cbor));
            }
            other => panic!("expected MsgRollForward after announcement, got {other:?}"),
        }

        send_msg(&ingress_tx, &ChainSyncMessage::MsgDone).await;
        handle.await.unwrap().unwrap();
    }

    // ─── Rollback tests ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn rollback_before_cursor_sends_roll_backward() {
        // When a rollback occurs to a point before the cursor, the server must
        // send MsgRollBackward and rewind its cursor.
        let (channel, mut egress_rx, ingress_tx) = make_test_channel();

        let provider = TestChain::new(vec![
            (10, [0x01; 32], make_block_cbor(&[0x10])),
            (20, [0x02; 32], make_block_cbor(&[0x20])),
            (30, [0x03; 32], make_block_cbor(&[0x30])),
        ]);
        let chain = provider.clone();

        let handle = spawn_server(channel, provider);

        // Intersect at Origin and serve all 3 blocks.
        send_msg(
            &ingress_tx,
            &ChainSyncMessage::MsgFindIntersect(vec![Point::Origin]),
        )
        .await;
        let _ = recv_msg(&mut egress_rx).await;

        expect_rollback(&ingress_tx, &mut egress_rx, Point::Origin).await;

        for _ in 0..3 {
            send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
            let msg = recv_msg(&mut egress_rx).await;
            assert!(matches!(msg, ChainSyncMessage::MsgRollForward { .. }));
        }

        // Cursor is now at slot 30. Rollback to slot 10.
        chain.switch(Point::Specific(10, [0x01; 32]), vec![]);

        // Next RequestNext should yield MsgRollBackward.
        send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
        let msg = recv_msg(&mut egress_rx).await;
        match msg {
            ChainSyncMessage::MsgRollBackward { point, .. } => {
                assert_eq!(point, Point::Specific(10, [0x01; 32]));
            }
            other => panic!("expected MsgRollBackward, got {other:?}"),
        }

        send_msg(&ingress_tx, &ChainSyncMessage::MsgDone).await;
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn rollback_to_origin() {
        // Rollback to slot 0 with zero hash should produce MsgRollBackward(Origin).
        let (channel, mut egress_rx, ingress_tx) = make_test_channel();

        let provider = TestChain::new(vec![(10, [0x01; 32], make_block_cbor(&[0xAA]))]);
        let chain = provider.clone();

        let handle = spawn_server(channel, provider);

        send_msg(
            &ingress_tx,
            &ChainSyncMessage::MsgFindIntersect(vec![Point::Origin]),
        )
        .await;
        let _ = recv_msg(&mut egress_rx).await;

        expect_rollback(&ingress_tx, &mut egress_rx, Point::Origin).await;

        // Serve the block (cursor at slot 10).
        send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
        let _ = recv_msg(&mut egress_rx).await;

        // Rollback to origin.
        chain.switch(Point::Origin, vec![]);

        send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
        let msg = recv_msg(&mut egress_rx).await;
        match msg {
            ChainSyncMessage::MsgRollBackward { point, .. } => {
                assert_eq!(
                    point,
                    Point::Origin,
                    "rollback to slot 0 + zero hash = Origin"
                );
            }
            other => panic!("expected MsgRollBackward(Origin), got {other:?}"),
        }

        send_msg(&ingress_tx, &ChainSyncMessage::MsgDone).await;
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn rollback_behind_cursor_no_rollback_sent() {
        // If the rollback point is ahead of the cursor, no MsgRollBackward should
        // be sent — the client hasn't seen the rolled-back blocks.
        let (channel, mut egress_rx, ingress_tx) = make_test_channel();

        let provider = TestChain::new(vec![
            (10, [0x01; 32], make_block_cbor(&[0x10])),
            (20, [0x02; 32], make_block_cbor(&[0x20])),
            (30, [0x03; 32], make_block_cbor(&[0x30])),
        ]);

        let chain = provider.clone();
        let handle = spawn_server(channel, provider);

        send_msg(
            &ingress_tx,
            &ChainSyncMessage::MsgFindIntersect(vec![Point::Origin]),
        )
        .await;
        let _ = recv_msg(&mut egress_rx).await;

        expect_rollback(&ingress_tx, &mut egress_rx, Point::Origin).await;

        // Only serve 1 block (cursor at slot 10).
        send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
        let _ = recv_msg(&mut egress_rx).await;

        // Rollback to slot 20 (ahead of cursor at slot 10).
        chain.switch(Point::Specific(20, [0x02; 32]), vec![]);

        // Should get MsgRollForward for block at slot 20, not MsgRollBackward.
        send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
        let msg = recv_msg(&mut egress_rx).await;
        assert!(
            matches!(msg, ChainSyncMessage::MsgRollForward { .. }),
            "rollback ahead of cursor should not trigger MsgRollBackward, got {msg:?}"
        );

        send_msg(&ingress_tx, &ChainSyncMessage::MsgDone).await;
        handle.await.unwrap().unwrap();
    }

    // ─── MsgDone tests ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn msg_done_terminates_server_cleanly() {
        let (channel, _egress_rx, ingress_tx) = make_test_channel();

        let provider = TestChain::new(vec![]);
        let handle = spawn_server(channel, provider);

        send_msg(&ingress_tx, &ChainSyncMessage::MsgDone).await;
        let result = handle.await.unwrap();
        assert!(result.is_ok(), "MsgDone should terminate server cleanly");
    }

    /// #868 parity with N2N's `fork_switch_to_lower_slot_chain_sends_rollback_then_serves_new_blocks`
    /// (Bug J): after a fork switch displaces the follower cursor's block,
    /// the server must send `MsgRollBackward` to the most recent on-chain
    /// ancestor, then deliver the new chain's blocks in slot order —
    /// including blocks at slots at or below the old cursor slot.
    #[tokio::test]
    async fn fork_switch_sends_rollback_then_serves_new_blocks() {
        let provider = TestChain::new(vec![]);
        let a_hash = [0x0A; 32];
        let b_hash = [0x0B; 32];
        let c_hash = [0x0C; 32];
        let d_hash = [0x0D; 32];

        // Original chain: A@10 → B@20 → C@30 → D@40.
        provider.push((10, a_hash, make_block_cbor(&[0xA1])));
        provider.push((20, b_hash, make_block_cbor(&[0xB1])));
        provider.push((30, c_hash, make_block_cbor(&[0xC1])));
        provider.push((40, d_hash, make_block_cbor(&[0xD1])));

        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        let mut server = LocalChainSyncServer::new();
        let handle = {
            let served = provider.clone();
            tokio::spawn(async move { server.run(&mut channel, &served).await })
        };

        // Intersect at origin and serve A, B, C, D.
        send_msg(
            &ingress_tx,
            &ChainSyncMessage::MsgFindIntersect(vec![Point::Origin]),
        )
        .await;
        let _ = recv_msg(&mut egress_rx).await;

        expect_rollback(&ingress_tx, &mut egress_rx, Point::Origin).await;

        for _ in 0..4 {
            let msg = recv_msg_after(&ingress_tx, &mut egress_rx).await;
            assert!(matches!(msg, ChainSyncMessage::MsgRollForward { .. }));
        }
        // Cursor now at D@40.

        // Fork switch: A → X@15 → Y@25 → Z@35 → W@50 — intermediate blocks
        // sit at slots BELOW the cursor (40).
        let x_hash = [0x1A; 32];
        let y_hash = [0x2A; 32];
        let z_hash = [0x3A; 32];
        let w_hash = [0x4A; 32];
        provider.switch(
            Point::Specific(10, a_hash),
            vec![
                (15, x_hash, make_block_cbor(&[0xAA])),
                (25, y_hash, make_block_cbor(&[0xBB])),
                (35, z_hash, make_block_cbor(&[0xCC])),
                (50, w_hash, make_block_cbor(&[0xDD])),
            ],
        );

        let msg = recv_msg_after(&ingress_tx, &mut egress_rx).await;
        match msg {
            ChainSyncMessage::MsgRollBackward { point, .. } => {
                assert_eq!(
                    point,
                    Point::Specific(10, a_hash),
                    "must rewind to most recent on-chain ancestor"
                );
            }
            other => panic!("expected MsgRollBackward to A@10, got {other:?}"),
        }

        // The entire new chain past A must be delivered, in order, including
        // slots BELOW the old cursor (40).
        for _ in 0..4 {
            let msg = recv_msg_after(&ingress_tx, &mut egress_rx).await;
            match msg {
                ChainSyncMessage::MsgRollForward { tip_slot, .. } => {
                    assert_eq!(tip_slot, 50);
                }
                other => panic!("expected MsgRollForward on new chain, got {other:?}"),
            }
        }

        send_msg(&ingress_tx, &ChainSyncMessage::MsgDone).await;
        handle.await.unwrap().unwrap();
    }

    /// #868 parity: a block sitting exactly at slot 0 (e.g. a Byron genesis
    /// EBB) must be served when intersecting at Origin.  Before the
    /// shared-core extraction, N2C never tracked `cursor_at_origin` and used
    /// a strict point-cursor lookup that silently skipped a slot-0 block.
    #[tokio::test]
    async fn genesis_block_at_slot_zero_served_from_origin() {
        let (channel, mut egress_rx, ingress_tx) = make_test_channel();

        let ebb_cbor = make_block_cbor(&[0xEB]);
        let provider = TestChain::new(vec![
            (0, [0xEB; 32], ebb_cbor.clone()),
            (1, [0x01; 32], make_block_cbor(&[0x01])),
        ]);

        let handle = spawn_server(channel, provider);

        send_msg(
            &ingress_tx,
            &ChainSyncMessage::MsgFindIntersect(vec![Point::Origin]),
        )
        .await;
        let _ = recv_msg(&mut egress_rx).await; // MsgIntersectFound

        expect_rollback(&ingress_tx, &mut egress_rx, Point::Origin).await;

        // First MsgRequestNext must serve the slot-0 block, not skip it.
        send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
        let msg = recv_msg(&mut egress_rx).await;
        match msg {
            ChainSyncMessage::MsgRollForward { header, .. } => {
                assert_eq!(
                    header,
                    wrap_serialised(&ebb_cbor),
                    "genesis block at slot 0 must be served, not skipped"
                );
            }
            other => panic!("expected MsgRollForward for slot-0 block, got {other:?}"),
        }

        // Second request must advance past slot 0 to slot 1 (cursor_at_origin
        // must have been cleared — otherwise the slot-0 block is re-served).
        send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
        let msg = recv_msg(&mut egress_rx).await;
        match msg {
            ChainSyncMessage::MsgRollForward { tip_slot, .. } => {
                assert_eq!(
                    tip_slot, 1,
                    "must advance past the slot-0 block, not re-serve it"
                );
            }
            other => panic!("expected MsgRollForward for slot 1, got {other:?}"),
        }

        send_msg(&ingress_tx, &ChainSyncMessage::MsgDone).await;
        handle.await.unwrap().unwrap();
    }

    /// #868 parity with N2N's `spurious_wake_does_not_return_agency_without_reply`
    /// (#869): once `MsgAwaitReply` has been sent, a spurious wake with
    /// nothing new to serve must not cause the server to return without a
    /// reply — and the periodic `StMustReply` timeout re-poll (which N2C
    /// never had before the shared-core extraction) must eventually deliver
    /// a block that arrives after the timeout has already fired once.
    #[tokio::test]
    async fn idle_timeout_repolls_and_eventually_serves() {
        let block_a = make_block_cbor(&[0x0A]);
        let provider = TestChain::new(vec![(10, [0x01; 32], block_a)]);
        let chain = provider.clone();

        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        // Pin a short StMustReply timeout so the timeout arm fires quickly.
        let mut server = LocalChainSyncServer::new_with_timeout(Duration::from_millis(100));
        let handle = tokio::spawn(async move { server.run(&mut channel, &provider).await });

        send_msg(
            &ingress_tx,
            &ChainSyncMessage::MsgFindIntersect(vec![Point::Origin]),
        )
        .await;
        let _ = recv_msg(&mut egress_rx).await;

        expect_rollback(&ingress_tx, &mut egress_rx, Point::Origin).await;

        send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
        let msg = recv_msg(&mut egress_rx).await;
        assert!(matches!(msg, ChainSyncMessage::MsgRollForward { .. }));

        // At tip — enters StMustReply.
        send_msg(&ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
        let msg = recv_msg(&mut egress_rx).await;
        assert!(matches!(msg, ChainSyncMessage::MsgAwaitReply));

        // Nothing new yet — let the 100ms timeout fire at least once with
        // nothing to serve.  The server must keep waiting (not wedge, not
        // return early) rather than requiring a second MsgRequestNext.
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(
            egress_rx.try_recv().is_err(),
            "server must not send anything while there is still nothing new to serve"
        );

        // Now push a genuine block that wakes nobody: the timeout finds it.
        let block_b = make_block_cbor(&[0x0B]);
        chain.push_unnoticed((20, [0x02; 32], block_b));

        let (_, _, resp) = tokio::time::timeout(Duration::from_secs(5), egress_rx.recv())
            .await
            .expect("server must eventually reply once a real block is available")
            .unwrap();
        assert!(matches!(
            decode_message(&resp).unwrap(),
            ChainSyncMessage::MsgRollForward { .. }
        ));

        handle.abort();
    }

    /// Helper: send `MsgRequestNext` and receive the next reply.  Used by the
    /// fork-switch parity test where the same request/response idiom repeats.
    async fn recv_msg_after(
        ingress_tx: &mpsc::Sender<Bytes>,
        egress_rx: &mut mpsc::Receiver<(u16, crate::mux::Direction, Bytes)>,
    ) -> ChainSyncMessage {
        send_msg(ingress_tx, &ChainSyncMessage::MsgRequestNext).await;
        recv_msg(egress_rx).await
    }
}
