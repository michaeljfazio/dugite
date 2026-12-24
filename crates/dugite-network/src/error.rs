//! Network error types for the Ouroboros protocol stack.
//!
//! Hierarchical error types mapping to each layer:
//! - [`BearerError`] — transport layer (TCP/Unix I/O)
//! - [`MuxError`] — multiplexer layer (SDU framing, queues)
//! - [`HandshakeError`] — version negotiation failures
//! - [`ProtocolError`] — mini-protocol state machine violations
//! - [`ConnectionError`] — connection lifecycle failures
//! - [`NetworkError`] — top-level wrapper

use std::fmt;
use std::io;

/// Top-level network error that wraps all layer-specific errors.
///
/// Each variant corresponds to one layer in the Ouroboros protocol stack.
/// Conversions via `From` allow `?` propagation from any layer.
#[derive(Debug)]
pub enum NetworkError {
    /// Transport-level error (TCP/Unix socket I/O).
    Bearer(BearerError),
    /// Multiplexer-level error (SDU framing, ingress queues).
    Mux(MuxError),
    /// Handshake negotiation failure.
    Handshake(HandshakeError),
    /// Mini-protocol state machine violation.
    Protocol(ProtocolError),
    /// Connection manager error (lifecycle, rate limiting).
    Connection(ConnectionError),
    /// The node rejected a submitted transaction (LocalTxSubmission
    /// `MsgRejectTx`). This is a normal protocol outcome, not a codec or
    /// state-machine failure — before #925 it was mislabelled
    /// "LocalStateQuery: CBOR decode error", sending operators to the wrong
    /// mini-protocol during triage.
    TxRejected {
        /// Decoded rejection reason from the ApplyTxErr payload.
        reason: String,
    },
}

impl fmt::Display for NetworkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bearer(e) => write!(f, "bearer: {e}"),
            Self::Mux(e) => write!(f, "mux: {e}"),
            Self::Handshake(e) => write!(f, "handshake: {e}"),
            Self::Protocol(e) => write!(f, "protocol: {e}"),
            Self::Connection(e) => write!(f, "connection: {e}"),
            Self::TxRejected { reason } => {
                write!(f, "LocalTxSubmission: transaction rejected: {reason}")
            }
        }
    }
}

impl std::error::Error for NetworkError {}

impl From<BearerError> for NetworkError {
    fn from(e: BearerError) -> Self {
        Self::Bearer(e)
    }
}
impl From<MuxError> for NetworkError {
    fn from(e: MuxError) -> Self {
        Self::Mux(e)
    }
}
impl From<HandshakeError> for NetworkError {
    fn from(e: HandshakeError) -> Self {
        Self::Handshake(e)
    }
}
impl From<ProtocolError> for NetworkError {
    fn from(e: ProtocolError) -> Self {
        Self::Protocol(e)
    }
}
impl From<ConnectionError> for NetworkError {
    fn from(e: ConnectionError) -> Self {
        Self::Connection(e)
    }
}

/// Bearer (transport) errors from TCP or Unix socket I/O.
///
/// Automatically classifies `io::Error` variants into semantic categories
/// (end of stream, connection reset, timeout) via the `From<io::Error>` impl.
#[derive(Debug)]
pub enum BearerError {
    /// Generic I/O error that doesn't map to a specific category.
    Io(io::Error),
    /// The remote peer has closed its sending side: there is nothing more to read.
    EndOfStream,
    /// Connection was reset by the remote peer (or pipe was broken).
    ConnectionReset,
    /// I/O operation timed out.
    Timeout,
}

impl fmt::Display for BearerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::EndOfStream => write!(f, "end of stream"),
            Self::ConnectionReset => write!(f, "connection reset"),
            Self::Timeout => write!(f, "timeout"),
        }
    }
}

impl std::error::Error for BearerError {}

impl From<io::Error> for BearerError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::UnexpectedEof => Self::EndOfStream,
            io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe => Self::ConnectionReset,
            io::ErrorKind::TimedOut => Self::Timeout,
            _ => Self::Io(e),
        }
    }
}

/// Multiplexer errors related to SDU framing, ingress queues, and bearer lifecycle.
#[derive(Debug)]
pub enum MuxError {
    /// Invalid SDU header received (bad protocol ID or payload length).
    InvalidHeader {
        /// The protocol ID from the SDU header.
        protocol_id: u16,
        /// The payload length from the SDU header.
        payload_len: u16,
    },
    /// Protocol ingress queue exceeded its byte limit.
    IngressQueueOverrun {
        /// The protocol whose queue overflowed.
        protocol_id: u16,
        /// Current queue size in bytes.
        bytes: usize,
        /// Maximum allowed queue size in bytes.
        limit: usize,
    },
    /// The peer's message is longer than its protocol state allows (Haskell's
    /// `ExceededSizeLimit`). Not necessarily complete: `bytes` have come.
    MessageTooLong {
        /// The protocol the message belongs to.
        protocol_id: u16,
        /// How many bytes of the message have come.
        bytes: usize,
        /// The longest message the state allows.
        limit: usize,
    },
    /// The peer's message is no CBOR, whatever comes after it (Haskell's `DeserialiseFailure`).
    /// Not one that is only not complete yet.
    MalformedMessage {
        /// The protocol the message belongs to.
        protocol_id: u16,
        /// What is wrong, and where.
        reason: String,
    },
    /// Received data for an unknown or unsubscribed protocol.
    UnknownProtocol(u16),
    /// The underlying bearer was closed (EOF or explicit close).
    BearerClosed,
    /// An internal tokio channel was closed unexpectedly.
    ChannelClosed,
    /// Bearer-level error propagated through the mux layer.
    Bearer(BearerError),
    /// No SDU data received within the per-SDU read deadline (30s).
    ///
    /// Matches Haskell's `sduTimeout` (30 seconds). When the remote peer
    /// stops sending data mid-connection (e.g. silent TCP failure or stalled
    /// peer), this timeout fires and the mux tears down the bearer.
    SduReadTimeout,
}

impl fmt::Display for MuxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHeader {
                protocol_id,
                payload_len,
            } => {
                write!(
                    f,
                    "invalid SDU header: protocol={protocol_id}, len={payload_len}"
                )
            }
            Self::IngressQueueOverrun {
                protocol_id,
                bytes,
                limit,
            } => {
                write!(
                    f,
                    "ingress queue overrun: protocol={protocol_id}, {bytes}/{limit} bytes"
                )
            }
            Self::MessageTooLong {
                protocol_id,
                bytes,
                limit,
            } => {
                write!(
                    f,
                    "message too long: protocol={protocol_id}, {bytes} bytes, limit {limit}"
                )
            }
            Self::MalformedMessage {
                protocol_id,
                reason,
            } => {
                write!(f, "malformed message: protocol={protocol_id}, {reason}")
            }
            Self::UnknownProtocol(id) => write!(f, "unknown protocol ID: {id}"),
            Self::BearerClosed => write!(f, "bearer closed"),
            Self::ChannelClosed => write!(f, "channel closed"),
            Self::Bearer(e) => write!(f, "bearer: {e}"),
            Self::SduReadTimeout => write!(f, "SDU read timeout (30s)"),
        }
    }
}

impl std::error::Error for MuxError {}

impl From<BearerError> for MuxError {
    fn from(e: BearerError) -> Self {
        Self::Bearer(e)
    }
}

/// Handshake protocol errors during version negotiation.
#[derive(Debug)]
pub enum HandshakeError {
    /// Network magic values do not match between peers.
    NetworkMagicMismatch {
        /// Our configured network magic.
        ours: u64,
        /// The remote peer's network magic.
        theirs: u64,
    },
    /// No common protocol version found between peers.
    VersionMismatch {
        /// Protocol versions we support.
        ours: Vec<u16>,
        /// Protocol versions the remote peer supports.
        theirs: Vec<u16>,
    },
    /// Failed to decode a handshake CBOR message.
    DecodeError(String),
    /// The version data of the greatest common version does not decode
    /// (`HandshakeDecodeError` in Haskell).
    UndecodableVersionData {
        /// The greatest common version.
        version: u16,
        /// Why its data does not decode.
        reason: String,
    },
    /// Remote peer explicitly refused the handshake.
    Refused {
        /// The protocol version that was refused.
        version: u16,
        /// Human-readable reason for refusal.
        reason: String,
    },
    /// Handshake timed out waiting for remote response.
    Timeout,
    /// Multiplexer error during handshake exchange.
    Mux(MuxError),
}

impl HandshakeError {
    /// Whether a handshake server that returns this has answered the peer with
    /// `MsgRefuse`.
    pub fn refused_the_peer(&self) -> bool {
        matches!(
            self,
            Self::NetworkMagicMismatch { .. }
                | Self::VersionMismatch { .. }
                | Self::UndecodableVersionData { .. }
        )
    }

    /// Whether the two sides could not agree: the peer refused us, or we cannot
    /// take what it accepted. Haskell's `HandshakeProtocolError`; a timeout, a
    /// message that does not decode and a failed connection are not.
    pub fn is_refusal(&self) -> bool {
        self.refused_the_peer() || matches!(self, Self::Refused { .. })
    }
}

impl fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NetworkMagicMismatch { ours, theirs } => {
                write!(f, "network magic mismatch: ours={ours}, theirs={theirs}")
            }
            Self::VersionMismatch { ours, theirs } => {
                write!(f, "no common version: ours={ours:?}, theirs={theirs:?}")
            }
            Self::DecodeError(msg) => write!(f, "handshake decode error: {msg}"),
            Self::UndecodableVersionData { version, reason } => {
                // The reason quotes the peer's data, up to 75 kB of it. This ends in the log.
                write!(f, "undecodable version data (v{version}): {reason:.200}")?;
                if reason.chars().nth(200).is_some() {
                    write!(f, "...")?;
                }
                Ok(())
            }
            Self::Refused { version, reason } => {
                write!(f, "handshake refused (v{version}): {reason}")
            }
            Self::Timeout => write!(f, "handshake timeout"),
            Self::Mux(e) => write!(f, "mux: {e}"),
        }
    }
}

impl std::error::Error for HandshakeError {}

impl From<MuxError> for HandshakeError {
    fn from(e: MuxError) -> Self {
        Self::Mux(e)
    }
}

/// This node cannot read a block of its own chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockLookupError(pub String);

impl fmt::Display for BlockLookupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BlockLookupError {}

/// Protocol-level errors for mini-protocol state machine violations and CBOR issues.
#[derive(Debug)]
pub enum ProtocolError {
    /// Received a message when it's not the remote peer's turn (agency violation).
    /// This indicates a protocol bug on one side of the connection.
    AgencyViolation {
        /// Name of the mini-protocol (e.g. "ChainSync", "BlockFetch").
        protocol: &'static str,
        /// Current state machine state as a human-readable string.
        state: String,
        /// The CBOR tag of the received message.
        received_tag: u8,
    },
    /// Received a message with an invalid or unexpected CBOR tag.
    InvalidMessage {
        /// Name of the mini-protocol.
        protocol: &'static str,
        /// The CBOR tag of the invalid message.
        tag: u8,
        /// Human-readable explanation of why it's invalid.
        reason: String,
    },
    /// Failed to decode CBOR payload within a protocol message.
    CborDecode {
        /// Name of the mini-protocol where decoding failed.
        protocol: &'static str,
        /// Human-readable description of the decode error.
        reason: String,
    },
    /// A local state query this node understood and does not answer: a result over a
    /// limit, an acquired point that is no longer available, a ledger it cannot encode.
    /// LocalStateQuery has no message for that, so the connection is closed; this is
    /// what the node's log says about it. Not a decode failure: the query was well formed.
    QueryRefused {
        /// The query and why it is not answered, with what the user can do about it.
        reason: String,
    },
    /// This node failed while it answered a local state query, or while it made the state to
    /// acquire: a panic. Its own fault, not the client's, and not a refusal.
    QueryFailed {
        /// What failed.
        reason: String,
    },
    /// Protocol state machine is in an unexpected state for the operation.
    StateViolation {
        /// Name of the mini-protocol.
        protocol: &'static str,
        /// The expected state(s).
        expected: String,
        /// The actual state found.
        actual: String,
    },
    /// Remote peer exceeded protocol bounds (e.g. sent more tx IDs than requested).
    BoundsExceeded {
        /// Name of the mini-protocol.
        protocol: &'static str,
        /// Human-readable description of the violation.
        reason: String,
    },
    /// The peer had the turn and sent no complete message within the time limit
    /// of the state (Haskell's `ExceededTimeLimit`). Fatal to the connection.
    ExceededTimeLimit {
        /// Name of the mini-protocol.
        protocol: &'static str,
        /// The state the peer was to leave.
        state: &'static str,
        /// The time it had.
        limit: std::time::Duration,
    },
    /// The remote peer violated a protocol integrity invariant. Unlike
    /// [`Self::BoundsExceeded`] (a resource/count bound), this signals that the
    /// peer delivered data inconsistent with what it attested — e.g. a
    /// transaction body whose canonical id `blake2b_256(body)` does not match
    /// the txid the peer advertised for it (#864). The peer is convicted and
    /// the connection is dropped (adversarial posture).
    IntegrityViolation {
        /// Name of the mini-protocol.
        protocol: &'static str,
        /// Human-readable description of the integrity violation.
        reason: String,
    },
    /// Validating a submitted transaction took longer than the mempool's HARD timeout, so the
    /// submitter's mini-protocol ends and with it the connection: Haskell's `ExnMempoolTimeout`
    /// thrown out of `addTx` (ouroboros-consensus release-5.4.0.1 `Mempool/Update.hs`
    /// L286-293, `Mempool/API.hs` L566-577), which the mux turns into the death of the whole
    /// connection (ouroboros-network-2.1.1.0 `Network/Mux.hs` L608-621). Not a protocol
    /// violation of the peer's: it is not convicted beyond the disconnect.
    MempoolTimeout {
        /// Name of the mini-protocol.
        protocol: &'static str,
        /// How long the validation took.
        elapsed: std::time::Duration,
    },
    /// A TxSubmission2 peer replied with a transaction whose id was not among those requested
    /// (`ProtocolErrorTxNotRequested` in ouroboros-network, "The peer replied with a
    /// transaction we did not ask for."). The connection is dropped before any tx of the
    /// reply is admitted.
    TxNotRequested {
        /// Name of the mini-protocol.
        protocol: &'static str,
        /// The id computed from the unrequested body.
        tx_id: [u8; 32],
    },
    /// This node cannot read the block it has to serve next. The peer did
    /// nothing wrong; the session ends because the server has no answer.
    LocalBlockUnreadable {
        /// Name of the mini-protocol.
        protocol: &'static str,
        /// Why the block cannot be read.
        source: BlockLookupError,
    },
    /// The peer's position was on a branch that has been deleted, and this node
    /// does not know where the branch left the chain. The peer did nothing wrong;
    /// the session ends rather than roll it back to genesis.
    PositionLost {
        /// Name of the mini-protocol.
        protocol: &'static str,
        /// The slot of the position.
        slot: u64,
    },
    /// Multiplexer error propagated through the protocol layer.
    Mux(MuxError),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AgencyViolation {
                protocol,
                state,
                received_tag,
            } => {
                write!(
                    f,
                    "{protocol}: agency violation in state {state}, received tag {received_tag}"
                )
            }
            Self::InvalidMessage {
                protocol,
                tag,
                reason,
            } => {
                write!(f, "{protocol}: invalid message tag {tag}: {reason}")
            }
            Self::CborDecode { protocol, reason } => {
                write!(f, "{protocol}: CBOR decode error: {reason}")
            }
            Self::QueryRefused { reason } => {
                write!(f, "LocalStateQuery: query refused: {reason}")
            }
            Self::QueryFailed { reason } => {
                write!(f, "LocalStateQuery: this node failed to answer: {reason}")
            }
            Self::StateViolation {
                protocol,
                expected,
                actual,
            } => {
                write!(f, "{protocol}: expected state {expected}, got {actual}")
            }
            Self::BoundsExceeded { protocol, reason } => {
                write!(f, "{protocol}: bounds exceeded: {reason}")
            }
            Self::LocalBlockUnreadable { protocol, source } => {
                write!(
                    f,
                    "{protocol}: cannot read a block of the local chain: {source}"
                )
            }
            Self::PositionLost { protocol, slot } => {
                write!(
                    f,
                    "{protocol}: the peer's position at slot {slot} was on a deleted branch"
                )
            }
            Self::IntegrityViolation { protocol, reason } => {
                write!(f, "{protocol}: integrity violation: {reason}")
            }
            Self::MempoolTimeout { protocol, elapsed } => {
                write!(
                    f,
                    "{protocol}: validating a transaction took {} (the mempool's hard timeout)",
                    crate::haskell_diff_time(*elapsed)
                )
            }
            Self::TxNotRequested { protocol, tx_id } => {
                write!(
                    f,
                    "{protocol}: the peer replied with a transaction we did not ask for ({})",
                    tx_id.iter().map(|b| format!("{b:02x}")).collect::<String>()
                )
            }
            Self::ExceededTimeLimit {
                protocol,
                state,
                limit,
            } => {
                write!(
                    f,
                    "{protocol}: the peer sent nothing in state {state} for {} s",
                    limit.as_secs()
                )
            }
            Self::Mux(e) => write!(f, "mux: {e}"),
        }
    }
}

impl std::error::Error for ProtocolError {}

impl From<MuxError> for ProtocolError {
    fn from(e: MuxError) -> Self {
        Self::Mux(e)
    }
}

/// Connection manager errors for lifecycle and policy enforcement.
#[derive(Debug)]
pub enum ConnectionError {
    /// Maximum number of concurrent connections has been reached.
    MaxConnectionsReached,
    /// Connection rate limited for this peer address (too many recent attempts).
    RateLimited(std::net::SocketAddr),
    /// Simultaneous open conflict could not be resolved by tie-breaking.
    SimultaneousOpenConflict,
    /// Handshake failed during connection setup.
    HandshakeFailed(HandshakeError),
    /// TCP connect timed out before connection was established.
    ConnectTimeout,
    /// Connection is forbidden by policy (e.g. unidirectional reuse attempted).
    ForbiddenConnection,
}

impl fmt::Display for ConnectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MaxConnectionsReached => write!(f, "max connections reached"),
            Self::RateLimited(addr) => write!(f, "rate limited: {addr}"),
            Self::SimultaneousOpenConflict => write!(f, "simultaneous open conflict"),
            Self::HandshakeFailed(e) => write!(f, "handshake failed: {e}"),
            Self::ConnectTimeout => write!(f, "connect timeout"),
            Self::ForbiddenConnection => write!(f, "forbidden connection (unidirectional reuse)"),
        }
    }
}

impl std::error::Error for ConnectionError {}

impl From<HandshakeError> for ConnectionError {
    fn from(e: HandshakeError) -> Self {
        Self::HandshakeFailed(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ─── TxRejected display (#925) ────────────────────────────────────────────

    /// #925: a LocalTxSubmission rejection must name the right mini-protocol
    /// and must not present as a codec failure. Before the fix, the N2C client
    /// wrapped every rejection as
    /// "LocalStateQuery: CBOR decode error: Transaction rejected: …".
    #[test]
    fn tx_rejected_display_names_local_tx_submission() {
        let err = NetworkError::TxRejected {
            reason: "transaction decode failed: set: duplicate element".to_string(),
        };
        let text = err.to_string();
        assert_eq!(
            text,
            "LocalTxSubmission: transaction rejected: \
             transaction decode failed: set: duplicate element"
        );
        assert!(!text.contains("LocalStateQuery"), "wrong protocol label");
        assert!(
            !text.contains("CBOR decode error"),
            "a rejection is not a codec failure"
        );
    }

    /// A refused query names itself as one: before, it was reported as
    /// "LocalStateQuery: CBOR decode error: query dispatch: …", for a query that decoded.
    #[test]
    fn a_refused_query_does_not_read_as_a_decode_error() {
        let text = ProtocolError::QueryRefused {
            reason: "GetUTxOByAddress: result too large (more than 500000 entries); \
                     narrow the set of addresses"
                .to_string(),
        }
        .to_string();
        assert_eq!(
            text,
            "LocalStateQuery: query refused: GetUTxOByAddress: result too large \
             (more than 500000 entries); narrow the set of addresses"
        );
        assert!(!text.contains("CBOR decode error"), "{text}");
    }

    // ─── BearerError classification from io::Error ───────────────────────────

    #[test]
    fn io_connection_reset_maps_to_bearer_connection_reset() {
        let io_err = io::Error::new(io::ErrorKind::ConnectionReset, "reset");
        let bearer_err: BearerError = io_err.into();
        assert!(matches!(bearer_err, BearerError::ConnectionReset));
    }

    #[test]
    fn io_broken_pipe_maps_to_bearer_connection_reset() {
        let io_err = io::Error::new(io::ErrorKind::BrokenPipe, "broken");
        let bearer_err: BearerError = io_err.into();
        assert!(matches!(bearer_err, BearerError::ConnectionReset));
    }

    #[test]
    fn io_unexpected_eof_maps_to_bearer_end_of_stream() {
        let io_err = io::Error::new(io::ErrorKind::UnexpectedEof, "early eof");
        let bearer_err: BearerError = io_err.into();
        assert!(matches!(bearer_err, BearerError::EndOfStream));
    }

    #[test]
    fn io_timed_out_maps_to_bearer_timeout() {
        let io_err = io::Error::new(io::ErrorKind::TimedOut, "timeout");
        let bearer_err: BearerError = io_err.into();
        assert!(matches!(bearer_err, BearerError::Timeout));
    }

    #[test]
    fn io_other_maps_to_bearer_io() {
        let io_err = io::Error::new(io::ErrorKind::PermissionDenied, "denied");
        let bearer_err: BearerError = io_err.into();
        assert!(matches!(bearer_err, BearerError::Io(_)));
    }

    // ─── Display impls ──────────────────────────────────────────────────────

    #[test]
    fn bearer_error_display() {
        assert_eq!(BearerError::EndOfStream.to_string(), "end of stream");
        assert_eq!(BearerError::ConnectionReset.to_string(), "connection reset");
        assert_eq!(BearerError::Timeout.to_string(), "timeout");
        let io_err = BearerError::Io(io::Error::other("test"));
        assert!(io_err.to_string().contains("I/O error"));
    }

    #[test]
    fn mux_error_display() {
        assert_eq!(
            MuxError::InvalidHeader {
                protocol_id: 2,
                payload_len: 999
            }
            .to_string(),
            "invalid SDU header: protocol=2, len=999"
        );
        assert_eq!(
            MuxError::IngressQueueOverrun {
                protocol_id: 3,
                bytes: 500,
                limit: 100
            }
            .to_string(),
            "ingress queue overrun: protocol=3, 500/100 bytes"
        );
        assert_eq!(
            MuxError::UnknownProtocol(42).to_string(),
            "unknown protocol ID: 42"
        );
        assert_eq!(MuxError::BearerClosed.to_string(), "bearer closed");
        assert_eq!(MuxError::ChannelClosed.to_string(), "channel closed");
        assert_eq!(
            MuxError::SduReadTimeout.to_string(),
            "SDU read timeout (30s)"
        );
    }

    #[test]
    fn handshake_error_display() {
        assert!(HandshakeError::NetworkMagicMismatch {
            ours: 764824073,
            theirs: 2
        }
        .to_string()
        .contains("network magic mismatch"));

        assert!(HandshakeError::VersionMismatch {
            ours: vec![14, 15],
            theirs: vec![13]
        }
        .to_string()
        .contains("no common version"));

        assert!(HandshakeError::DecodeError("bad cbor".into())
            .to_string()
            .contains("bad cbor"));

        assert!(HandshakeError::Refused {
            version: 14,
            reason: "magic mismatch".into()
        }
        .to_string()
        .contains("refused"));

        assert_eq!(HandshakeError::Timeout.to_string(), "handshake timeout");
    }

    #[test]
    fn protocol_error_display() {
        assert!(ProtocolError::AgencyViolation {
            protocol: "ChainSync",
            state: "StIdle".into(),
            received_tag: 5,
        }
        .to_string()
        .contains("agency violation"));

        assert!(ProtocolError::InvalidMessage {
            protocol: "BlockFetch",
            tag: 99,
            reason: "bad tag".into(),
        }
        .to_string()
        .contains("invalid message tag 99"));

        assert!(ProtocolError::CborDecode {
            protocol: "TxSubmission",
            reason: "unexpected eof".into(),
        }
        .to_string()
        .contains("CBOR decode error"));

        assert!(ProtocolError::StateViolation {
            protocol: "LocalTxMonitor",
            expected: "StAcquired".into(),
            actual: "StIdle".into(),
        }
        .to_string()
        .contains("expected state"));

        assert!(ProtocolError::BoundsExceeded {
            protocol: "TxSubmission2",
            reason: "too many tx IDs".into(),
        }
        .to_string()
        .contains("bounds exceeded"));

        assert_eq!(
            ProtocolError::ExceededTimeLimit {
                protocol: "KeepAlive",
                state: "StServer",
                limit: std::time::Duration::from_secs(60),
            }
            .to_string(),
            "KeepAlive: the peer sent nothing in state StServer for 60 s"
        );
    }

    #[test]
    fn connection_error_display() {
        assert_eq!(
            ConnectionError::MaxConnectionsReached.to_string(),
            "max connections reached"
        );
        assert!(
            ConnectionError::RateLimited("127.0.0.1:3001".parse().unwrap())
                .to_string()
                .contains("rate limited")
        );
        assert_eq!(
            ConnectionError::SimultaneousOpenConflict.to_string(),
            "simultaneous open conflict"
        );
        assert_eq!(
            ConnectionError::ConnectTimeout.to_string(),
            "connect timeout"
        );
        assert!(ConnectionError::ForbiddenConnection
            .to_string()
            .contains("forbidden"));
    }

    #[test]
    fn network_error_display_delegates() {
        let ne = NetworkError::Bearer(BearerError::ConnectionReset);
        assert!(ne.to_string().contains("bearer"));
        assert!(ne.to_string().contains("connection reset"));

        let ne = NetworkError::Mux(MuxError::BearerClosed);
        assert!(ne.to_string().contains("mux"));

        let ne = NetworkError::Handshake(HandshakeError::Timeout);
        assert!(ne.to_string().contains("handshake"));

        let ne = NetworkError::Protocol(ProtocolError::ExceededTimeLimit {
            protocol: "KeepAlive",
            state: "StServer",
            limit: std::time::Duration::from_secs(60),
        });
        assert!(ne.to_string().contains("protocol"));

        let ne = NetworkError::Connection(ConnectionError::ConnectTimeout);
        assert!(ne.to_string().contains("connection"));
    }

    // ─── From conversions ───────────────────────────────────────────────────

    #[test]
    fn bearer_to_network_error() {
        let ne: NetworkError = BearerError::Timeout.into();
        assert!(matches!(ne, NetworkError::Bearer(BearerError::Timeout)));
    }

    #[test]
    fn mux_to_network_error() {
        let ne: NetworkError = MuxError::BearerClosed.into();
        assert!(matches!(ne, NetworkError::Mux(MuxError::BearerClosed)));
    }

    #[test]
    fn handshake_to_network_error() {
        let ne: NetworkError = HandshakeError::Timeout.into();
        assert!(matches!(
            ne,
            NetworkError::Handshake(HandshakeError::Timeout)
        ));
    }

    #[test]
    fn protocol_to_network_error() {
        let pe = ProtocolError::ExceededTimeLimit {
            protocol: "KeepAlive",
            state: "StServer",
            limit: std::time::Duration::from_secs(60),
        };
        let ne: NetworkError = pe.into();
        assert!(matches!(ne, NetworkError::Protocol(_)));
    }

    #[test]
    fn connection_to_network_error() {
        let ne: NetworkError = ConnectionError::ConnectTimeout.into();
        assert!(matches!(
            ne,
            NetworkError::Connection(ConnectionError::ConnectTimeout)
        ));
    }

    #[test]
    fn bearer_to_mux_error() {
        let me: MuxError = BearerError::ConnectionReset.into();
        assert!(matches!(me, MuxError::Bearer(BearerError::ConnectionReset)));
    }

    #[test]
    fn mux_to_handshake_error() {
        let he: HandshakeError = MuxError::BearerClosed.into();
        assert!(matches!(he, HandshakeError::Mux(MuxError::BearerClosed)));
    }

    #[test]
    fn mux_to_protocol_error() {
        let pe: ProtocolError = MuxError::ChannelClosed.into();
        assert!(matches!(pe, ProtocolError::Mux(MuxError::ChannelClosed)));
    }

    #[test]
    fn handshake_to_connection_error() {
        let ce: ConnectionError = HandshakeError::Timeout.into();
        assert!(matches!(
            ce,
            ConnectionError::HandshakeFailed(HandshakeError::Timeout)
        ));
    }

    // ─── Error trait impls ──────────────────────────────────────────────────

    #[test]
    fn all_errors_implement_error_trait() {
        fn assert_error<T: std::error::Error>() {}
        assert_error::<NetworkError>();
        assert_error::<BearerError>();
        assert_error::<MuxError>();
        assert_error::<HandshakeError>();
        assert_error::<ProtocolError>();
        assert_error::<ConnectionError>();
    }

    #[test]
    fn all_errors_implement_debug() {
        fn assert_debug<T: std::fmt::Debug>() {}
        assert_debug::<NetworkError>();
        assert_debug::<BearerError>();
        assert_debug::<MuxError>();
        assert_debug::<HandshakeError>();
        assert_debug::<ProtocolError>();
        assert_debug::<ConnectionError>();
    }
}
