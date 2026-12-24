//! LocalStateQuery server — dispatches ledger queries from N2C clients.
//!
//! Handles the acquire/release state machine and dispatches queries to
//! a [`QueryHandler`] trait that the node integration layer implements.
//!
//! ## Query dispatch
//! The server decodes the outer query structure (HFC wrapping, Shelley BlockQuery
//! tag dispatch) and passes the tag + raw query CBOR to the QueryHandler.
//! The handler returns pre-encoded CBOR response bytes.

use std::sync::Arc;

use bytes::Bytes;
use minicbor::{Decoder, Encoder};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};

use crate::codec;
use crate::error::ProtocolError;
use crate::mux::channel::MuxChannel;

use super::{
    AcquireFailure, AcquireTarget, TAG_ACQUIRED, TAG_ACQUIRE_IMMUTABLE, TAG_ACQUIRE_SPECIFIC,
    TAG_ACQUIRE_VOLATILE, TAG_DONE, TAG_FAILURE, TAG_QUERY, TAG_REACQUIRE_SPECIFIC,
    TAG_REACQUIRE_VOLATILE, TAG_RELEASE, TAG_RESULT,
};

/// How a [`QueryHandler`] says, in the `String` of its `Err`, that it understood the
/// query and does not answer it: the reason starts with this. An `Err` with neither
/// this nor [`FAILED_QUERY`] is a query that could not be decoded. Use [`refused_query`] to
/// make one.
///
/// A marker in the text and not a type of its own, because the handler's errors are
/// strings from end to end; it is read in one place, [`query_failure`].
pub const REFUSED_QUERY: &str = "refused: ";

/// The `Err` of a [`QueryHandler`] for a query it understood and does not answer.
/// `reason` names the query, why, and what the user can do.
pub fn refused_query(reason: impl std::fmt::Display) -> String {
    format!("{REFUSED_QUERY}{reason}")
}

/// The reason of a refusal made by [`refused_query`], or `None` for any other error.
pub fn refusal_reason(error: &str) -> Option<&str> {
    error.strip_prefix(REFUSED_QUERY)
}

/// As [`REFUSED_QUERY`], for a fault of this node: it panicked over the query. Use
/// [`failed_query`] to make one.
pub const FAILED_QUERY: &str = "failed: ";

/// The `Err` of a [`QueryHandler`] that failed over a query. `reason` says at what.
pub fn failed_query(reason: impl std::fmt::Display) -> String {
    format!("{FAILED_QUERY}{reason}")
}

/// The size a reply goes to the multiplexer in, and the size at which a handler gives away
/// a piece of a reply it writes in pieces.
///
/// The multiplexer takes one message of any size, and up to 256 messages before a send
/// waits. So a reply goes in pieces, and [`REPLY_UNSENT_MAX`] bounds those that wait.
pub const REPLY_PIECE: usize = 64 * 1024;

/// How many bytes of replies may wait for the multiplexer to cut them into SDUs. The next
/// piece waits until it fits. So a client that does not read holds this much, the SDUs
/// that wait for the socket (64 in the bearer writer's queue, one before it and one being
/// written, 32 KiB each) and the pieces not sent yet.
///
/// network-mux is alike: a send waits while its protocol has 256 KiB unsent
/// (`egressSoftBufferLimit`, network-mux 1.2.0.0 `Mux/Egress.hs` L150-151), and the rest of
/// the message is encoded as it is sent (`muxChannel`, `Mux.hs` L874-892).
const REPLY_UNSENT_MAX: usize = 256 * 1024;

/// A piece of a reply, with its share of [`REPLY_UNSENT_MAX`] until it is dropped.
struct UnsentPiece {
    bytes: Vec<u8>,
    _room: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for UnsentPiece {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// The protocol error for a handler's `Err`: a refused query, a fault of this node, or a
/// query that did not decode.
fn query_failure(error: String) -> ProtocolError {
    if let Some(reason) = error.strip_prefix(FAILED_QUERY) {
        return ProtocolError::QueryFailed {
            reason: reason.to_string(),
        };
    }
    match refusal_reason(&error) {
        Some(reason) => ProtocolError::QueryRefused {
            reason: reason.to_string(),
        },
        None => ProtocolError::CborDecode {
            protocol: "LocalStateQuery",
            reason: format!("query dispatch: {error}"),
        },
    }
}

/// Trait for handling LocalStateQuery queries.
///
/// Implemented by the node integration layer, which has access to the ledger state.
pub trait QueryHandler: Send + Sync {
    /// Opaque handle produced by [`acquire`](QueryHandler::acquire) and threaded
    /// back into every dispatch method for the lifetime of a single acquisition.
    ///
    /// This is how the server pins a consistent ledger-state snapshot at
    /// MsgAcquire time (issue #867): the handler resolves the acquire target to a
    /// concrete state handle ONCE, and every subsequent MsgQuery in that
    /// acquisition dispatches against the SAME handle -- even if the node's live
    /// tip advances mid-session. Without this, two queries issued back-to-back
    /// under one acquisition (e.g. cardano-cli/ogmios pulling tip + pparams +
    /// utxo + account state) could observe different ledger states (a "torn
    /// read") if a block lands between them.
    type Acquired: Send + Sync;

    /// Resolve an acquire target to a pinned state handle.
    ///
    /// Returns `Ok(handle)` if the target can be acquired, or `Err(AcquireFailure)`
    /// if the point is invalid. The returned handle MUST represent a
    /// fixed point in time -- it must not silently track later state updates.
    fn acquire(&self, target: &AcquireTarget) -> Result<Self::Acquired, AcquireFailure>;

    /// [`acquire`](QueryHandler::acquire), as the server awaits it.
    ///
    /// The default acquires where it is awaited. A handler that has to make the state first
    /// overrides it. The outer `Err` says that no state could be had ([`refused_query`],
    /// [`failed_query`]); it ends the connection, because the protocol has no message for it. The server drops the future when the
    /// connection ends.
    fn run_acquire(
        &self,
        target: &AcquireTarget,
    ) -> impl std::future::Future<Output = Result<Result<Self::Acquired, AcquireFailure>, String>> + Send
    {
        async move { Ok(self.acquire(target)) }
    }

    /// Handle a raw query from the MsgQuery payload.
    ///
    /// `query_cbor` is the raw CBOR after the MsgQuery tag (i.e. the consensus-level
    /// query structure). The handler is responsible for parsing the full query
    /// hierarchy: consensus-level (BlockQuery/GetSystemStart/GetChainBlockNo/GetChainPoint),
    /// HFC-level (QueryIfCurrent/QueryAnytime/QueryHardFork), and era-level dispatch.
    ///
    /// Returns the fully-encoded MsgResult payload bytes (WITHOUT the `[4, ...]`
    /// envelope -- the server adds that). For BlockQuery QueryIfCurrent results,
    /// wrap in HFC success `[1, result]`. For other query types, return unwrapped.
    fn handle_query(&self, acquired: &Self::Acquired, query_cbor: &[u8])
        -> Result<Vec<u8>, String>;

    /// [`handle_query`](QueryHandler::handle_query), as the server awaits it.
    ///
    /// The default runs the query where it is awaited. A handler whose queries can take
    /// long overrides it to run them away from the runtime's worker threads. The server
    /// drops the future when the connection ends, answered or not.
    fn run_query(
        &self,
        acquired: &Self::Acquired,
        query_cbor: &[u8],
    ) -> impl std::future::Future<Output = Result<Vec<u8>, String>> + Send {
        async move { self.handle_query(acquired, query_cbor) }
    }

    /// [`run_query`](QueryHandler::run_query) for a reply that may be too large to hold:
    /// the handler may send the reply's first bytes through `pieces`, in order, and
    /// returns the rest. The bytes together are what `run_query` would return.
    ///
    /// `pieces` takes the next piece when the client has read enough of those before, and
    /// is closed when the connection ends. After an `Err` the reply stays unfinished and the
    /// connection ends, as it does for any failed query.
    ///
    /// The default sends no piece.
    fn run_query_in_pieces(
        &self,
        acquired: &Self::Acquired,
        query_cbor: &[u8],
        _pieces: mpsc::Sender<Vec<u8>>,
    ) -> impl std::future::Future<Output = Result<Vec<u8>, String>> + Send {
        self.run_query(acquired, query_cbor)
    }

    /// Handle a Shelley BlockQuery by tag number.
    ///
    /// - `tag`: Shelley BlockQuery tag (0-38)
    /// - `query_cbor`: raw CBOR of the query parameters (after the tag)
    ///
    /// Returns the CBOR-encoded result, which will be wrapped in the HFC
    /// success envelope `[1, result]` by the server.
    fn handle_block_query(
        &self,
        acquired: &Self::Acquired,
        tag: u64,
        query_cbor: &[u8],
    ) -> Result<Vec<u8>, String>;

    /// Handle a QueryAnytime query (e.g., GetEraStart).
    /// Returns unwrapped CBOR result.
    fn handle_query_anytime(
        &self,
        acquired: &Self::Acquired,
        query_cbor: &[u8],
    ) -> Result<Vec<u8>, String>;

    /// Handle a QueryHardFork query (e.g., GetInterpreter).
    /// Returns unwrapped CBOR result.
    fn handle_query_hard_fork(
        &self,
        acquired: &Self::Acquired,
        query_cbor: &[u8],
    ) -> Result<Vec<u8>, String>;
}

/// LocalStateQuery server.
pub struct LocalStateQueryServer;

impl LocalStateQueryServer {
    /// Run the LocalStateQuery server loop.
    pub async fn run<H: QueryHandler>(
        channel: &mut MuxChannel,
        handler: &H,
    ) -> Result<(), ProtocolError> {
        let mut acquired: Option<H::Acquired> = None;
        let unsent = Arc::new(Semaphore::new(REPLY_UNSENT_MAX));

        loop {
            let msg_bytes = channel.recv().await.map_err(ProtocolError::from)?;
            let mut dec = Decoder::new(&msg_bytes);

            let _arr_len = dec.array().map_err(|e| ProtocolError::CborDecode {
                protocol: "LocalStateQuery",
                reason: e.to_string(),
            })?;
            let tag = dec.u64().map_err(|e| ProtocolError::CborDecode {
                protocol: "LocalStateQuery",
                reason: e.to_string(),
            })?;

            match tag {
                // MsgDone = [7]
                TAG_DONE => {
                    tracing::debug!("local state query: client done");
                    return Ok(());
                }

                // MsgAcquire: [0, point] / [8] / [10]
                TAG_ACQUIRE_SPECIFIC | TAG_ACQUIRE_VOLATILE | TAG_ACQUIRE_IMMUTABLE => {
                    let target = decode_acquire_target(tag, &mut dec)?;
                    match run_acquire(handler, &target).await? {
                        Ok(handle) => {
                            acquired = Some(handle);
                            // MsgAcquired = [1]
                            let mut buf = Vec::new();
                            let mut enc = Encoder::new(&mut buf);
                            enc.array(1).expect("infallible");
                            enc.u64(TAG_ACQUIRED).expect("infallible");
                            channel.send(buf).await.map_err(ProtocolError::from)?;
                        }
                        Err(failure) => {
                            let message = encode_failure(&failure);
                            channel.send(message).await.map_err(ProtocolError::from)?;
                        }
                    }
                }

                // MsgReAcquire: [6, point] / [9] / [11]
                TAG_REACQUIRE_SPECIFIC
                | TAG_REACQUIRE_VOLATILE
                | super::TAG_REACQUIRE_IMMUTABLE => {
                    // Release old state, acquire new
                    let target = decode_acquire_target(tag, &mut dec)?;
                    match run_acquire(handler, &target).await? {
                        Ok(handle) => {
                            acquired = Some(handle);
                            let mut buf = Vec::new();
                            let mut enc = Encoder::new(&mut buf);
                            enc.array(1).expect("infallible");
                            enc.u64(TAG_ACQUIRED).expect("infallible");
                            channel.send(buf).await.map_err(ProtocolError::from)?;
                        }
                        Err(failure) => {
                            acquired = None; // Old state is also lost
                            let message = encode_failure(&failure);
                            channel.send(message).await.map_err(ProtocolError::from)?;
                        }
                    }
                }

                // MsgRelease = [5]
                //
                // Issue #880: MsgRelease is only valid from StAcquired. A client
                // that sends MsgRelease from StIdle (never acquired, or already
                // released) is violating the protocol state machine.
                TAG_RELEASE => {
                    if acquired.is_none() {
                        return Err(ProtocolError::StateViolation {
                            protocol: "LocalStateQuery",
                            expected: "StAcquired".to_string(),
                            actual: "StIdle (not acquired)".to_string(),
                        });
                    }
                    acquired = None;
                }

                // MsgQuery = [3, query]
                TAG_QUERY => {
                    let Some(acquired_handle) = acquired.as_ref() else {
                        return Err(ProtocolError::StateViolation {
                            protocol: "LocalStateQuery",
                            expected: "StAcquired".to_string(),
                            actual: "StIdle (not acquired)".to_string(),
                        });
                    };

                    // Pass the full consensus-level query CBOR to the handler.
                    // The handler dispatches BlockQuery/GetSystemStart/GetChainBlockNo/
                    // GetChainPoint and returns the result with proper HFC wrapping.
                    let query_start = dec.position();
                    let query_cbor = &msg_bytes[query_start..];

                    // C11 fix: cap the query blob size before attempting parse.
                    // A 1 MB blob of malformed deeply-nested CBOR (e.g. 0x81 bytes) can
                    // consume O(N) CPU time in minicbor's skip/array traversal before
                    // returning an error. The cap bounds that work, and must still admit
                    // what Haskell accepts without a limit for the set-argument queries:
                    // `GetStakePoolParams` / `GetPoolState` / `GetStakeSnapshots` /
                    // `GetSPOStakeDistr` over every pool (~30 bytes per pool id),
                    // `GetFilteredDelegationsAndRewardAccounts` over many credentials and
                    // `GetUTxOByTxIn` over thousands of inputs (~40 bytes each). 256 KiB
                    // fits about 8,000 pool ids or 6,000 TxIns (mainnet has ~3,200
                    // registered pools), is a quarter of the 1 MiB per-message ingress
                    // limit the mux already enforces on this protocol, and keeps the
                    // linear validation and decode passes cheap.
                    const MAX_QUERY_CBOR_BYTES: usize = 256 * 1024;
                    if query_cbor.len() > MAX_QUERY_CBOR_BYTES {
                        return Err(ProtocolError::InvalidMessage {
                            protocol: "LocalStateQuery",
                            tag: TAG_QUERY as u8,
                            reason: format!(
                                "query blob too large: {} bytes (max {})",
                                query_cbor.len(),
                                MAX_QUERY_CBOR_BYTES
                            ),
                        });
                    }

                    // MsgResult = [4, result]: `0x82`, the tag (one byte, below 24), then
                    // the handler's bytes.
                    let mut head = Some([0x82, TAG_RESULT as u8]);
                    let (pieces_tx, mut pieces) = mpsc::channel(1);
                    let answer =
                        handler.run_query_in_pieces(acquired_handle, query_cbor, pieces_tx);
                    tokio::pin!(answer);
                    let rest = loop {
                        tokio::select! {
                            biased;
                            Some(piece) = pieces.recv() => {
                                send_reply(channel, &unsent, &mut head, piece).await?;
                            }
                            rest = &mut answer => break rest.map_err(query_failure)?,
                        }
                    };
                    // A piece sent just before the handler was done.
                    while let Ok(piece) = pieces.try_recv() {
                        send_reply(channel, &unsent, &mut head, piece).await?;
                    }
                    send_reply(channel, &unsent, &mut head, rest).await?;
                }

                _ => {
                    return Err(ProtocolError::InvalidMessage {
                        protocol: "LocalStateQuery",
                        tag: tag as u8,
                        reason: format!("unexpected message tag: {tag}"),
                    });
                }
            }
        }
    }
}

/// Send the next `bytes` of a reply, after `head` if that is still to go.
///
/// Many bytes go in pieces of [`REPLY_PIECE`]. So the server waits here until the client
/// has read most of them, and a client that asks on without reading does not make it
/// answer the next query.
async fn send_reply(
    channel: &MuxChannel,
    unsent: &Arc<Semaphore>,
    head: &mut Option<[u8; 2]>,
    mut bytes: Vec<u8>,
) -> Result<(), ProtocolError> {
    if let Some(head) = head.take() {
        bytes.splice(0..0, head);
    }
    if bytes.len() > 2 * REPLY_PIECE {
        for piece in bytes.chunks(REPLY_PIECE) {
            send_piece(channel, unsent, piece.to_vec()).await?;
        }
    } else if !bytes.is_empty() {
        send_piece(channel, unsent, bytes).await?;
    }
    Ok(())
}

/// Send `bytes` once there is room for them in `unsent`. When the connection ends, the
/// pieces before are dropped, there is room, and the send fails.
async fn send_piece(
    channel: &MuxChannel,
    unsent: &Arc<Semaphore>,
    bytes: Vec<u8>,
) -> Result<(), ProtocolError> {
    let room = bytes.len().min(REPLY_UNSENT_MAX) as u32;
    let room = Arc::clone(unsent).acquire_many_owned(room).await;
    let piece = UnsentPiece {
        bytes,
        _room: room.expect("the semaphore is never closed"),
    };
    channel.send_bytes(Bytes::from_owner(piece)).await?;
    Ok(())
}

/// [`QueryHandler::run_acquire`], with its refusal as the protocol's error.
async fn run_acquire<H: QueryHandler>(
    handler: &H,
    target: &AcquireTarget,
) -> Result<Result<H::Acquired, AcquireFailure>, ProtocolError> {
    let acquired = handler.run_acquire(target).await;
    acquired.map_err(query_failure)
}

/// MsgFailure = `[2, reason]`. The reason is a plain integer (`encodeFailure`, ouroboros-network
/// f4bf3dd066 `LocalStateQuery/Codec.hs`; `failure` in `local-state-query.cddl`).
fn encode_failure(failure: &AcquireFailure) -> Vec<u8> {
    let reason = match failure {
        AcquireFailure::PointTooOld => 0,
        AcquireFailure::PointNotOnChain => 1,
    };
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(2).expect("infallible");
    enc.u64(TAG_FAILURE).expect("infallible");
    enc.u8(reason).expect("infallible");
    buf
}

/// Decode an acquire target from the message tag and remaining CBOR.
///
/// The target is determined by the message tag:
/// - Tag 0/6: SpecificPoint — remaining CBOR is the point
/// - Tag 8/9: VolatileTip — no additional data
/// - Tag 10/11: ImmutableTip — no additional data
fn decode_acquire_target(tag: u64, dec: &mut Decoder<'_>) -> Result<AcquireTarget, ProtocolError> {
    match tag {
        // SpecificPoint: tag 0 (Acquire) or tag 6 (ReAcquire) — point follows
        0 | 6 => {
            let point = codec::decode_point(dec).map_err(|e| ProtocolError::CborDecode {
                protocol: "LocalStateQuery",
                reason: format!("acquire point: {e}"),
            })?;
            Ok(AcquireTarget::SpecificPoint(point))
        }
        // VolatileTip: tag 8 (Acquire) or tag 9 (ReAcquire) — no additional data
        8 | 9 => Ok(AcquireTarget::VolatileTip),
        // ImmutableTip: tag 10 (Acquire) or tag 11 (ReAcquire) — no additional data
        10 | 11 => Ok(AcquireTarget::ImmutableTip),
        _ => Err(ProtocolError::InvalidMessage {
            protocol: "LocalStateQuery",
            tag: tag as u8,
            reason: format!("unexpected acquire/reacquire tag: {tag}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Simple mock query handler for testing.
    struct MockQueryHandler;

    impl QueryHandler for MockQueryHandler {
        type Acquired = ();

        fn acquire(&self, target: &AcquireTarget) -> Result<(), AcquireFailure> {
            match target {
                AcquireTarget::VolatileTip | AcquireTarget::ImmutableTip => Ok(()),
                AcquireTarget::SpecificPoint(codec::Point::Origin) => Ok(()),
                AcquireTarget::SpecificPoint(codec::Point::Specific(slot, _)) => {
                    if *slot > 1000 {
                        Err(AcquireFailure::PointNotOnChain)
                    } else if *slot == 1 {
                        Err(AcquireFailure::PointTooOld)
                    } else {
                        Ok(())
                    }
                }
            }
        }

        fn handle_query(&self, acquired: &(), query_cbor: &[u8]) -> Result<Vec<u8>, String> {
            // Simple mock: decode the consensus-level query and return a
            // canned response. For BlockQuery(QueryIfCurrent), return the
            // shelley tag wrapped in HFC success [1, tag].
            let mut dec = Decoder::new(query_cbor);
            let _ = dec.array();
            let outer_tag = dec.u64().unwrap_or(999);
            match outer_tag {
                0 => {
                    // BlockQuery -> parse HFC inner
                    let _ = dec.array();
                    let hfc_tag = dec.u64().unwrap_or(999);
                    match hfc_tag {
                        0 => {
                            // QueryIfCurrent -> parse shelley tag
                            let _ = dec.array();
                            let shelley_tag = dec.u64().unwrap_or(999);
                            let result = self.handle_block_query(acquired, shelley_tag, &[])?;
                            // Wrap in HFC success: [1, result]
                            let mut buf = Vec::new();
                            let mut enc = Encoder::new(&mut buf);
                            enc.array(2).expect("infallible");
                            enc.u64(1).expect("infallible");
                            buf.extend_from_slice(&result);
                            Ok(buf)
                        }
                        _ => {
                            let mut buf = Vec::new();
                            Encoder::new(&mut buf).str("hfc-other").expect("infallible");
                            Ok(buf)
                        }
                    }
                }
                _ => {
                    let mut buf = Vec::new();
                    Encoder::new(&mut buf).str("top-level").expect("infallible");
                    Ok(buf)
                }
            }
        }

        fn handle_block_query(
            &self,
            _acquired: &(),
            tag: u64,
            _query_cbor: &[u8],
        ) -> Result<Vec<u8>, String> {
            // Return a simple response: the tag as a CBOR integer
            let mut buf = Vec::new();
            let mut enc = Encoder::new(&mut buf);
            enc.u64(tag).expect("infallible");
            Ok(buf)
        }

        fn handle_query_anytime(
            &self,
            _acquired: &(),
            _query_cbor: &[u8],
        ) -> Result<Vec<u8>, String> {
            let mut buf = Vec::new();
            let mut enc = Encoder::new(&mut buf);
            enc.str("anytime").expect("infallible");
            Ok(buf)
        }

        fn handle_query_hard_fork(
            &self,
            _acquired: &(),
            _query_cbor: &[u8],
        ) -> Result<Vec<u8>, String> {
            let mut buf = Vec::new();
            let mut enc = Encoder::new(&mut buf);
            enc.str("hardfork").expect("infallible");
            Ok(buf)
        }
    }

    /// A stateful mock handler whose "current tip" can be mutated after an
    /// acquire has already pinned a handle -- used to prove that queries
    /// within one acquisition observe a consistent (non-torn) snapshot even
    /// as the live state moves underneath (issue #867).
    struct TornReadMockHandler {
        /// The handler's live "current tip" value. Mutated by the test to
        /// simulate a concurrent `update_state()` swap between two queries.
        live_tip: std::sync::atomic::AtomicU64,
    }

    impl TornReadMockHandler {
        fn new(initial_tip: u64) -> Self {
            Self {
                live_tip: std::sync::atomic::AtomicU64::new(initial_tip),
            }
        }

        fn set_live_tip(&self, tip: u64) {
            self.live_tip
                .store(tip, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Query tag used by [`TornReadMockHandler`] to report the tip value
    /// pinned in the `Acquired` handle (NOT the handler's live tip).
    const GET_PINNED_TIP_TAG: u64 = 100;

    impl QueryHandler for TornReadMockHandler {
        /// The handle pins a copy of the live tip value AT acquire time.
        type Acquired = u64;

        fn acquire(&self, _target: &AcquireTarget) -> Result<u64, AcquireFailure> {
            Ok(self.live_tip.load(std::sync::atomic::Ordering::SeqCst))
        }

        fn handle_query(&self, acquired: &u64, query_cbor: &[u8]) -> Result<Vec<u8>, String> {
            let mut dec = Decoder::new(query_cbor);
            let _ = dec.array();
            let tag = dec.u64().unwrap_or(999);
            self.handle_block_query(acquired, tag, &[])
        }

        fn handle_block_query(
            &self,
            acquired: &u64,
            _tag: u64,
            _query_cbor: &[u8],
        ) -> Result<Vec<u8>, String> {
            // Always echo the PINNED value, never the live one.
            let mut buf = Vec::new();
            let mut enc = Encoder::new(&mut buf);
            enc.u64(*acquired).expect("infallible");
            Ok(buf)
        }

        fn handle_query_anytime(
            &self,
            _acquired: &u64,
            _query_cbor: &[u8],
        ) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }

        fn handle_query_hard_fork(
            &self,
            _acquired: &u64,
            _query_cbor: &[u8],
        ) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }
    }

    /// A handler's refusal ends the protocol as a refused query, with the handler's
    /// reason and its number; an error without the marker stays a decode error.
    #[test]
    fn a_handlers_refusal_is_not_reported_as_a_decode_error() {
        let refused = query_failure(refused_query(
            "GetUTxOByAddress: result too large (more than 500000 entries)",
        ));
        assert!(
            matches!(refused, ProtocolError::QueryRefused { .. }),
            "{refused:?}"
        );
        // All of the text: the reason is there once, without the marker of the handler.
        assert_eq!(
            refused.to_string(),
            "LocalStateQuery: query refused: GetUTxOByAddress: result too large (more than \
             500000 entries)"
        );

        let undecodable = query_failure("Query: not an array: end of input".to_string());
        assert!(
            matches!(undecodable, ProtocolError::CborDecode { .. }),
            "{undecodable:?}"
        );
        assert!(undecodable.to_string().contains("CBOR decode error"));

        // A panic over the query is neither.
        let failed = query_failure(failed_query("the query did not finish: panicked"));
        assert!(
            matches!(failed, ProtocolError::QueryFailed { .. }),
            "{failed:?}"
        );
        assert_eq!(
            failed.to_string(),
            "LocalStateQuery: this node failed to answer: the query did not finish: panicked"
        );
    }

    fn make_test_channel() -> (
        MuxChannel,
        mpsc::Receiver<(u16, crate::mux::Direction, Bytes)>,
        mpsc::Sender<Bytes>,
    ) {
        let (egress_tx, egress_rx) = mpsc::channel(64);
        let (ingress_tx, ingress_rx) = mpsc::channel(64);
        let channel = MuxChannel::new(
            7, // LocalStateQuery protocol ID
            crate::mux::Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            1_000_000,
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        (channel, egress_rx, ingress_tx)
    }

    /// Encode MsgAcquire with VolatileTip target: [8]
    fn encode_acquire_volatile() -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(1).expect("infallible");
        enc.u64(8).expect("infallible"); // MsgAcquire tag
        buf
    }

    /// Encode MsgRelease: [5]
    fn encode_release() -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(1).expect("infallible");
        enc.u64(TAG_RELEASE).expect("infallible");
        buf
    }

    /// Encode MsgDone: [7]
    fn encode_done() -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(1).expect("infallible");
        enc.u64(TAG_DONE).expect("infallible");
        buf
    }

    /// Encode MsgQuery with a BlockQuery > QueryIfCurrent > Shelley tag:
    /// [3, [0, [0, [shelley_tag]]]]
    fn encode_block_query(shelley_tag: u64) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(2).expect("infallible");
        enc.u64(TAG_QUERY).expect("infallible"); // MsgQuery
                                                 // Consensus-level BlockQuery: [0, hfc_query]
        enc.array(2).expect("infallible");
        enc.u64(0).expect("infallible"); // BlockQuery
                                         // HFC QueryIfCurrent: [0, shelley_query]
        enc.array(2).expect("infallible");
        enc.u64(0).expect("infallible"); // QueryIfCurrent
                                         // Shelley query: [shelley_tag]
        enc.array(1).expect("infallible");
        enc.u64(shelley_tag).expect("infallible");
        buf
    }

    #[tokio::test]
    async fn acquire_volatile_tip_succeeds() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let handler = MockQueryHandler;

        let handle =
            tokio::spawn(async move { LocalStateQueryServer::run(&mut channel, &handler).await });

        // Acquire volatile tip
        ingress_tx
            .send(Bytes::from(encode_acquire_volatile()))
            .await
            .unwrap();

        // Should get MsgAcquired
        let (_, _, resp) = egress_rx.recv().await.unwrap();
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        assert_eq!(dec.u64().unwrap(), TAG_ACQUIRED);

        // Release and done
        ingress_tx
            .send(Bytes::from(encode_release()))
            .await
            .unwrap();
        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn query_dispatches_to_handler() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let handler = MockQueryHandler;

        let handle =
            tokio::spawn(async move { LocalStateQueryServer::run(&mut channel, &handler).await });

        // Acquire
        ingress_tx
            .send(Bytes::from(encode_acquire_volatile()))
            .await
            .unwrap();
        let _ = egress_rx.recv().await.unwrap(); // MsgAcquired

        // Query BlockQuery tag 5
        ingress_tx
            .send(Bytes::from(encode_block_query(5)))
            .await
            .unwrap();

        // Should get MsgResult
        let (_, _, result) = egress_rx.recv().await.unwrap();
        let mut dec = Decoder::new(&result);
        dec.array().unwrap();
        let result_tag = dec.u64().unwrap();
        assert_eq!(result_tag, TAG_RESULT);
        // Result is wrapped: [1, 5] (success envelope with our mock response)
        dec.array().unwrap(); // HFC success array
        let success_tag = dec.u64().unwrap();
        assert_eq!(success_tag, 1); // success
        let inner_result = dec.u64().unwrap();
        assert_eq!(inner_result, 5); // our mock returns the tag number

        // Release and done
        ingress_tx
            .send(Bytes::from(encode_release()))
            .await
            .unwrap();
        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
        handle.await.unwrap().unwrap();
    }

    /// A handler whose every query fails: with a refusal, or with a query it cannot read.
    struct FailingHandler {
        refuses: bool,
        /// Why it has no state to acquire.
        no_state: Option<String>,
    }

    impl QueryHandler for FailingHandler {
        type Acquired = ();

        fn acquire(&self, _target: &AcquireTarget) -> Result<(), AcquireFailure> {
            Ok(())
        }

        async fn run_acquire(
            &self,
            target: &AcquireTarget,
        ) -> Result<Result<(), AcquireFailure>, String> {
            match &self.no_state {
                Some(e) => Err(e.clone()),
                None => Ok(self.acquire(target)),
            }
        }

        fn handle_query(&self, _acquired: &(), _query_cbor: &[u8]) -> Result<Vec<u8>, String> {
            if self.refuses {
                Err(refused_query(
                    "GetUTxOByAddress: result too large (more than 500000 entries); \
                     narrow the set of addresses",
                ))
            } else {
                Err("Query: tag is not a word8: unexpected type".to_string())
            }
        }

        fn handle_block_query(
            &self,
            _acquired: &(),
            _tag: u64,
            _query_cbor: &[u8],
        ) -> Result<Vec<u8>, String> {
            Err("not used".to_string())
        }

        fn handle_query_anytime(
            &self,
            _acquired: &(),
            _query_cbor: &[u8],
        ) -> Result<Vec<u8>, String> {
            Err("not used".to_string())
        }

        fn handle_query_hard_fork(
            &self,
            _acquired: &(),
            _query_cbor: &[u8],
        ) -> Result<Vec<u8>, String> {
            Err("not used".to_string())
        }
    }

    /// The error the server ends with after an acquire and one query to `handler`.
    async fn end_of_a_failed_query(handler: FailingHandler) -> ProtocolError {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let handle =
            tokio::spawn(async move { LocalStateQueryServer::run(&mut channel, &handler).await });
        ingress_tx
            .send(Bytes::from(encode_acquire_volatile()))
            .await
            .unwrap();
        let _ = egress_rx.recv().await.unwrap(); // MsgAcquired
        ingress_tx
            .send(Bytes::from(encode_block_query(6)))
            .await
            .unwrap();
        handle
            .await
            .unwrap()
            .expect_err("a query without an answer ends the protocol")
    }

    /// Through the server: a query its handler refuses ends the protocol as a refused
    /// query, with the handler's reason and no word of decoding. One the handler cannot
    /// read ends it as a decode error, as before.
    #[tokio::test]
    async fn a_refused_query_ends_the_protocol_as_refused_and_a_bad_one_as_undecodable() {
        let refused = end_of_a_failed_query(FailingHandler {
            refuses: true,
            no_state: None,
        })
        .await;
        assert!(
            matches!(refused, ProtocolError::QueryRefused { .. }),
            "{refused:?}"
        );
        assert_eq!(
            refused.to_string(),
            "LocalStateQuery: query refused: GetUTxOByAddress: result too large \
             (more than 500000 entries); narrow the set of addresses"
        );

        let undecodable = end_of_a_failed_query(FailingHandler {
            refuses: false,
            no_state: None,
        })
        .await;
        assert!(
            matches!(undecodable, ProtocolError::CborDecode { .. }),
            "{undecodable:?}"
        );
        assert!(
            undecodable.to_string().contains("CBOR decode error"),
            "{undecodable}"
        );
    }

    /// A handler that has no state to give ends the protocol with its reason, for a first
    /// acquire and for a second one, and the client is sent nothing.
    #[tokio::test]
    async fn an_acquire_without_a_state_ends_the_protocol_with_the_reason() {
        for tag in [TAG_ACQUIRE_VOLATILE, TAG_REACQUIRE_VOLATILE] {
            let handler = FailingHandler {
                refuses: false,
                no_state: Some(refused_query("no state to acquire")),
            };
            let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
            let mut msg = Vec::new();
            Encoder::new(&mut msg).array(1).unwrap().u64(tag).unwrap();
            ingress_tx.send(Bytes::from(msg)).await.unwrap();
            let end = LocalStateQueryServer::run(&mut channel, &handler)
                .await
                .expect_err("no state");
            assert_eq!(
                end.to_string(),
                "LocalStateQuery: query refused: no state to acquire"
            );
            assert!(egress_rx.try_recv().is_err(), "nothing was sent");
        }
    }

    /// Answers every query with 1 MiB, and counts them.
    struct LargeReplies(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    const LARGE: usize = 1024 * 1024;

    impl QueryHandler for LargeReplies {
        type Acquired = ();

        fn acquire(&self, _target: &AcquireTarget) -> Result<(), AcquireFailure> {
            Ok(())
        }
        fn handle_query(&self, _acquired: &(), _query_cbor: &[u8]) -> Result<Vec<u8>, String> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok((0..LARGE).map(|i| i as u8).collect())
        }
        fn handle_block_query(&self, _: &(), _: u64, _: &[u8]) -> Result<Vec<u8>, String> {
            Err("not asked".into())
        }
        fn handle_query_anytime(&self, _: &(), _: &[u8]) -> Result<Vec<u8>, String> {
            Err("not asked".into())
        }
        fn handle_query_hard_fork(&self, _: &(), _: &[u8]) -> Result<Vec<u8>, String> {
            Err("not asked".into())
        }
    }

    /// A client that asks five times and reads nothing has one reply made for it, not
    /// five. Once it reads, it gets all five, each unchanged.
    #[tokio::test(start_paused = true)]
    async fn the_next_query_waits_until_the_last_reply_is_read() {
        // As many messages as the multiplexer's own channel takes.
        let (egress_tx, mut egress_rx) =
            mpsc::channel(crate::mux::channel::EGRESS_CHANNEL_CAPACITY * 8);
        let (ingress_tx, ingress_rx) = mpsc::channel(64);
        let mut channel = MuxChannel::new(
            7,
            crate::mux::Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            1_000_000,
            Default::default(),
        );
        let made = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handler = LargeReplies(made.clone());
        let server =
            tokio::spawn(async move { LocalStateQueryServer::run(&mut channel, &handler).await });
        ingress_tx
            .send(Bytes::from(encode_acquire_volatile()))
            .await
            .unwrap();
        for _ in 0..5 {
            let query = Bytes::from(encode_block_query(5));
            ingress_tx.send(query).await.unwrap();
        }
        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
        // The clock is paused: it moves on when no task can run any further.
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        assert_eq!(made.load(std::sync::atomic::Ordering::SeqCst), 1);
        // MsgAcquired and the pieces that may wait.
        assert_eq!(egress_rx.len(), 1 + REPLY_UNSENT_MAX / REPLY_PIECE);

        let mut sent = Vec::new();
        while let Some((_, _, bytes)) = egress_rx.recv().await {
            sent.extend_from_slice(&bytes);
        }
        server.await.unwrap().unwrap();
        let mut expected = vec![0x81, TAG_ACQUIRED as u8];
        for _ in 0..5 {
            expected.extend([0x82, TAG_RESULT as u8]);
            expected.extend((0..LARGE).map(|i| i as u8));
        }
        assert!(sent == expected, "{} bytes sent", sent.len());
    }

    /// Verify that MsgDone in StIdle (before acquire) causes a clean exit.
    #[tokio::test]
    async fn msg_done_before_acquire_exits_cleanly() {
        let (mut channel, _egress_rx, ingress_tx) = make_test_channel();
        let handler = MockQueryHandler;

        let handle =
            tokio::spawn(async move { LocalStateQueryServer::run(&mut channel, &handler).await });

        // Send MsgDone without acquiring first.
        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();

        let result = handle.await.unwrap();
        assert!(
            result.is_ok(),
            "MsgDone in StIdle should exit Ok: {result:?}"
        );
    }

    /// Verify that MsgQuery before acquiring returns a StateViolation error.
    #[tokio::test]
    async fn query_without_acquire_returns_state_violation() {
        let (mut channel, _egress_rx, ingress_tx) = make_test_channel();
        let handler = MockQueryHandler;

        let handle =
            tokio::spawn(async move { LocalStateQueryServer::run(&mut channel, &handler).await });

        // Send MsgQuery without acquiring first.
        ingress_tx
            .send(Bytes::from(encode_block_query(0)))
            .await
            .unwrap();

        let result = handle.await.unwrap();
        assert!(
            matches!(
                result,
                Err(crate::error::ProtocolError::StateViolation { .. })
            ),
            "expected StateViolation for query without acquire, got: {result:?}"
        );
    }

    /// Verify that MsgRelease in StAcquired drops the acquired state.
    /// A subsequent MsgQuery (without re-acquiring) must fail with StateViolation.
    #[tokio::test]
    async fn release_clears_acquired_state() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let handler = MockQueryHandler;

        let handle =
            tokio::spawn(async move { LocalStateQueryServer::run(&mut channel, &handler).await });

        // Acquire.
        ingress_tx
            .send(Bytes::from(encode_acquire_volatile()))
            .await
            .unwrap();
        let _ = egress_rx.recv().await.unwrap(); // MsgAcquired

        // Release.
        ingress_tx
            .send(Bytes::from(encode_release()))
            .await
            .unwrap();

        // Attempt query without re-acquiring.
        ingress_tx
            .send(Bytes::from(encode_block_query(0)))
            .await
            .unwrap();

        let result = handle.await.unwrap();
        assert!(
            matches!(
                result,
                Err(crate::error::ProtocolError::StateViolation { .. })
            ),
            "expected StateViolation after release + query, got: {result:?}"
        );
    }

    /// Verify acquire of ImmutableTip ([10]) succeeds and sets acquired state.
    #[tokio::test]
    async fn acquire_immutable_tip_succeeds() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let handler = MockQueryHandler;

        let handle =
            tokio::spawn(async move { LocalStateQueryServer::run(&mut channel, &handler).await });

        // MsgAcquire ImmutableTip = [10]
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(1).expect("infallible");
        enc.u64(TAG_ACQUIRE_IMMUTABLE).expect("infallible");
        ingress_tx.send(Bytes::from(buf)).await.unwrap();

        // Should get MsgAcquired.
        let (_, _, resp) = egress_rx.recv().await.unwrap();
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        assert_eq!(
            dec.u64().unwrap(),
            TAG_ACQUIRED,
            "ImmutableTip acquire should return MsgAcquired"
        );

        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
        handle.await.unwrap().unwrap();
    }

    /// Verify acquire of a specific point that fails PointNotOnChain returns MsgFailure.
    #[tokio::test]
    async fn acquire_specific_point_not_on_chain_returns_failure() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let handler = MockQueryHandler; // slot > 1000 → PointNotOnChain

        let handle =
            tokio::spawn(async move { LocalStateQueryServer::run(&mut channel, &handler).await });

        // MsgAcquire specific point at slot 9999 (> 1000 → PointNotOnChain).
        // Point::Specific wire format (codec::encode_point): [slot, hash_bytes]
        let mut buf = Vec::new();
        {
            let mut enc = Encoder::new(&mut buf);
            enc.array(2).expect("infallible");
            enc.u64(TAG_ACQUIRE_SPECIFIC).expect("infallible");
            // Point::Specific(9999, hash) → [9999, hash_bytes]
            enc.array(2).expect("infallible");
            enc.u64(9999).expect("infallible");
            enc.bytes(&[0xFFu8; 32]).expect("infallible");
        }
        ingress_tx.send(Bytes::from(buf)).await.unwrap();

        // Should get MsgFailure.
        let (_, _, resp) = egress_rx.recv().await.unwrap();
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        let tag = dec.u64().unwrap();
        assert_eq!(
            tag, TAG_FAILURE,
            "out-of-chain point should return MsgFailure"
        );

        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
        handle.await.unwrap().unwrap();
    }

    /// Verify MsgReAcquire in StAcquired succeeds (replaces previous acquire).
    #[tokio::test]
    async fn reacquire_volatile_tip_succeeds() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let handler = MockQueryHandler;

        let handle =
            tokio::spawn(async move { LocalStateQueryServer::run(&mut channel, &handler).await });

        // First acquire.
        ingress_tx
            .send(Bytes::from(encode_acquire_volatile()))
            .await
            .unwrap();
        let _ = egress_rx.recv().await.unwrap(); // MsgAcquired

        // ReAcquire VolatileTip = [9].
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(1).expect("infallible");
        enc.u64(TAG_REACQUIRE_VOLATILE).expect("infallible");
        ingress_tx.send(Bytes::from(buf)).await.unwrap();

        // Should get MsgAcquired again.
        let (_, _, resp) = egress_rx.recv().await.unwrap();
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        assert_eq!(
            dec.u64().unwrap(),
            TAG_ACQUIRED,
            "ReAcquire should return MsgAcquired"
        );

        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
        handle.await.unwrap().unwrap();
    }

    /// Verify multiple queries in a single acquire session are all answered.
    #[tokio::test]
    async fn multiple_queries_in_one_acquire_session() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let handler = MockQueryHandler;

        let handle =
            tokio::spawn(async move { LocalStateQueryServer::run(&mut channel, &handler).await });

        ingress_tx
            .send(Bytes::from(encode_acquire_volatile()))
            .await
            .unwrap();
        let _ = egress_rx.recv().await.unwrap(); // MsgAcquired

        // Issue 3 queries.
        for shelley_tag in [0u64, 5, 14] {
            ingress_tx
                .send(Bytes::from(encode_block_query(shelley_tag)))
                .await
                .unwrap();
            let (_, _, result) = egress_rx.recv().await.unwrap();
            let mut dec = Decoder::new(&result);
            dec.array().unwrap();
            let result_tag = dec.u64().unwrap();
            assert_eq!(
                result_tag, TAG_RESULT,
                "query {shelley_tag} should get MsgResult"
            );
        }

        ingress_tx
            .send(Bytes::from(encode_release()))
            .await
            .unwrap();
        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
        handle.await.unwrap().unwrap();
    }

    /// Verify that an unexpected message tag returns an error.
    #[tokio::test]
    async fn unknown_message_tag_returns_error() {
        let (mut channel, _egress_rx, ingress_tx) = make_test_channel();
        let handler = MockQueryHandler;

        let handle =
            tokio::spawn(async move { LocalStateQueryServer::run(&mut channel, &handler).await });

        // Send a message with tag 99 (not a valid LSQ tag).
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(1).expect("infallible");
        enc.u64(99).expect("infallible");
        ingress_tx.send(Bytes::from(buf)).await.unwrap();

        let result = handle.await.unwrap();
        assert!(
            matches!(
                result,
                Err(crate::error::ProtocolError::InvalidMessage { .. })
            ),
            "unknown tag should return InvalidMessage, got: {result:?}"
        );
    }

    /// Verify acquire/query/release/acquire cycle works correctly.
    ///
    /// This exercises the full state machine: StIdle → StAcquiring → StAcquired →
    /// StQuerying → StAcquired → StIdle → StAcquiring → StAcquired → StDone.
    #[tokio::test]
    async fn acquire_query_release_reacquire_cycle() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let handler = MockQueryHandler;

        let handle =
            tokio::spawn(async move { LocalStateQueryServer::run(&mut channel, &handler).await });

        // First acquire.
        ingress_tx
            .send(Bytes::from(encode_acquire_volatile()))
            .await
            .unwrap();
        let _ = egress_rx.recv().await.unwrap(); // MsgAcquired

        // Query.
        ingress_tx
            .send(Bytes::from(encode_block_query(1)))
            .await
            .unwrap();
        let _ = egress_rx.recv().await.unwrap(); // MsgResult

        // Release.
        ingress_tx
            .send(Bytes::from(encode_release()))
            .await
            .unwrap();

        // Second acquire.
        ingress_tx
            .send(Bytes::from(encode_acquire_volatile()))
            .await
            .unwrap();
        let (_, _, resp) = egress_rx.recv().await.unwrap();
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        assert_eq!(
            dec.u64().unwrap(),
            TAG_ACQUIRED,
            "second acquire should succeed"
        );

        // Done.
        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
        handle.await.unwrap().unwrap();
    }

    // ── C11 test: oversized MsgQuery blob is rejected ─────────────────────────

    /// C11: a MsgQuery with more than `MAX_QUERY_CBOR_BYTES` (256 KiB) of query CBOR must
    /// disconnect the client.
    #[tokio::test]
    async fn c11_oversized_query_blob_rejected() {
        let (mut channel, _egress_rx, ingress_tx) = make_test_channel();
        let handler = MockQueryHandler;

        let handle =
            tokio::spawn(async move { LocalStateQueryServer::run(&mut channel, &handler).await });

        // First acquire so we can send MsgQuery.
        ingress_tx
            .send(Bytes::from(encode_acquire_volatile()))
            .await
            .unwrap();

        // Build MsgQuery with a 300,000-byte query blob (exceeds MAX_QUERY_CBOR_BYTES).
        let mut buf = Vec::new();
        {
            let mut enc = Encoder::new(&mut buf);
            enc.array(2).expect("infallible");
            enc.u64(TAG_QUERY).expect("infallible");
            // Write the padding as a CBOR byte-string.
            enc.bytes(&vec![0x00u8; 300_000]).expect("infallible");
        }
        ingress_tx.send(Bytes::from(buf)).await.unwrap();

        // Server should terminate with an InvalidMessage error (not panic).
        let result = handle.await.unwrap();
        assert!(
            matches!(
                result,
                Err(crate::error::ProtocolError::InvalidMessage { .. })
            ),
            "oversized query must return InvalidMessage, got: {result:?}"
        );
    }

    /// C1 server test: SpecificPoint at slot > 1000 returns MsgFailure PointNotOnChain.
    #[tokio::test]
    async fn c1_specific_point_not_on_chain_returns_failure() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let handler = MockQueryHandler; // rejects slot > 1000

        let handle =
            tokio::spawn(async move { LocalStateQueryServer::run(&mut channel, &handler).await });

        // MsgAcquire SpecificPoint at slot 2000 — MockQueryHandler returns PointNotOnChain.
        let mut buf = Vec::new();
        {
            let mut enc = Encoder::new(&mut buf);
            enc.array(2).expect("infallible");
            enc.u64(TAG_ACQUIRE_SPECIFIC).expect("infallible");
            // Point::Specific(2000, [0xAA; 32]) wire format: [2000, bytes(32)]
            enc.array(2).expect("infallible");
            enc.u64(2000).expect("infallible");
            enc.bytes(&[0xAAu8; 32]).expect("infallible");
        }
        ingress_tx.send(Bytes::from(buf)).await.unwrap();

        // MsgFailure = [2, 1]
        let (_, _, resp) = egress_rx.recv().await.unwrap();
        assert_eq!(resp[..], [0x82, 0x02, 0x01]);

        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
        handle.await.unwrap().unwrap();
    }

    /// The whole MsgFailure for both reasons, after MsgAcquire and after MsgReAcquire, as
    /// cardano-node's `codecLocalStateQuery` writes it. A client that decodes the reason as
    /// cardano-cli does ends the connection over any other form.
    #[tokio::test]
    async fn a_failed_acquire_is_answered_with_the_reason_as_an_integer() {
        fn at_slot(tag: u64, slot: u64) -> Bytes {
            let mut buf = Vec::new();
            let mut enc = Encoder::new(&mut buf);
            enc.array(2).expect("infallible");
            enc.u64(tag).expect("infallible");
            codec::encode_point(&mut enc, &codec::Point::Specific(slot, [0xAA; 32]));
            Bytes::from(buf)
        }

        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let handle = tokio::spawn(async move {
            LocalStateQueryServer::run(&mut channel, &MockQueryHandler).await
        });

        // MockQueryHandler has slot 1 too old, and slot 2000 not on its chain.
        for (slot, failure) in [(1, [0x82_u8, 0x02, 0x00]), (2000, [0x82, 0x02, 0x01])] {
            for (message, answer) in [
                (at_slot(TAG_ACQUIRE_SPECIFIC, slot), &failure[..]),
                (Bytes::from(encode_acquire_volatile()), &[0x81, 0x01][..]),
                (at_slot(TAG_REACQUIRE_SPECIFIC, slot), &failure[..]),
            ] {
                ingress_tx.send(message.clone()).await.unwrap();
                let (_, _, resp) = egress_rx.recv().await.unwrap();
                assert_eq!(resp[..], *answer, "slot {slot}, after {message:02x?}");
            }
        }

        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
        handle.await.unwrap().unwrap();
    }

    /// Verify acquire of SpecificPoint at Origin always succeeds.
    #[tokio::test]
    async fn acquire_specific_point_origin_succeeds() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let handler = MockQueryHandler;

        let handle =
            tokio::spawn(async move { LocalStateQueryServer::run(&mut channel, &handler).await });

        // MsgAcquire SpecificPoint at Origin.
        // Point::Origin wire format (codec::encode_point): []  (empty array, length 0)
        let mut buf = Vec::new();
        {
            let mut enc = Encoder::new(&mut buf);
            enc.array(2).expect("infallible");
            enc.u64(TAG_ACQUIRE_SPECIFIC).expect("infallible");
            // Point::Origin → [] (empty array)
            enc.array(0).expect("infallible");
        }
        ingress_tx.send(Bytes::from(buf)).await.unwrap();

        let (_, _, resp) = egress_rx.recv().await.unwrap();
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        assert_eq!(dec.u64().unwrap(), TAG_ACQUIRED);

        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
        handle.await.unwrap().unwrap();
    }

    // ── Issue #867: pinned-snapshot / torn-read tests ──────────────────────

    /// Regression for issue #867: two queries issued within the SAME
    /// acquisition must observe the SAME pinned state, even if the handler's
    /// live state is mutated between them (simulating a concurrent
    /// `update_state()` swap as new blocks are applied). Before the fix, each
    /// MsgQuery read live state directly, so the second query would see the
    /// post-swap value -- a torn read.
    #[tokio::test]
    async fn torn_read_regression_pinned_snapshot_survives_live_update() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let handler = std::sync::Arc::new(TornReadMockHandler::new(100));
        let handler_for_task = handler.clone();

        let handle = tokio::spawn(async move {
            LocalStateQueryServer::run(&mut channel, handler_for_task.as_ref()).await
        });

        // Acquire while live_tip == 100. The handle must pin 100.
        ingress_tx
            .send(Bytes::from(encode_acquire_volatile()))
            .await
            .unwrap();
        let _ = egress_rx.recv().await.unwrap(); // MsgAcquired

        // First query: expect the pinned value (100).
        ingress_tx
            .send(Bytes::from(encode_block_query(GET_PINNED_TIP_TAG)))
            .await
            .unwrap();
        let (_, _, result1) = egress_rx.recv().await.unwrap();
        let mut dec = Decoder::new(&result1);
        dec.array().unwrap();
        assert_eq!(dec.u64().unwrap(), TAG_RESULT);
        let pinned1 = dec.u64().unwrap();
        assert_eq!(pinned1, 100, "first query must see the pinned snapshot");

        // Simulate a live tip advance (e.g. a new block landing) BETWEEN the
        // two queries of this acquisition. A correctly pinned handler must
        // NOT observe this.
        handler.set_live_tip(999);

        // Second query: must STILL return 100, not 999.
        ingress_tx
            .send(Bytes::from(encode_block_query(GET_PINNED_TIP_TAG)))
            .await
            .unwrap();
        let (_, _, result2) = egress_rx.recv().await.unwrap();
        let mut dec = Decoder::new(&result2);
        dec.array().unwrap();
        assert_eq!(dec.u64().unwrap(), TAG_RESULT);
        let pinned2 = dec.u64().unwrap();
        assert_eq!(
            pinned2, 100,
            "second query in the same acquisition must still see the \
             ORIGINAL pinned snapshot (100), not the live tip that changed \
             mid-acquisition (999) -- a torn read"
        );

        ingress_tx
            .send(Bytes::from(encode_release()))
            .await
            .unwrap();
        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
        handle.await.unwrap().unwrap();
    }

    /// Regression for issue #880: MsgRelease sent from StIdle (before any
    /// successful acquire) must be rejected with a StateViolation, mirroring
    /// the existing MsgQuery-without-acquire rejection.
    #[tokio::test]
    async fn release_without_acquire_returns_state_violation() {
        let (mut channel, _egress_rx, ingress_tx) = make_test_channel();
        let handler = MockQueryHandler;

        let handle =
            tokio::spawn(async move { LocalStateQueryServer::run(&mut channel, &handler).await });

        // Send MsgRelease without acquiring first.
        ingress_tx
            .send(Bytes::from(encode_release()))
            .await
            .unwrap();

        let result = handle.await.unwrap();
        assert!(
            matches!(
                result,
                Err(crate::error::ProtocolError::StateViolation { .. })
            ),
            "expected StateViolation for release without acquire, got: {result:?}"
        );
    }

    /// A second MsgRelease immediately after a valid release (i.e. release
    /// while already released) must also be rejected -- StIdle is StIdle
    /// regardless of history.
    #[tokio::test]
    async fn double_release_returns_state_violation() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let handler = MockQueryHandler;

        let handle =
            tokio::spawn(async move { LocalStateQueryServer::run(&mut channel, &handler).await });

        ingress_tx
            .send(Bytes::from(encode_acquire_volatile()))
            .await
            .unwrap();
        let _ = egress_rx.recv().await.unwrap(); // MsgAcquired

        // First release: valid (StAcquired -> StIdle).
        ingress_tx
            .send(Bytes::from(encode_release()))
            .await
            .unwrap();

        // Second release: invalid (StIdle -> StIdle is not a legal MsgRelease).
        ingress_tx
            .send(Bytes::from(encode_release()))
            .await
            .unwrap();

        let result = handle.await.unwrap();
        assert!(
            matches!(
                result,
                Err(crate::error::ProtocolError::StateViolation { .. })
            ),
            "expected StateViolation for double release, got: {result:?}"
        );
    }
}
