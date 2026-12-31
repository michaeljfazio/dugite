//! Ingress task — reads multiplexed SDU segments from the bearer and dispatches them.
//!
//! Reads 8-byte SDU headers followed by payloads from the bearer, flips the direction
//! bit (remote's InitiatorDir → our ResponderDir), and dispatches payloads to the
//! appropriate per-protocol channel.
//!
//! ## Protocol ID 1
//! Protocol ID 1 is reserved in the Ouroboros spec and never used. A frame on this
//! protocol ID is treated as a protocol error and terminates the connection (A-011).
//!
//! ## Unknown protocol IDs
//! Any frame for a protocol ID not registered in the subscription table is treated
//! as a protocol error and terminates the connection (A-005). This matches Haskell's
//! `Ouroboros.Network.Mux.Ingress` which errors on unknown protocol IDs.
//!
//! ## Byte tracking
//! The ingress task tracks how many bytes are currently buffered per
//! `(protocol_id, direction)` channel using an `Arc<AtomicUsize>` counter shared
//! with the corresponding [`MuxChannel`] receiver. The receiver decrements the
//! counter as it consumes data, giving the ingress task an accurate view of queue
//! pressure. If the counter exceeds the configured per-channel limit, the ingress
//! task returns `IngressQueueOverrun` to disconnect the peer.

use bytes::Bytes;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

use crate::error::{BearerError, MuxError};
use crate::mux::segment::{decode_header, Direction, HEADER_SIZE};
use crate::protocol::PROTOCOL_HANDSHAKE;

/// An atomically swappable ingress sender.
///
/// Wraps `mpsc::Sender<Bytes>` in `Arc<Mutex<>>` so that `MuxHandle::resubscribe()`
/// can atomically install a fresh receiver while the `IngressTask` is still running.
/// When the ingress task tries `try_send` on a stale (closed) sender, it sees
/// `TrySendError::Closed` and continues the loop unchanged — the TCP connection
/// and mux task stay alive.
///
/// Used to implement Haskell's `deactivatePeerConnection` semantics: stop hot
/// mini-protocol tasks without closing TCP or the mux bearer.
pub type SwappableSender = Arc<Mutex<mpsc::Sender<Bytes>>>;

/// The most unread SDUs of one protocol, see [`ingress_channel_capacity`].
pub(crate) const MAX_UNREAD_SDUS: usize = 65_536;

/// How many SDUs the ingress channel of a protocol with this byte limit has room for: as many
/// as the limit admits, since each counts at least its header ([`queued_bytes`]). So bytes end
/// a connection, not SDUs, as in Haskell, whose queue has no limit on their number
/// (`queueIngress`, network-mux 1.2.0.0 `Mux/Types.hs` L302).
///
/// Above [`MAX_UNREAD_SDUS`] we differ. A queued SDU takes about 50 bytes besides its payload,
/// so a peer that sends 23 MB of unread tiny ones would cost several times that. Haskell
/// merges short chunks against it, we do not. The number only comes before the byte limit of
/// the BlockFetch client, and there only if the SDUs have less than 760 bytes on average. What
/// that client has in flight is far from it: two ranges of 2,000 blocks and 8 MiB each are at
/// most 4,000 SDUs for the blocks, 1,366 more for the long ones, and 4 for the batches.
///
/// The channel allocates as it fills.
pub(crate) fn ingress_channel_capacity(limit: usize) -> usize {
    (limit / HEADER_SIZE).clamp(1, MAX_UNREAD_SDUS)
}

/// Reserved protocol ID that is silently discarded on ingress.
const RESERVED_PROTOCOL_ID: u16 = 1;

/// What an SDU counts in an ingress queue: its payload and its header
/// (`len + msHeaderLength + blobLen`, network-mux 1.2.0.0 `Mux/Ingress.hs`
/// L140-161). The channel takes the same off when it reads the chunk.
pub(crate) const fn queued_bytes(payload_len: usize) -> usize {
    HEADER_SIZE + payload_len
}

/// Per-SDU read deadline matching Haskell's `sduTimeout` (30 seconds).
///
/// This timeout applies ONLY to in-progress SDU reads — NOT to idle waits.
/// Matching Haskell's two-phase bearer read design:
///
/// - **Phase 1:** wait for the first bytes of the next SDU with no timeout
///   (`recvAtMost WaitingOnNextHeader`), so mini-protocols can have long idle
///   periods.
///
/// - **Phase 2:** the rest of the SDU, header and payload, must follow within
///   `sduTimeout` (`withSDUTimeout (recvRem h0)`, network-mux 1.2.0.0
///   `Bearer/Socket.hs` L398-401).
///
/// The mux relies on KeepAlive (10-second pings) for TCP liveness detection,
/// NOT on SDU read timeouts. An idle connection is perfectly valid — it just
/// means no mini-protocol has data to send.
const SDU_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Per-protocol ingress channel registration.
pub(crate) struct IngressRoute {
    /// Swappable sender to deliver byte chunks to the protocol's MuxChannel.
    ///
    /// Wrapped in `Arc<Mutex<>>` so `MuxHandle::resubscribe()` can atomically
    /// install a fresh receiver without stopping the ingress task or closing TCP.
    pub tx: SwappableSender,
    /// Maximum bytes allowed in this channel's queue before overrun.
    pub limit: usize,
    /// Shared byte counter between this ingress route and the corresponding
    /// MuxChannel receiver. Incremented here when data is enqueued; decremented
    /// by MuxChannel::recv() as data is consumed. This gives an accurate measure
    /// of queue pressure without requiring channel introspection.
    pub bytes_in_flight: Arc<AtomicUsize>,
}

/// Ingress task state. Created by the [`Mux`] and run as a spawned tokio task.
pub struct IngressTask {
    /// Registered protocol channels, keyed by `(protocol_id, direction)`.
    routes: HashMap<(u16, Direction), IngressRoute>,
    /// Protocols that count as unknown all the same (`MuxHandle::unsubscribe`).
    unsubscribed: Arc<Mutex<HashSet<u16>>>,
}

impl IngressTask {
    /// Create a new ingress task with the given protocol routes.
    pub(crate) fn new(routes: HashMap<(u16, Direction), IngressRoute>) -> Self {
        Self {
            routes,
            unsubscribed: Arc::default(),
        }
    }

    pub(crate) fn without(mut self, unsubscribed: Arc<Mutex<HashSet<u16>>>) -> Self {
        self.unsubscribed = unsubscribed;
        self
    }

    /// Run the ingress loop. Reads SDU headers + payloads from the bearer and
    /// dispatches to registered protocol channels.
    ///
    /// The `read_fn` is called to read exact byte counts from the bearer.
    ///
    /// Returns `Ok(())` when the bearer ends between two SDUs (end of stream or reset).
    /// Returns `Err(MuxError)` on read errors or queue overruns.
    pub async fn run<R>(mut self, mut read_fn: R) -> Result<(), MuxError>
    where
        R: FnMut(
                usize,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<Vec<u8>, BearerError>> + Send>,
            > + Send,
    {
        loop {
            // Phase 1: wait for the first byte of the next SDU, with no
            // timeout. An idle connection is valid here (ChainSync at the tip,
            // the time between two pings): the time limits of the
            // mini-protocols and the idle timeout of the connection decide.
            let mut header_bytes = match read_fn(1).await {
                Ok(bytes) => bytes,
                Err(e @ (BearerError::EndOfStream | BearerError::ConnectionReset)) => {
                    tracing::debug!("mux ingress: the bearer has ended: {e}");
                    return Ok(());
                }
                Err(e) => {
                    // The caller of `Mux::run` logs the error; so below.
                    tracing::debug!("mux ingress: bearer read error: {e}");
                    return Err(MuxError::Bearer(e));
                }
            };

            // Phase 2: the rest of the SDU must follow within `sduTimeout`
            // (30 s), header and payload together.
            let deadline = tokio::time::Instant::now() + SDU_READ_TIMEOUT;
            header_bytes.extend(
                tokio::time::timeout_at(deadline, read_fn(HEADER_SIZE - 1))
                    .await
                    .map_err(|_| MuxError::SduReadTimeout)?
                    .map_err(MuxError::Bearer)?,
            );

            let header = decode_header(header_bytes[..8].try_into().expect("read exact 8 bytes"));

            // A-011 (security audit 2026-05-19): reject reserved protocol ID 1.
            // Per the Ouroboros mux spec, protocol ID 1 is permanently reserved and
            // must never carry data. A peer sending frames on it has violated the
            // protocol — treat as a fatal error rather than silently discarding,
            // matching Haskell's `error "unknown protocol"` in Ouroboros.Network.Mux.
            if header.protocol_id == RESERVED_PROTOCOL_ID {
                return Err(MuxError::InvalidHeader {
                    protocol_id: header.protocol_id,
                    payload_len: header.payload_length,
                });
            }

            // An SDU without a payload ends the connection, whatever its protocol: its
            // header does not decode ("short SDU", `decodeSDUHeader`, network-mux 1.2.0.0
            // `Mux/Codec.hs` L70-83). So no chunk in a channel is empty, and
            // `MuxChannel::wait_for_data` returns only once there are bytes.
            if header.payload_length == 0 {
                return Err(MuxError::InvalidHeader {
                    protocol_id: header.protocol_id,
                    payload_len: 0,
                });
            }

            let payload =
                tokio::time::timeout_at(deadline, read_fn(header.payload_length as usize))
                    .await
                    .map_err(|_| MuxError::SduReadTimeout)?
                    .map_err(MuxError::Bearer)?;

            // Flip direction: what the remote sent as InitiatorDir, we receive as ResponderDir
            let local_direction = header.direction.flip();
            let key = (header.protocol_id, local_direction);

            // Temporarily log ALL SDU routing at debug for duplex diagnostics.
            tracing::debug!(
                protocol_id = header.protocol_id,
                wire_direction = ?header.direction,
                local_direction = ?local_direction,
                payload_len = header.payload_length,
                "ingress: routing SDU"
            );

            // The channel of the handshake is dropped when that is over. Haskell runs the
            // handshake before the mux, which then does not know its protocol
            // (network-mux `Ingress.hs`, `demuxer`: `UnknownMiniProtocol`). (The other
            // protocols can start again on their route.)
            if header.protocol_id == PROTOCOL_HANDSHAKE {
                self.routes
                    .retain(|(id, _), r| *id != PROTOCOL_HANDSHAKE || !r.tx.lock().is_closed());
            }

            let unsubscribed = self.unsubscribed.lock().contains(&header.protocol_id);
            match self.routes.get_mut(&key).filter(|_| !unsubscribed) {
                Some(route) => {
                    let queued = queued_bytes(payload.len());

                    // Hold the SwappableSender lock across the ENTIRE
                    // counter-update + delivery critical section. This closes
                    // the #877 race with `MuxHandle::resubscribe()`, which resets
                    // `bytes_in_flight` to 0 and swaps the sender under the SAME
                    // lock: without mutual exclusion, resubscribe's `store(0)`
                    // could land between this `fetch_add` and the `try_send` that
                    // delivers the chunk to the freshly-installed receiver, so the
                    // consumer's later `fetch_sub` would underflow the counter to
                    // ~usize::MAX and trip a spurious IngressQueueOverrun.
                    //
                    // `parking_lot::Mutex` is non-poisoning and the lock is always
                    // brief — `fetch_add`/`fetch_sub`/`try_send` are all
                    // non-blocking. We must NOT use the blocking `.send().await`
                    // here: if a protocol's ingress channel is full (e.g. a
                    // ChainSync server blocked at tip while pipelined MsgRequestNext
                    // messages fill the buffer), a blocking send would stall the
                    // ENTIRE ingress task, starving every other protocol
                    // (KeepAlive, BlockFetch). This matches Haskell's network-mux
                    // demuxer which throws IngressQueueOverRun (fatal) rather than
                    // blocking.
                    let sender = route.tx.lock();

                    // `fetch_add` returns the value *before* addition, so the new
                    // total is `prev + queued`.
                    let prev = route.bytes_in_flight.fetch_add(queued, Ordering::Relaxed);
                    let new_total = prev + queued;

                    if new_total > route.limit {
                        // Revert the addition before returning the error so that
                        // the counter stays consistent if this route is somehow
                        // reused (though in practice the connection is torn down).
                        route.bytes_in_flight.fetch_sub(queued, Ordering::Relaxed);
                        return Err(MuxError::IngressQueueOverrun {
                            protocol_id: header.protocol_id,
                            bytes: new_total,
                            limit: route.limit,
                        });
                    }

                    // MuxChannel::recv() will decrement bytes_in_flight after
                    // consuming the chunk.
                    let send_result = sender.try_send(Bytes::from(payload));
                    match send_result {
                        Ok(()) => {} // delivered successfully
                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                            // More than `MAX_UNREAD_SDUS`.
                            route.bytes_in_flight.fetch_sub(queued, Ordering::Relaxed);
                            return Err(MuxError::IngressQueueOverrun {
                                protocol_id: header.protocol_id,
                                bytes: new_total,
                                limit: route.limit,
                            });
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                            // Receiver dropped (protocol shut down or resubscribe() in
                            // progress between old receiver drop and new sender install).
                            // Undo counter and continue — the mux and TCP stay alive;
                            // the next resubscribe() call will install a fresh sender.
                            route.bytes_in_flight.fetch_sub(queued, Ordering::Relaxed);
                        }
                    }
                }
                None => {
                    // A-005 (security audit 2026-05-19): terminate on any frame for a
                    // protocol ID not in our subscription table.
                    //
                    // Previous behaviour silently discarded the payload and continued,
                    // allowing an attacker to flood garbage frames on phantom protocol
                    // IDs (e.g. 0xFFFE) with no consequence: each frame consumed NIC
                    // bandwidth, CPU (decode + log), and debug-log I/O at full read speed.
                    //
                    // Haskell `Ouroboros.Network.Mux.Ingress` terminates the bearer on
                    // any unknown protocol ID. We match that behaviour.
                    tracing::debug!(
                        protocol_id = header.protocol_id,
                        direction = ?local_direction,
                        payload_len = header.payload_length,
                        "ingress: received data for unsubscribed protocol — terminating connection"
                    );
                    return Err(MuxError::UnknownProtocol(header.protocol_id));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wrap a plain `mpsc::Sender` in a `SwappableSender` for test `IngressRoute` construction.
    fn swappable(tx: mpsc::Sender<Bytes>) -> SwappableSender {
        Arc::new(Mutex::new(tx))
    }

    /// Build a raw SDU (header + payload) for testing.
    fn build_sdu(protocol_id: u16, direction: Direction, payload: &[u8]) -> Vec<u8> {
        use crate::mux::segment::encode_header;
        let header = crate::mux::segment::SduHeader {
            timestamp: 0,
            protocol_id,
            direction,
            payload_length: payload.len() as u16,
        };
        let mut buf = encode_header(&header).to_vec();
        buf.extend_from_slice(payload);
        buf
    }

    #[tokio::test]
    async fn dispatches_to_correct_channel() {
        let (tx2, mut rx2) = mpsc::channel(32);
        let (tx3, mut rx3) = mpsc::channel(32);

        let mut routes = HashMap::new();
        // Protocol 2, ResponderDir (after flip from InitiatorDir)
        routes.insert(
            (2, Direction::ResponderDir),
            IngressRoute {
                tx: swappable(tx2),
                limit: 65536,
                bytes_in_flight: Arc::new(AtomicUsize::new(0)),
            },
        );
        // Protocol 3, ResponderDir
        routes.insert(
            (3, Direction::ResponderDir),
            IngressRoute {
                tx: swappable(tx3),
                limit: 65536,
                bytes_in_flight: Arc::new(AtomicUsize::new(0)),
            },
        );

        let task = IngressTask::new(routes);

        // Build raw wire data: protocol 2 message + protocol 3 message + EOF
        let mut wire_data = Vec::new();
        wire_data.extend_from_slice(&build_sdu(2, Direction::InitiatorDir, &[0x82, 0x01, 0x02]));
        wire_data.extend_from_slice(&build_sdu(
            3,
            Direction::InitiatorDir,
            &[0x83, 0x01, 0x02, 0x03],
        ));

        let wire_data = std::sync::Arc::new(std::sync::Mutex::new(wire_data));
        let offset = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let wire_data_clone = wire_data.clone();
        let offset_clone = offset.clone();

        task.run(move |n: usize| {
            let wire_data = wire_data_clone.clone();
            let offset = offset_clone.clone();
            Box::pin(async move {
                let data = wire_data.lock().unwrap();
                let off = offset.load(std::sync::atomic::Ordering::SeqCst);
                if off + n > data.len() {
                    return Err(BearerError::ConnectionReset);
                }
                let result = data[off..off + n].to_vec();
                offset.store(off + n, std::sync::atomic::Ordering::SeqCst);
                Ok(result)
            })
        })
        .await
        .unwrap();

        // Verify protocol 2 received its message
        let chunk2 = rx2.recv().await.unwrap();
        assert_eq!(chunk2.as_ref(), &[0x82, 0x01, 0x02]);

        // Verify protocol 3 received its message
        let chunk3 = rx3.recv().await.unwrap();
        assert_eq!(chunk3.as_ref(), &[0x83, 0x01, 0x02, 0x03]);
    }

    /// A-011 (security audit 2026-05-19): reserved protocol ID 1 must terminate
    /// the connection, not be silently discarded.
    #[tokio::test]
    async fn reserved_protocol_id_terminates_connection() {
        let (tx2, _rx2) = mpsc::channel(32);

        let mut routes = HashMap::new();
        routes.insert(
            (2, Direction::ResponderDir),
            IngressRoute {
                tx: swappable(tx2),
                limit: 65536,
                bytes_in_flight: Arc::new(AtomicUsize::new(0)),
            },
        );

        let task = IngressTask::new(routes);

        // Reserved protocol 1 frame — must cause a fatal error.
        let wire_data = build_sdu(RESERVED_PROTOCOL_ID, Direction::InitiatorDir, &[0xFF, 0xFF]);
        let wire_data = std::sync::Arc::new(std::sync::Mutex::new(wire_data));
        let offset = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let wire_data_clone = wire_data.clone();
        let offset_clone = offset.clone();

        let result = task
            .run(move |n: usize| {
                let wire_data = wire_data_clone.clone();
                let offset = offset_clone.clone();
                Box::pin(async move {
                    let data = wire_data.lock().unwrap();
                    let off = offset.load(std::sync::atomic::Ordering::SeqCst);
                    if off + n > data.len() {
                        return Err(BearerError::ConnectionReset);
                    }
                    let result = data[off..off + n].to_vec();
                    offset.store(off + n, std::sync::atomic::Ordering::SeqCst);
                    Ok(result)
                })
            })
            .await;

        // Reserved protocol ID must produce InvalidHeader error.
        assert!(
            matches!(result, Err(MuxError::InvalidHeader { protocol_id: 1, .. })),
            "reserved protocol ID 1 must terminate with InvalidHeader, got: {result:?}"
        );
    }

    /// Verify that a stalled bearer during header wait blocks indefinitely.
    ///
    /// Matching Haskell's two-phase design: the header read has NO timeout.
    /// A bearer that never sends data blocks forever — liveness is handled
    /// by KeepAlive and OS TCP keepalive, not the mux SDU timeout.
    #[tokio::test(start_paused = true)]
    async fn idle_bearer_blocks_indefinitely_on_header() {
        let routes = HashMap::new();
        let task = IngressTask::new(routes);

        // read_fn that never resolves — simulates an idle connection.
        let result = tokio::time::timeout(
            Duration::from_secs(120),
            task.run(|_n: usize| Box::pin(std::future::pending::<Result<Vec<u8>, BearerError>>())),
        )
        .await;

        // The ingress task should NOT have completed — it blocks forever
        // waiting for the next SDU header (matching Haskell behavior).
        assert!(
            result.is_err(),
            "expected timeout (ingress should block), got: {result:?}"
        );
    }

    /// Verify that ingress gracefully handles EOF on header read (connection closed cleanly).
    #[tokio::test]
    async fn clean_eof_on_header_returns_ok() {
        for reset in [false, true] {
            let task = IngressTask::new(HashMap::new());
            let result = task
                .run(move |_n: usize| {
                    Box::pin(async move {
                        Err(if reset {
                            BearerError::ConnectionReset
                        } else {
                            BearerError::EndOfStream
                        })
                    })
                })
                .await;
            assert!(result.is_ok(), "reset: {reset}: {result:?}");
        }
    }

    /// Verify direction flip: remote InitiatorDir → local ResponderDir routing.
    #[tokio::test]
    async fn direction_flip_routes_to_correct_channel() {
        // Subscribe (5, ResponderDir) — that's what we should see after flipping
        // the remote's (5, InitiatorDir).
        let (tx, mut rx) = mpsc::channel(32);
        let mut routes = HashMap::new();
        routes.insert(
            (5, Direction::ResponderDir),
            IngressRoute {
                tx: swappable(tx),
                limit: 65536,
                bytes_in_flight: Arc::new(AtomicUsize::new(0)),
            },
        );

        let task = IngressTask::new(routes);

        // Remote sends on protocol 5 with InitiatorDir → wire shows InitiatorDir.
        let wire = std::sync::Arc::new(std::sync::Mutex::new(build_sdu(
            5,
            Direction::InitiatorDir,
            &[0x01],
        )));
        let offset = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wire2 = wire.clone();
        let off2 = offset.clone();
        task.run(move |n: usize| {
            let w = wire2.clone();
            let o = off2.clone();
            Box::pin(async move {
                let data = w.lock().unwrap();
                let off = o.load(std::sync::atomic::Ordering::SeqCst);
                if off + n > data.len() {
                    return Err(BearerError::ConnectionReset);
                }
                let r = data[off..off + n].to_vec();
                o.store(off + n, std::sync::atomic::Ordering::SeqCst);
                Ok(r)
            })
        })
        .await
        .unwrap();

        let chunk = rx.recv().await.unwrap();
        assert_eq!(chunk.as_ref(), &[0x01]);
    }

    /// Verify direction flip: remote ResponderDir → local InitiatorDir routing.
    #[tokio::test]
    async fn direction_flip_responder_to_initiator() {
        let (tx, mut rx) = mpsc::channel(32);
        let mut routes = HashMap::new();
        routes.insert(
            (5, Direction::InitiatorDir),
            IngressRoute {
                tx: swappable(tx),
                limit: 65536,
                bytes_in_flight: Arc::new(AtomicUsize::new(0)),
            },
        );

        let task = IngressTask::new(routes);

        let wire = build_sdu(5, Direction::ResponderDir, &[0x02, 0x03]);
        let wire = std::sync::Arc::new(std::sync::Mutex::new(wire));
        let offset = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wire2 = wire.clone();
        let off2 = offset.clone();
        task.run(move |n: usize| {
            let w = wire2.clone();
            let o = off2.clone();
            Box::pin(async move {
                let data = w.lock().unwrap();
                let off = o.load(std::sync::atomic::Ordering::SeqCst);
                if off + n > data.len() {
                    return Err(BearerError::ConnectionReset);
                }
                let r = data[off..off + n].to_vec();
                o.store(off + n, std::sync::atomic::Ordering::SeqCst);
                Ok(r)
            })
        })
        .await
        .unwrap();

        let chunk = rx.recv().await.unwrap();
        assert_eq!(chunk.as_ref(), &[0x02, 0x03]);
    }

    /// Verify that an unknown protocol ID terminates the connection (A-005).
    ///
    /// Haskell `Ouroboros.Network.Mux.Ingress` terminates the bearer on any
    /// unknown protocol ID. Silently discarding would allow attackers to flood
    /// garbage frames at full read speed with no consequence.
    #[tokio::test]
    async fn unknown_protocol_terminates_connection() {
        // No routes registered. Protocol 99 must return UnknownProtocol error.
        let routes = HashMap::new();
        let task = IngressTask::new(routes);

        let wire = build_sdu(99, Direction::InitiatorDir, &[0xDE, 0xAD]);
        let wire = std::sync::Arc::new(std::sync::Mutex::new(wire));
        let offset = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wire2 = wire.clone();
        let off2 = offset.clone();
        let result = task
            .run(move |n: usize| {
                let w = wire2.clone();
                let o = off2.clone();
                Box::pin(async move {
                    let data = w.lock().unwrap();
                    let off = o.load(std::sync::atomic::Ordering::SeqCst);
                    if off + n > data.len() {
                        return Err(BearerError::ConnectionReset);
                    }
                    let r = data[off..off + n].to_vec();
                    o.store(off + n, std::sync::atomic::Ordering::SeqCst);
                    Ok(r)
                })
            })
            .await;

        // A-005: unknown protocol must be a fatal error (UnknownProtocol).
        assert!(
            matches!(result, Err(MuxError::UnknownProtocol(99))),
            "unknown protocol must terminate with UnknownProtocol(99), got: {result:?}"
        );
    }

    /// A handshake frame after the handshake's channel is gone. Any other protocol's
    /// channel may come back.
    #[tokio::test]
    async fn a_handshake_frame_after_the_handshake_terminates_the_connection() {
        for (protocol, ends) in [(PROTOCOL_HANDSHAKE, true), (8, false)] {
            let payload = &[0x80];
            let (tx, rx) = mpsc::channel(32);
            drop(rx);
            let route = IngressRoute {
                tx: swappable(tx),
                limit: 65536,
                bytes_in_flight: Arc::new(AtomicUsize::new(0)),
            };
            let routes = HashMap::from([((protocol, Direction::ResponderDir), route)]);
            let mut wire =
                std::io::Cursor::new(build_sdu(protocol, Direction::InitiatorDir, payload));
            let result = IngressTask::new(routes)
                .run(move |n: usize| {
                    let mut buf = vec![0; n];
                    let read = std::io::Read::read_exact(&mut wire, &mut buf);
                    Box::pin(
                        async move { read.map(|()| buf).map_err(|_| BearerError::ConnectionReset) },
                    )
                })
                .await;
            match result {
                Err(MuxError::UnknownProtocol(PROTOCOL_HANDSHAKE)) if ends => {}
                Ok(()) if !ends => {}
                other => panic!("protocol {protocol}: {other:?}"),
            }
        }
    }

    /// A peer below NodeToNodeV_16 that sends on LeiosNotify.
    #[tokio::test]
    async fn a_frame_of_a_protocol_that_the_version_lacks_terminates_the_connection() {
        for lacks in [false, true] {
            let (tx, mut rx) = mpsc::channel(32);
            let route = IngressRoute {
                tx: swappable(tx),
                limit: 65536,
                bytes_in_flight: Arc::new(AtomicUsize::new(0)),
            };
            let routes = HashMap::from([((18, Direction::ResponderDir), route)]);
            let unsubscribed = Arc::new(Mutex::new(HashSet::from([if lacks { 18 } else { 19 }])));
            let mut wire = std::io::Cursor::new(build_sdu(18, Direction::InitiatorDir, &[0x80]));
            let task = IngressTask::new(routes).without(unsubscribed);
            let result = task.run(move |n: usize| {
                let mut buf = vec![0; n];
                let read = std::io::Read::read_exact(&mut wire, &mut buf);
                let read = read.map(|()| buf).map_err(|_| BearerError::ConnectionReset);
                Box::pin(async move { read })
            });
            match result.await {
                Err(MuxError::UnknownProtocol(18)) if lacks => {}
                Ok(()) if !lacks => assert!(rx.try_recv().is_ok()),
                other => panic!("{lacks}: {other:?}"),
            }
        }
    }

    /// Verify that an overrun (bytes exceed channel limit) returns IngressQueueOverrun.
    #[tokio::test]
    async fn ingress_queue_overrun_returned_when_limit_exceeded() {
        let (tx, _rx) = mpsc::channel(32);
        let mut routes = HashMap::new();
        routes.insert(
            (2, Direction::ResponderDir),
            IngressRoute {
                tx: swappable(tx),
                limit: 2, // very small limit: 2 bytes
                bytes_in_flight: Arc::new(AtomicUsize::new(0)),
            },
        );

        let task = IngressTask::new(routes);

        // Send a 10-byte payload — exceeds the 2-byte limit.
        let wire = build_sdu(2, Direction::InitiatorDir, &[0u8; 10]);
        let wire = std::sync::Arc::new(std::sync::Mutex::new(wire));
        let offset = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wire2 = wire.clone();
        let off2 = offset.clone();
        let result = task
            .run(move |n: usize| {
                let w = wire2.clone();
                let o = off2.clone();
                Box::pin(async move {
                    let data = w.lock().unwrap();
                    let off = o.load(std::sync::atomic::Ordering::SeqCst);
                    if off + n > data.len() {
                        return Err(BearerError::ConnectionReset);
                    }
                    let r = data[off..off + n].to_vec();
                    o.store(off + n, std::sync::atomic::Ordering::SeqCst);
                    Ok(r)
                })
            })
            .await;

        assert!(
            matches!(
                result,
                Err(MuxError::IngressQueueOverrun { protocol_id: 2, .. })
            ),
            "expected IngressQueueOverrun for protocol 2, got: {result:?}"
        );
    }

    /// A-011: reserved protocol 1 with zero-length payload also terminates the connection.
    /// The payload length being zero doesn't change the protocol violation.
    #[tokio::test]
    async fn reserved_protocol_id_zero_length_also_terminates() {
        let (tx2, _rx2) = mpsc::channel(32);
        let mut routes = HashMap::new();
        routes.insert(
            (2, Direction::ResponderDir),
            IngressRoute {
                tx: swappable(tx2),
                limit: 65536,
                bytes_in_flight: Arc::new(AtomicUsize::new(0)),
            },
        );

        let task = IngressTask::new(routes);

        // Zero-length payload for reserved protocol 1.
        let wire = build_sdu(RESERVED_PROTOCOL_ID, Direction::InitiatorDir, &[]);
        let wire = std::sync::Arc::new(std::sync::Mutex::new(wire));
        let offset = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wire2 = wire.clone();
        let off2 = offset.clone();
        let result = task
            .run(move |n: usize| {
                let w = wire2.clone();
                let o = off2.clone();
                Box::pin(async move {
                    let data = w.lock().unwrap();
                    let off = o.load(std::sync::atomic::Ordering::SeqCst);
                    if off + n > data.len() {
                        return Err(BearerError::ConnectionReset);
                    }
                    let r = data[off..off + n].to_vec();
                    o.store(off + n, std::sync::atomic::Ordering::SeqCst);
                    Ok(r)
                })
            })
            .await;

        // Even zero-length reserved-ID frame must produce InvalidHeader.
        assert!(
            matches!(result, Err(MuxError::InvalidHeader { protocol_id: 1, .. })),
            "zero-length reserved-ID frame must terminate, got: {result:?}"
        );
    }

    /// Verify bytes_in_flight counter is correctly incremented for delivered payloads.
    #[tokio::test]
    async fn bytes_in_flight_counter_incremented_on_delivery() {
        let (tx, mut rx) = mpsc::channel(32);
        let bytes_in_flight = Arc::new(AtomicUsize::new(0));
        let mut routes = HashMap::new();
        routes.insert(
            (2, Direction::ResponderDir),
            IngressRoute {
                tx: swappable(tx),
                limit: 65536,
                bytes_in_flight: bytes_in_flight.clone(),
            },
        );

        let task = IngressTask::new(routes);

        let payload = vec![0x01, 0x02, 0x03, 0x04, 0x05]; // 5 bytes
        let wire = build_sdu(2, Direction::InitiatorDir, &payload);
        let wire = std::sync::Arc::new(std::sync::Mutex::new(wire));
        let offset = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wire2 = wire.clone();
        let off2 = offset.clone();
        task.run(move |n: usize| {
            let w = wire2.clone();
            let o = off2.clone();
            Box::pin(async move {
                let data = w.lock().unwrap();
                let off = o.load(std::sync::atomic::Ordering::SeqCst);
                if off + n > data.len() {
                    return Err(BearerError::ConnectionReset);
                }
                let r = data[off..off + n].to_vec();
                o.store(off + n, std::sync::atomic::Ordering::SeqCst);
                Ok(r)
            })
        })
        .await
        .unwrap();

        // The 5 bytes in the channel, not yet consumed by the receiver, and the
        // 8 of their SDU header.
        assert_eq!(
            bytes_in_flight.load(std::sync::atomic::Ordering::Relaxed),
            13,
            "bytes_in_flight should equal header and payload after delivery"
        );

        // Consuming the chunk decrements bytes_in_flight via MuxChannel::recv(),
        // but here we drive it manually via the raw mpsc receiver — so counter
        // stays at 13 until a MuxChannel consumer calls fetch_sub.
        let chunk = rx.recv().await.unwrap();
        assert_eq!(chunk.len(), 5);
    }

    /// Verify that multiple sequential SDUs for the same protocol are all delivered
    /// in order.
    #[tokio::test]
    async fn multiple_sdus_same_protocol_delivered_in_order() {
        let (tx, mut rx) = mpsc::channel(32);
        let mut routes = HashMap::new();
        routes.insert(
            (2, Direction::ResponderDir),
            IngressRoute {
                tx: swappable(tx),
                limit: 65536,
                bytes_in_flight: Arc::new(AtomicUsize::new(0)),
            },
        );

        let task = IngressTask::new(routes);

        let mut wire = Vec::new();
        for i in 0u8..5 {
            wire.extend_from_slice(&build_sdu(2, Direction::InitiatorDir, &[i]));
        }

        let wire = std::sync::Arc::new(std::sync::Mutex::new(wire));
        let offset = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wire2 = wire.clone();
        let off2 = offset.clone();
        task.run(move |n: usize| {
            let w = wire2.clone();
            let o = off2.clone();
            Box::pin(async move {
                let data = w.lock().unwrap();
                let off = o.load(std::sync::atomic::Ordering::SeqCst);
                if off + n > data.len() {
                    return Err(BearerError::ConnectionReset);
                }
                let r = data[off..off + n].to_vec();
                o.store(off + n, std::sync::atomic::Ordering::SeqCst);
                Ok(r)
            })
        })
        .await
        .unwrap();

        for i in 0u8..5 {
            let chunk = rx.recv().await.unwrap();
            assert_eq!(chunk.as_ref(), &[i], "SDU {i} delivered out of order");
        }
    }

    /// Verify that a stalled payload (header arrived, payload stalled)
    /// triggers SduReadTimeout.
    #[tokio::test(start_paused = true)]
    async fn sdu_read_timeout_on_stalled_payload() {
        use std::sync::atomic::AtomicUsize;

        let (tx2, _rx2) = mpsc::channel(32);
        let mut routes = HashMap::new();
        routes.insert(
            (2, Direction::ResponderDir),
            IngressRoute {
                tx: swappable(tx2),
                limit: 65536,
                bytes_in_flight: Arc::new(AtomicUsize::new(0)),
            },
        );

        let task = IngressTask::new(routes);

        // The bearer has a header for a payload of 100 bytes, and then stalls.
        let mut wire = crate::mux::segment::encode_header(&crate::mux::segment::SduHeader {
            timestamp: 0,
            protocol_id: 2,
            direction: Direction::InitiatorDir,
            payload_length: 100,
        })
        .to_vec();
        let result = task
            .run(move |n: usize| {
                let data = (n <= wire.len()).then(|| wire.drain(..n).collect::<Vec<u8>>());
                Box::pin(async move {
                    match data {
                        Some(data) => Ok(data),
                        None => std::future::pending().await,
                    }
                })
            })
            .await;

        // Should timeout on the payload read after SDU_READ_TIMEOUT (30s).
        assert!(
            matches!(result, Err(MuxError::SduReadTimeout)),
            "expected SduReadTimeout on stalled payload, got: {result:?}"
        );
    }

    /// A header must be complete 30 s after its first byte: `withSDUTimeout
    /// (recvRem h0)` (network-mux 1.2.0.0 `Bearer/Socket.hs` L398-401).
    #[tokio::test]
    async fn a_header_begun_and_never_finished_is_given_30_seconds() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (peer, accepted) = tokio::join!(
            tokio::net::TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        let mut peer = peer.unwrap();
        let mut mux =
            crate::mux::Mux::new(crate::TcpBearer::new(accepted.unwrap().0).unwrap(), false);
        let _channel = mux.subscribe(2, Direction::ResponderDir, 65536);
        let mux = tokio::spawn(mux.run());
        peer.write_all(&[0, 0, 0]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        tokio::time::pause();
        let start = tokio::time::Instant::now();
        let end = tokio::time::timeout(Duration::from_secs(600), mux)
            .await
            .expect("the mux waits forever for the rest of the header");
        assert!(end.unwrap().is_err());
        assert!((29..=31).contains(&start.elapsed().as_secs()));
    }
}
