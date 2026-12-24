//! Per-protocol multiplexer channel.
//!
//! A [`MuxChannel`] is the typed handle that a mini-protocol (e.g., ChainSync, BlockFetch)
//! uses to send and receive CBOR messages through the multiplexer. Each channel is bound
//! to a specific `(protocol_id, direction)` pair.
//!
//! ## Send path
//! `send()` writes a complete CBOR message to the egress queue via a bounded `mpsc` channel.
//! The egress task then segments it into SDU-sized chunks for the bearer.
//!
//! ## Receive path
//! `recv()` reads byte chunks delivered by the ingress task and accumulates them in an
//! internal buffer. It uses [`CborBoundary`] to detect when a complete
//! CBOR message has been assembled, then returns the complete message bytes.

use bytes::Bytes;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

use crate::codec::CborBoundary;
use crate::error::MuxError;
use crate::handshake::MAX_HANDSHAKE_DEPTH;
use crate::mux::ingress::queued_bytes;
use crate::mux::segment::Direction;
use crate::protocol::PROTOCOL_HANDSHAKE;

/// Capacity of the egress send channel in messages, not bytes, per protocol: the
/// protocols of a connection share one channel of eight times this (`Mux::new`), and
/// one of them alone can fill all of it.
pub const EGRESS_CHANNEL_CAPACITY: usize = 32;

/// Per-protocol multiplexer channel handle.
///
/// Provides `send()` and `recv()` for a specific `(protocol_id, direction)` pair.
/// The protocol layer uses this to exchange CBOR messages through the mux.
pub struct MuxChannel {
    /// Protocol number this channel is bound to.
    pub(crate) protocol_id: u16,
    /// Direction this channel operates in.
    pub(crate) direction: Direction,
    /// Sender to egress task: (protocol_id, direction, message_bytes).
    pub(crate) egress_tx: mpsc::Sender<(u16, Direction, Bytes)>,
    /// Receiver from ingress task: raw byte chunks.
    pub(crate) ingress_rx: mpsc::Receiver<Bytes>,
    /// Reassembly buffer — accumulates byte chunks until a complete CBOR message is detected.
    reassembly_buf: Vec<u8>,
    /// How far the walk to the end of the message at its start has got.
    boundary: CborBoundary,
    /// The longest message [`Self::recv`] takes (prevents unbounded growth from malformed data).
    ingress_limit: usize,
    /// Shared byte-in-flight counter with the paired [`IngressRoute`]. This channel
    /// decrements the counter whenever it consumes a chunk from `ingress_rx`, giving
    /// the ingress task an accurate measure of queue pressure and preventing false
    /// `IngressQueueOverrun` disconnections under burst traffic.
    bytes_in_flight: Arc<AtomicUsize>,
    /// Where this channel goes when it is dropped, see [`Self::lend`].
    owner: Option<oneshot::Sender<MuxChannel>>,
}

/// The walk for the next message of a protocol. That of the handshake goes deeper.
fn new_walk(protocol_id: u16) -> CborBoundary {
    if protocol_id == PROTOCOL_HANDSHAKE {
        CborBoundary::with_max_depth(MAX_HANDSHAKE_DEPTH)
    } else {
        CborBoundary::default()
    }
}

/// Returns a lent channel to its owner.
impl Drop for MuxChannel {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() {
            let _ = owner.send(Self {
                protocol_id: self.protocol_id,
                direction: self.direction,
                egress_tx: self.egress_tx.clone(),
                ingress_rx: std::mem::replace(&mut self.ingress_rx, mpsc::channel(1).1),
                reassembly_buf: std::mem::take(&mut self.reassembly_buf),
                boundary: std::mem::take(&mut self.boundary),
                ingress_limit: self.ingress_limit,
                bytes_in_flight: Arc::clone(&self.bytes_in_flight),
                owner: None,
            });
        }
    }
}

impl MuxChannel {
    /// Create a new mux channel.
    ///
    /// - `protocol_id`: the Ouroboros protocol number
    /// - `direction`: InitiatorDir or ResponderDir
    /// - `egress_tx`: sender to the shared egress queue
    /// - `ingress_rx`: receiver for byte chunks from the ingress demuxer
    /// - `ingress_limit`: maximum reassembly buffer size in bytes
    /// - `bytes_in_flight`: shared byte counter shared with the corresponding
    ///   [`IngressRoute`]; decremented here as chunks are consumed
    pub fn new(
        protocol_id: u16,
        direction: Direction,
        egress_tx: mpsc::Sender<(u16, Direction, Bytes)>,
        ingress_rx: mpsc::Receiver<Bytes>,
        ingress_limit: usize,
        bytes_in_flight: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            protocol_id,
            direction,
            egress_tx,
            ingress_rx,
            reassembly_buf: Vec::new(),
            boundary: new_walk(protocol_id),
            ingress_limit,
            bytes_in_flight,
            owner: None,
        }
    }

    /// The channel for one run of a mini-protocol, and where to get it back
    /// once the run has dropped it. What the run has not read is still in it,
    /// also what came with its last message, for the next run
    /// (`pushBackIngressQueue`, network-mux 1.2.0.0 `Mux.hs` L390-394).
    pub fn lend(mut self) -> (Self, oneshot::Receiver<Self>) {
        let (owner, returned) = oneshot::channel();
        self.owner = Some(owner);
        (self, returned)
    }

    /// Send a complete CBOR message through the multiplexer.
    ///
    /// The message is enqueued to the egress task, which will segment it into
    /// SDU-sized chunks and write them to the bearer. This may block if the
    /// egress channel is full (back-pressure from slow bearer writes).
    ///
    /// An empty message is an error: it would go out as an SDU without payload,
    /// and the peer ends the connection for one (`decodeSDUHeader`, network-mux
    /// 1.2.0.0 `Mux/Codec.hs` L70-83).
    pub async fn send(&self, msg: Vec<u8>) -> Result<(), MuxError> {
        self.send_bytes(Bytes::from(msg)).await
    }

    /// As [`Self::send`]. `msg` is dropped once the egress task has cut its last byte
    /// into an SDU, or when the connection ends.
    pub(crate) async fn send_bytes(&self, msg: Bytes) -> Result<(), MuxError> {
        if msg.is_empty() {
            return Err(MuxError::InvalidHeader {
                protocol_id: self.protocol_id,
                payload_len: 0,
            });
        }
        self.egress_tx
            .send((self.protocol_id, self.direction, msg))
            .await
            .map_err(|_| MuxError::ChannelClosed)
    }

    /// As [`Self::send`], and wait until the message has left for the wire: what any
    /// protocol sends after that is behind it. [`Self::send`] does not give an order
    /// between protocols, since the egress task has a queue for each and goes round
    /// them. The guarantee is `batch_buf.extend_from_slice(&data[..chunk_len])` in
    /// `EgressTask::run`: the SDUs go out in the order in which they are put into that
    /// buffer, and `data` is dropped only after its last byte is in there. Also returns,
    /// with `Ok`, when the connection ends meanwhile.
    pub async fn send_and_wait(&self, msg: Vec<u8>) -> Result<(), MuxError> {
        struct Message(Vec<u8>, #[allow(dead_code)] oneshot::Sender<()>);
        impl AsRef<[u8]> for Message {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }
        let (held, dropped) = oneshot::channel();
        self.send_bytes(Bytes::from_owner(Message(msg, held)))
            .await?;
        // Nothing is sent on it: it ends with the message.
        let _ = dropped.await;
        Ok(())
    }

    /// Wait until the peer has sent something on this channel, and keep it for
    /// [`Self::recv`]: the moment network-mux starts a `StartOnDemand`
    /// responder. Cancel-safe.
    pub async fn wait_for_data(&mut self) -> Result<(), MuxError> {
        if self.reassembly_buf.is_empty() {
            self.read_chunk().await?;
        }
        Ok(())
    }

    /// Whether the peer has sent something that no message read so far holds.
    pub fn has_unread(&self) -> bool {
        !self.reassembly_buf.is_empty() || !self.ingress_rx.is_empty()
    }

    /// Wait until the connection is closed. What the peer has sent stays unread.
    /// Cancel-safe.
    pub async fn closed(&self) {
        self.egress_tx.closed().await;
    }

    /// Append a chunk from ingress to the reassembly buffer.
    fn append(&mut self, chunk: &[u8]) {
        // The chunk has left the queue, and the SDU header counted with it.
        self.bytes_in_flight
            .fetch_sub(queued_bytes(chunk.len()), Ordering::Relaxed);
        self.reassembly_buf.extend_from_slice(chunk);
    }

    /// Append the next chunk from ingress to the reassembly buffer.
    async fn read_chunk(&mut self) -> Result<(), MuxError> {
        let chunk = self.ingress_rx.recv().await.ok_or(MuxError::BearerClosed)?;
        self.append(&chunk);
        Ok(())
    }

    /// The next message, if all of it is in the reassembly buffer. One that is longer
    /// than `limit`, complete or not, is what `too_long` makes of its length so far.
    ///
    /// A malformed one is an error as soon as that is known, as in Haskell, whose driver
    /// decodes the bytes while they come and throws the `DecodeFail` (`runDecoderWithChannel`
    /// and `runDecoderWithLimit`, ouroboros-network 2.1.1.0 `Driver/Simple.hs` and
    /// `Driver/Limits.hs`). Nothing the peer sends after it could complete it.
    fn take_message(
        &mut self,
        limit: usize,
        too_long: fn(&Self, usize, usize) -> MuxError,
    ) -> Result<Option<Vec<u8>>, MuxError> {
        let complete = self.boundary.find_end(&self.reassembly_buf);
        if let Some(reason) = self.boundary.malformed() {
            return Err(MuxError::MalformedMessage {
                protocol_id: self.protocol_id,
                reason: reason.to_string(),
            });
        }
        let bytes = complete.unwrap_or(self.reassembly_buf.len());
        if bytes > limit {
            return Err(too_long(self, bytes, limit));
        }
        Ok(complete.map(|end| {
            self.boundary = new_walk(self.protocol_id);
            self.reassembly_buf.drain(..end).collect()
        }))
    }

    fn overrun(&self, bytes: usize, limit: usize) -> MuxError {
        MuxError::IngressQueueOverrun {
            protocol_id: self.protocol_id,
            bytes,
            limit,
        }
    }

    fn too_long(&self, bytes: usize, limit: usize) -> MuxError {
        MuxError::MessageTooLong {
            protocol_id: self.protocol_id,
            bytes,
            limit,
        }
    }

    /// Receive a complete CBOR message from the multiplexer.
    ///
    /// Blocks until a complete CBOR data item has been assembled from ingress
    /// byte chunks. Uses CBOR boundary detection to handle messages that span
    /// multiple SDU segments.
    ///
    /// For the protocols whose states have no byte limit (N2C): the ingress
    /// limit bounds the message. The N2N protocols use [`Self::recv_at_most`].
    ///
    /// Returns `MuxError::BearerClosed` if the ingress channel is closed (connection gone).
    /// Returns `MuxError::IngressQueueOverrun` if the message exceeds the ingress limit,
    /// and `MuxError::MalformedMessage` if it is no CBOR.
    pub async fn recv(&mut self) -> Result<Vec<u8>, MuxError> {
        loop {
            match self.take_message(self.ingress_limit, Self::overrun)? {
                Some(message) => return Ok(message),
                None => self.read_chunk().await?,
            }
        }
    }

    /// As [`Self::recv`], for a message of at most `limit` bytes, the byte limit
    /// of the state it comes in. A longer one is an error as soon as more than
    /// that has come, also if it is not complete (`runDecoderWithLimit`,
    /// ouroboros-network 2.1.1.0 `Driver/Limits.hs`). The ingress limit does not
    /// bound it: that is for what has come and is not read yet.
    pub async fn recv_at_most(&mut self, limit: usize) -> Result<Vec<u8>, MuxError> {
        loop {
            match self.take_message(limit, Self::too_long)? {
                Some(message) => return Ok(message),
                None => self.read_chunk().await?,
            }
        }
    }

    /// As [`Self::recv_at_most`], without waiting: `Ok(None)` if no complete
    /// message has come yet.
    ///
    /// Reads no further than the end of the message, so that what the peer sends
    /// beyond it still counts towards the ingress limit.
    ///
    /// Used by TxSubmission2 for non-blocking tx ID polling.
    pub fn try_recv_at_most(&mut self, limit: usize) -> Result<Option<Vec<u8>>, MuxError> {
        loop {
            if let Some(message) = self.take_message(limit, Self::too_long)? {
                return Ok(Some(message));
            }
            match self.ingress_rx.try_recv() {
                Ok(chunk) => self.append(&chunk),
                Err(mpsc::error::TryRecvError::Empty) => return Ok(None),
                Err(mpsc::error::TryRecvError::Disconnected) => return Err(MuxError::BearerClosed),
            }
        }
    }

    /// Get the protocol ID this channel is bound to.
    pub fn protocol_id(&self) -> u16 {
        self.protocol_id
    }

    /// Get the direction this channel operates in.
    pub fn direction(&self) -> Direction {
        self.direction
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn send_and_recv_single_message() {
        let (egress_tx, mut egress_rx) = mpsc::channel(32);
        let (ingress_tx, ingress_rx) = mpsc::channel(32);

        let mut channel = MuxChannel::new(
            2,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            65536,
            Arc::new(AtomicUsize::new(0)),
        );

        // Send a message
        let msg = vec![0x82, 0x01, 0x02]; // CBOR [1, 2]
        channel.send(msg.clone()).await.unwrap();

        // Verify it was sent to egress
        let (pid, dir, data) = egress_rx.recv().await.unwrap();
        assert_eq!(pid, 2);
        assert_eq!(dir, Direction::InitiatorDir);
        assert_eq!(data.as_ref(), &msg);

        // Simulate ingress delivering a complete CBOR message
        ingress_tx
            .send(Bytes::from(vec![0x83, 0x01, 0x02, 0x03]))
            .await
            .unwrap(); // [1, 2, 3]
        let received = channel.recv().await.unwrap();
        assert_eq!(received, vec![0x83, 0x01, 0x02, 0x03]);
    }

    /// A peer ends the connection for an SDU without payload, so none is sent.
    #[tokio::test]
    async fn an_empty_message_is_refused_and_not_sent() {
        let (egress_tx, mut egress_rx) = mpsc::channel(32);
        let (_ingress_tx, ingress_rx) = mpsc::channel(32);
        let channel = MuxChannel::new(
            2,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            65536,
            Arc::new(AtomicUsize::new(0)),
        );

        let refused = channel.send(vec![]).await;
        assert!(
            matches!(
                refused,
                Err(MuxError::InvalidHeader {
                    protocol_id: 2,
                    payload_len: 0
                })
            ),
            "{refused:?}"
        );
        assert!(egress_rx.try_recv().is_err(), "nothing goes to the egress");

        channel.send(vec![0x80]).await.unwrap();
        assert_eq!(egress_rx.recv().await.unwrap().2.as_ref(), &[0x80]);
    }

    /// An incomplete message is waited for; a malformed one is an error with the byte that
    /// makes it one. Both for `recv` (the local protocols) and with a limit (peers).
    #[tokio::test(start_paused = true)]
    async fn a_malformed_message_is_an_error_at_once_and_an_incomplete_one_is_not() {
        let hour = std::time::Duration::from_secs(3_600);
        // `[4, [` and then a head that CBOR reserves; text that is not UTF-8; a chunk of an
        // indefinite byte string that is none; one level too many.
        let deepest = vec![0x81; crate::codec::MAX_CBOR_DEPTH];
        let cases: [(&[u8], &[u8]); 4] = [
            (&[0x82, 0x04, 0x81], &[0x1c]),
            (&[0x82, 0x04, 0x61], &[0xff]),
            (&[0x82, 0x04, 0x5f, 0x41, 0x00], &[0x00]),
            (&deepest, &[0x81]),
        ];
        for (incomplete, rest) in cases {
            for limit in [None, Some(65_535)] {
                let (egress_tx, _egress_rx) = mpsc::channel(32);
                let (ingress_tx, ingress_rx) = mpsc::channel(32);
                let mut channel = MuxChannel::new(
                    7,
                    Direction::ResponderDir,
                    egress_tx,
                    ingress_rx,
                    65536,
                    Default::default(),
                );
                let mut recv = async || match limit {
                    Some(limit) => channel.recv_at_most(limit).await,
                    None => channel.recv().await,
                };
                ingress_tx
                    .try_send(Bytes::copy_from_slice(incomplete))
                    .unwrap();
                let waited = tokio::time::timeout(hour, recv()).await;
                assert!(waited.is_err(), "{incomplete:02x?}: {waited:?}");
                ingress_tx.try_send(Bytes::copy_from_slice(rest)).unwrap();
                // Asked again, it is still the same error.
                for _ in 0..2 {
                    let ended = tokio::time::timeout(hour, recv()).await.expect("at once");
                    assert!(
                        matches!(
                            ended,
                            Err(MuxError::MalformedMessage { protocol_id: 7, .. })
                        ),
                        "{incomplete:02x?}: {ended:?}"
                    );
                }
                assert!(matches!(
                    channel.try_recv_at_most(65_535),
                    Err(MuxError::MalformedMessage { .. })
                ));
            }
        }
    }

    #[tokio::test]
    async fn recv_reassembles_split_message() {
        let (egress_tx, _egress_rx) = mpsc::channel(32);
        let (ingress_tx, ingress_rx) = mpsc::channel(32);

        let mut channel = MuxChannel::new(
            2,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            65536,
            Arc::new(AtomicUsize::new(0)),
        );

        // CBOR array [1, 2] = 0x82 0x01 0x02, split across two chunks
        ingress_tx
            .send(Bytes::from(vec![0x82, 0x01]))
            .await
            .unwrap();
        ingress_tx.send(Bytes::from(vec![0x02])).await.unwrap();

        let received = channel.recv().await.unwrap();
        assert_eq!(received, vec![0x82, 0x01, 0x02]);
        assert!(!channel.has_unread());
    }

    /// A message that is begun in one run and ends in the next is found, and so is the one
    /// after it.
    #[tokio::test]
    async fn a_lent_channel_comes_back_in_the_middle_of_a_message() {
        let (egress_tx, _egress_rx) = mpsc::channel(32);
        let (ingress_tx, ingress_rx) = mpsc::channel(32);
        let channel = MuxChannel::new(
            2,
            Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            65536,
            Arc::new(AtomicUsize::new(100)),
        );
        let (mut lent, mut returned) = channel.lend();
        ingress_tx
            .send(Bytes::from(vec![0x9f, 0x01, 0x82, 0x02]))
            .await
            .unwrap();
        assert_eq!(lent.try_recv_at_most(65_536).unwrap(), None);
        drop(lent);
        let mut channel = returned.try_recv().unwrap();
        ingress_tx
            .send(Bytes::from(vec![0x03, 0xff, 0x81, 0x04]))
            .await
            .unwrap();
        assert_eq!(
            channel.recv().await.unwrap(),
            [0x9f, 0x01, 0x82, 0x02, 0x03, 0xff]
        );
        assert_eq!(channel.recv().await.unwrap(), [0x81, 0x04]);
    }

    #[tokio::test]
    async fn recv_handles_multiple_messages_in_buffer() {
        let (egress_tx, _egress_rx) = mpsc::channel(32);
        let (ingress_tx, ingress_rx) = mpsc::channel(32);

        let mut channel = MuxChannel::new(
            2,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            65536,
            Arc::new(AtomicUsize::new(0)),
        );

        // Two complete CBOR messages back-to-back: [1] (0x81 0x01) and [2] (0x81 0x02)
        ingress_tx
            .send(Bytes::from(vec![0x81, 0x01, 0x81, 0x02]))
            .await
            .unwrap();

        let msg1 = channel.recv().await.unwrap();
        assert_eq!(msg1, vec![0x81, 0x01]);
        assert!(channel.has_unread());

        let msg2 = channel.recv().await.unwrap();
        assert_eq!(msg2, vec![0x81, 0x02]);
        assert!(!channel.has_unread());
        ingress_tx.send(Bytes::from(vec![0x81])).await.unwrap();
        assert!(channel.has_unread(), "a chunk still in the queue");
    }

    /// What one run leaves, read and unread, is there for the next.
    #[tokio::test]
    async fn a_lent_channel_comes_back_with_what_was_left() {
        let (egress_tx, _egress_rx) = mpsc::channel(32);
        let (ingress_tx, ingress_rx) = mpsc::channel(32);
        // What the ingress task counts for the two chunks below: each with its SDU header.
        let in_flight = Arc::new(AtomicUsize::new(queued_bytes(3) + queued_bytes(2)));
        let mut channel = MuxChannel::new(
            2,
            Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            65536,
            Arc::clone(&in_flight),
        );
        ingress_tx
            .send(Bytes::from(vec![0x81, 0x01, 0x81]))
            .await
            .unwrap();
        ingress_tx
            .send(Bytes::from(vec![0x02, 0x03]))
            .await
            .unwrap();
        for message in [&[0x81, 0x01][..], &[0x81, 0x02], &[0x03]] {
            let (mut lent, mut returned) = channel.lend();
            assert!(returned.try_recv().is_err(), "still lent");
            assert_eq!(lent.recv().await.unwrap(), message);
            drop(lent);
            channel = returned.try_recv().unwrap();
            // Every chunk is taken off once, by the run that read it, whichever run that was.
            let unread = if message == [0x81, 0x01] {
                queued_bytes(2)
            } else {
                0
            };
            assert_eq!(in_flight.load(Ordering::Relaxed), unread, "{message:02x?}");
        }
        assert_eq!(in_flight.load(Ordering::Relaxed), 0);
        assert!(channel.try_recv_at_most(65_536).unwrap().is_none());
    }

    #[tokio::test]
    async fn ingress_limit_enforced() {
        let (egress_tx, _egress_rx) = mpsc::channel(32);
        let (ingress_tx, ingress_rx) = mpsc::channel(32);

        // Very small limit: 4 bytes
        let mut channel = MuxChannel::new(
            2,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            4,
            Arc::new(AtomicUsize::new(0)),
        );

        // Send 5 bytes of incomplete CBOR — should trigger overflow
        ingress_tx
            .send(Bytes::from(vec![0x85, 0x01, 0x02, 0x03, 0x04]))
            .await
            .unwrap();

        let result = channel.recv().await;
        assert!(result.is_err());
        if let Err(MuxError::IngressQueueOverrun {
            protocol_id,
            bytes,
            limit,
        }) = result
        {
            assert_eq!(protocol_id, 2);
            assert_eq!(bytes, 5);
            assert_eq!(limit, 4);
        } else {
            panic!("expected IngressQueueOverrun");
        }
    }

    /// What has been read leaves the count of the queue with its SDU headers, whichever way it
    /// is read, and [`MuxChannel::try_recv_at_most`] reads no further than the message.
    #[tokio::test]
    async fn a_read_chunk_no_longer_counts_and_an_unread_one_does() {
        let (egress_tx, _egress_rx) = mpsc::channel(32);
        let (ingress_tx, ingress_rx) = mpsc::channel(32);
        let queued = Arc::new(AtomicUsize::new(0));
        let direction = Direction::InitiatorDir;
        let mut channel =
            MuxChannel::new(2, direction, egress_tx, ingress_rx, 4, Arc::clone(&queued));
        for chunk in [&[0x82, 0x01][..], &[0x02], &[0x03], &[0x04]] {
            queued.fetch_add(queued_bytes(chunk.len()), Ordering::Relaxed);
            ingress_tx.try_send(Bytes::copy_from_slice(chunk)).unwrap();
        }
        assert_eq!(queued.load(Ordering::Relaxed), 37);
        let message = channel.try_recv_at_most(3).unwrap();
        assert_eq!(message, Some(vec![0x82, 0x01, 0x02]));
        assert_eq!(queued.load(Ordering::Relaxed), 18, "two are not read yet");
        assert_eq!(channel.recv_at_most(3).await.unwrap(), [0x03]);
        assert_eq!(queued.load(Ordering::Relaxed), 9);
        assert_eq!(channel.recv().await.unwrap(), [0x04]);
        assert_eq!(queued.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn try_recv_returns_none_when_empty() {
        let (egress_tx, _egress_rx) = mpsc::channel(32);
        let (_ingress_tx, ingress_rx) = mpsc::channel(32);

        let mut channel = MuxChannel::new(
            2,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            65536,
            Arc::new(AtomicUsize::new(0)),
        );

        assert_eq!(channel.try_recv_at_most(65_536).unwrap(), None);
    }

    #[tokio::test]
    async fn try_recv_returns_complete_message() {
        let (egress_tx, _egress_rx) = mpsc::channel(32);
        let (ingress_tx, ingress_rx) = mpsc::channel(32);

        let mut channel = MuxChannel::new(
            2,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            65536,
            Arc::new(AtomicUsize::new(0)),
        );

        ingress_tx
            .send(Bytes::from(vec![0x81, 0x05]))
            .await
            .unwrap();
        // Small delay to let the channel buffer
        tokio::task::yield_now().await;

        let msg = channel.try_recv_at_most(65_536).unwrap();
        assert_eq!(msg, Some(vec![0x81, 0x05]));
    }
}
